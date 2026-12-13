//! Real native sockets behind the existing identity, admission and service ACL.
use crate::{
    business_channel::{
        BusinessChannel, ChannelClass, ChannelContext, OpenBusy, OpenOutcomeUnknown,
        RecoveryExpired,
    },
    channel_stream::{BoundChannel, ReplacementDenied, ReplacementSlot},
    data_stream::DataStream,
    forwarding::{
        self, ChannelReady, ChannelRequest, Exchange, MemberTcpOpen, Protocol, ServeProtocol,
        ServeRule, ServeRuleError, ServeWhitelist, TcpMode,
    },
    native_client::{ClientError, NativeClient, allocate_service_handle},
    native_member_services::{MemberService, ServiceTransport},
    service_policy::{ServiceAccess, ServiceDeniedReason},
};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_LISTENERS: usize = 8;
const MAX_FLOWS: usize = 16;
const IDLE: Duration = Duration::from_secs(60);
// Receive the complete ordinary UDP payload before applying our smaller wire
// bound. Windows reports WSAEMSGSIZE instead of Linux's truncation behavior.
const UDP_RECEIVE_BYTES: usize = 65_536;

struct Flow {
    peer: VerifyingKey,
    protocol: Protocol,
    serve_rule: Option<String>,
    target: SocketAddr,
    cancel: CancellationToken,
    connection: Option<ServiceTransport>,
    dropped_datagrams: u64,
    channel: Option<String>,
}
struct Receiver {
    peer: VerifyingKey,
    protocol: Protocol,
    target: Option<(SocketAddr, String)>,
    cancel: CancellationToken,
    connection: ServiceTransport,
}
struct Listener {
    peer: VerifyingKey,
    protocol: Protocol,
    target: SocketAddr,
    listen: SocketAddr,
    cancel: CancellationToken,
    join: JoinHandle<()>,
    outcome: tokio::sync::watch::Receiver<Option<io::Result<()>>>,
    counters: Arc<Mutex<ListenerCounters>>,
}
impl Listener {
    async fn stopped(
        mut outcome: tokio::sync::watch::Receiver<Option<io::Result<()>>>,
    ) -> io::Result<()> {
        // Cancellation is also used to stop child flows. Only the listener
        // worker can say whether accept ended normally.
        let result = outcome
            .wait_for(Option::is_some)
            .await
            .map_err(|_| io::Error::other("forward listener exited without an outcome"))?;
        match result.as_ref().unwrap() {
            Ok(()) => Ok(()),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        }
    }

    fn active(&self) -> bool {
        !self.cancel.is_cancelled() && !self.join.is_finished()
    }
}

#[derive(Default, serde::Serialize)]
struct ListenerCounters {
    accepted: u64,
    completed: u64,
    failed: u64,
    dropped_datagrams: u64,
    last_error: Option<&'static str>,
}
struct ChannelAttachment {
    peer: VerifyingKey,
    target: SocketAddr,
    mode: TcpMode,
    slot: ReplacementSlot<(ServiceTransport, BoundChannel)>,
    connected: tokio::sync::watch::Receiver<bool>,
    cancel: CancellationToken,
}
enum ChannelOpen {
    New {
        owner: FlowOwner,
        replacements: tokio::sync::mpsc::Receiver<(ServiceTransport, BoundChannel)>,
        connected: tokio::sync::watch::Sender<bool>,
    },
    Replace(tokio::sync::mpsc::OwnedPermit<(ServiceTransport, BoundChannel)>),
    Duplicate(tokio::sync::watch::Receiver<bool>),
    Decline(ChannelReady),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServeConfig {
    rules: ServeWhitelist,
    tcp_enabled: bool,
    udp_enabled: bool,
}

/// Applied to the latest configuration inside the runtime's policy commit.
pub(crate) enum ServeEdit<'a> {
    Add {
        protocol: Protocol,
        target: SocketAddr,
        label: Option<&'a str>,
        allowed_peers: BTreeSet<VerifyingKey>,
    },
    RemoveTarget {
        protocol: Protocol,
        target: SocketAddr,
    },
    Remove(&'a str),
    SetEnabled {
        id: &'a str,
        enabled: bool,
    },
    EnableTargets {
        protocol: Protocol,
        targets: Vec<SocketAddr>,
        /// None preserves retained rules; Some replaces grants even if empty.
        allowed_peers: Option<BTreeSet<VerifyingKey>>,
    },
    SetMaster {
        protocol: Protocol,
        enabled: bool,
    },
    Replace(ServeWhitelist),
}

fn new_serve_rule(protocol: Protocol, target: SocketAddr, label: Option<&str>) -> ServeRule {
    let mut rule = ServeRule::new(
        format!("{protocol:?}/{target}"),
        label
            .map(str::to_owned)
            .unwrap_or_else(|| target.to_string()),
        target,
        protocol.into(),
    );
    rule.enabled = true;
    rule
}

impl ServeConfig {
    pub(crate) const FILE: &'static str = "serve.json";

    pub(crate) fn load(directory: &Path) -> Result<Self, ClientError> {
        match std::fs::read(directory.join(Self::FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn apply_edit(&mut self, edit: ServeEdit<'_>) -> Result<(), ClientError> {
        match edit {
            ServeEdit::Add {
                protocol,
                target,
                label,
                allowed_peers,
            } => {
                let mut rule = new_serve_rule(protocol, target, label);
                rule.allowed_peers = allowed_peers;
                self.rules.add(rule)?;
            }
            ServeEdit::RemoveTarget { protocol, target } => {
                let rule = self
                    .rules
                    .rules()
                    .iter()
                    .find(|rule| rule.protocol == protocol.into() && rule.target == target)
                    .ok_or(ServeRuleError::UnknownRule)?;
                let id = rule.id.clone();
                self.rules.remove(&id).ok_or(ServeRuleError::UnknownRule)?;
            }
            ServeEdit::Remove(id) => {
                self.rules.remove(id).ok_or(ServeRuleError::UnknownRule)?;
            }
            ServeEdit::SetEnabled { id, enabled } => self.rules.set_enabled(id, enabled)?,
            ServeEdit::EnableTargets {
                protocol,
                targets,
                allowed_peers,
            } => self.enable_targets(protocol, targets, allowed_peers)?,
            ServeEdit::SetMaster { protocol, enabled } => {
                self.set_master_enabled(protocol, enabled)
            }
            ServeEdit::Replace(rules) => self.rules = rules,
        }
        Ok(())
    }

    fn enable_targets(
        &mut self,
        protocol: Protocol,
        targets: Vec<SocketAddr>,
        allowed_peers: Option<BTreeSet<VerifyingKey>>,
    ) -> Result<(), ClientError> {
        if targets.is_empty() || targets.len() > 32 {
            return Err("invalid forwarding targets".into());
        }
        let mut targets: BTreeSet<_> = targets.into_iter().collect();
        let mut rules = Vec::new();
        let mut previous = BTreeMap::new();
        for rule in self.rules.rules() {
            if rule.protocol != protocol.into() {
                rules.push(rule.clone());
            } else if allowed_peers.is_some() {
                // ForwardEnable rebuilds this protocol in target order.
                previous.insert(rule.target, rule.clone());
            } else if targets.remove(&rule.target) {
                // Target-only edits retain order, grants and disabled flags.
                rules.push(rule.clone());
            }
        }
        for target in targets {
            let mut rule = previous
                .remove(&target)
                .unwrap_or_else(|| new_serve_rule(protocol, target, None));
            if let Some(peers) = &allowed_peers {
                rule.enabled = true;
                rule.allowed_peers.clone_from(peers);
            }
            rules.push(rule);
        }
        self.rules = ServeWhitelist::try_from(rules)?;
        self.set_master_enabled(protocol, true);
        Ok(())
    }

    fn master_enabled(&self, protocol: Protocol) -> bool {
        match protocol {
            Protocol::Tcp => self.tcp_enabled,
            Protocol::Udp => self.udp_enabled,
        }
    }

    fn set_master_enabled(&mut self, protocol: Protocol, enabled: bool) {
        match protocol {
            Protocol::Tcp => self.tcp_enabled = enabled,
            Protocol::Udp => self.udp_enabled = enabled,
        }
    }

    pub(crate) fn provider_enabled(&self, protocol: Protocol) -> bool {
        self.master_enabled(protocol)
            && self
                .rules
                .rules()
                .iter()
                .any(|rule| rule.enabled && rule.protocol == protocol.into())
    }
}

#[derive(Default)]
struct State {
    access: Option<Arc<ServiceAccess>>,
    serve: ServeConfig,
    listeners: BTreeMap<u64, Listener>,
    flows: BTreeMap<u64, Flow>,
    receivers: BTreeMap<u64, Receiver>,
    channels: BTreeMap<String, ChannelAttachment>,
    closed: bool,
}

impl State {
    fn check_provider(
        &self,
        peer: VerifyingKey,
        protocol: Protocol,
    ) -> Result<(), ServiceDeniedReason> {
        if self.closed || !self.serve.provider_enabled(protocol) {
            return Err(ServiceDeniedReason::Disabled);
        }
        let access = self
            .access
            .as_ref()
            .filter(|access| access.member(access.local))
            .ok_or(ServiceDeniedReason::PeerNotAuthorized)?;
        access.check_service_access(protocol.service(), peer, true)
    }

    fn provider_rule(
        &self,
        peer: VerifyingKey,
        protocol: Protocol,
        target: SocketAddr,
    ) -> Result<&ServeRule, ClientError> {
        self.check_provider(peer, protocol)?;
        Ok(self
            .serve
            .rules
            .authorize_target(peer, target, protocol.into())?)
    }

    fn still_serves(
        &self,
        peer: VerifyingKey,
        protocol: Protocol,
        target: SocketAddr,
        rule: &str,
    ) -> bool {
        self.provider_rule(peer, protocol, target)
            .is_ok_and(|current| current.id == rule)
    }

    /// Both signed ACL updates and local serve edits reach this fence under the
    /// same lock used to authorize and register flows and their replacement carriers.
    fn retire_unauthorized(&self) {
        for receiver in self.receivers.values() {
            let permitted = match &receiver.target {
                Some((target, rule)) => {
                    self.still_serves(receiver.peer, receiver.protocol, *target, rule)
                }
                None => self
                    .check_provider(receiver.peer, receiver.protocol)
                    .is_ok(),
            };
            if !permitted && !receiver.cancel.is_cancelled() {
                receiver.cancel.cancel();
                receiver
                    .connection
                    .abort(1, b"forward receiver authorization ended");
            }
        }
        let can_contact = |peer, protocol| {
            self.access
                .as_ref()
                .is_some_and(|access| forwarding::peer_permitted(access, peer, protocol))
        };
        for flow in self.flows.values() {
            let permitted = match &flow.serve_rule {
                Some(rule) => self.still_serves(flow.peer, flow.protocol, flow.target, rule),
                None => can_contact(flow.peer, flow.protocol),
            };
            if !permitted {
                // A receiver may already have cancelled this flow's child token,
                // but the flow can own a different, replacement transport.
                flow.cancel.cancel();
                if let Some(connection) = &flow.connection {
                    connection.abort(1, b"forward authorization ended");
                }
            }
        }
        for listener in self.listeners.values() {
            if !can_contact(listener.peer, listener.protocol) {
                listener.cancel.cancel();
            }
        }
    }

    fn can_start_listener(&self, peer: VerifyingKey, protocol: Protocol) -> bool {
        !self.closed
            && self
                .listeners
                .values()
                .filter(|listener| listener.active())
                .count()
                < MAX_LISTENERS
            && self
                .access
                .as_ref()
                .is_some_and(|access| forwarding::peer_permitted(access, peer, protocol))
    }
}

const MAX_OPEN_HANDSHAKES: usize = MAX_FLOWS * 2;

#[derive(Default)]
struct HandshakeState {
    closed: bool,
    cancel: CancellationToken,
    tasks: JoinSet<()>,
}

pub(crate) struct NativeForwarding {
    handles: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "nat-lab-test-hooks")]
    channel_hooks: Arc<crate::business_channel::TestHooks>,
    #[cfg(feature = "nat-lab-test-hooks")]
    ready_hook: Arc<crate::native_member_services::ReadyHook>,
    #[cfg(feature = "nat-lab-test-hooks")]
    target_send_buffer: std::sync::atomic::AtomicUsize,
    state: Mutex<State>,
    pub(crate) channel_budget: Arc<ChannelContext>,
    setup: tokio::sync::Mutex<()>,
    gate: crate::admission_gate::AdmissionGate,
    joined: tokio::sync::Notify,
    handshakes: Mutex<HandshakeState>,
    receiver_tasks: tokio::sync::Mutex<JoinSet<()>>,
}
pub(crate) struct ForwardingOwner(pub Arc<NativeForwarding>);
impl Drop for ForwardingOwner {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}
struct FlowOwner {
    runtime: Arc<NativeForwarding>,
    id: u64,
    cancel: CancellationToken,
}
impl FlowOwner {
    fn datagram_dropped(&self) {
        if let Some(flow) = self.runtime.state.lock().unwrap().flows.get_mut(&self.id) {
            flow.dropped_datagrams = flow.dropped_datagrams.saturating_add(1);
        }
    }
}
impl Drop for FlowOwner {
    fn drop(&mut self) {
        let flow = {
            let mut state = self.runtime.state.lock().unwrap();
            let flow = state.flows.remove(&self.id);
            if let Some(id) = flow.as_ref().and_then(|flow| flow.channel.as_ref()) {
                state.channels.remove(id);
            }
            flow
        };
        self.cancel.cancel();
        if let Some(flow) = flow {
            if let Some(connection) = flow.connection {
                connection.end(b"forward flow ended");
            }
        }
        self.runtime.joined.notify_waiters();
    }
}
struct ReceiverOwner {
    runtime: Arc<NativeForwarding>,
    id: u64,
    cancel: CancellationToken,
}
impl Drop for ReceiverOwner {
    fn drop(&mut self) {
        let receiver = self
            .runtime
            .state
            .lock()
            .unwrap()
            .receivers
            .remove(&self.id);
        if let Some(receiver) = receiver {
            receiver.connection.end(b"forward receiver ended");
        }
        self.runtime.joined.notify_waiters();
    }
}
impl NativeForwarding {
    pub fn new(
        gate: crate::admission_gate::AdmissionGate,
        policy: forwarding::ChannelPolicy,
        handles: Arc<std::sync::atomic::AtomicU64>,
    ) -> Result<Arc<Self>, std::io::Error> {
        Ok(Arc::new(Self {
            handles,
            channel_budget: ChannelContext::new(policy)?,
            #[cfg(feature = "nat-lab-test-hooks")]
            channel_hooks: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            ready_hook: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            target_send_buffer: Default::default(),
            state: Mutex::new(State::default()),
            setup: tokio::sync::Mutex::new(()),
            gate,
            joined: Default::default(),
            handshakes: Default::default(),
            receiver_tasks: Default::default(),
        }))
    }
    pub fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }
    pub(crate) fn enforce_shared_access(&self, access: Arc<ServiceAccess>) {
        {
            let mut state = self.state.lock().unwrap();
            state.access = Some(access.clone());
            state.retire_unauthorized();
        }
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            self.gate.update_service_policy(
                protocol.alpn(),
                access.guest_pairs_for(protocol.service()),
                Default::default(),
            );
        }
    }

    /// Admission and retirement share the same fence as the config swap.
    pub(crate) fn apply_serve_config(
        &self,
        prepare: impl FnOnce(&ServeConfig) -> Result<Option<ServeConfig>, ClientError>,
    ) -> Result<bool, ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("forwarding host closed".into());
        }
        let Some(config) = prepare(&state.serve)? else {
            return Ok(false);
        };
        state.serve = config;
        state.retire_unauthorized();
        Ok(true)
    }

    pub(crate) fn restore_serve_config(&self, config: ServeConfig) {
        self.state.lock().unwrap().serve = config;
    }
    /// Transfer a long-lived service flow out of the generic ingress handler.
    /// Full business capacity must leave normal policy/control receipt usable.
    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
        protocol: Protocol,
    ) -> Result<(), ClientError> {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let authorization = self.state.lock().unwrap().check_provider(peer, protocol);
        if let Err(denial) = authorization {
            if let Some(stream) = connection.take_channel()? {
                stream.finish_open(ChannelReady::Rejected).await?;
            } else {
                connection.abort(1, denial.to_string().as_bytes());
            }
            return Err(denial.into());
        }
        if let Some(mut stream) = connection.take_channel()? {
            if protocol != Protocol::Tcp {
                stream.finish_open(ChannelReady::Rejected).await?;
                return Err("paired forward requires TCP".into());
            }
            // Perform the bounded MemberTcpOpen handshake inside a dedicated,
            // separately-capped handshake task set so slow/stalled opens neither
            // block the shared member service accept loop nor consume active
            // receiver slots before validation.
            let spawn_result = {
                let mut handshakes = self.handshakes.lock().unwrap();
                while handshakes.tasks.try_join_next().is_some() {}
                if handshakes.closed {
                    Err((stream, ChannelReady::Rejected))
                } else if handshakes.tasks.len() >= MAX_OPEN_HANDSHAKES {
                    Err((stream, ChannelReady::Busy))
                } else {
                    let handshake_cancel = handshakes.cancel.clone();
                    let runtime = self.clone();
                    handshakes.tasks.spawn(async move {
                        let open: MemberTcpOpen = tokio::select! {
                            biased;
                            _ = handshake_cancel.cancelled() => {
                                connection.abort(1, b"forward stopped");
                                return;
                            }
                            result = tokio::time::timeout(
                                Duration::from_secs(10),
                                stream.control.read_control(),
                            ) => match result {
                                Ok(Ok(open)) => open,
                                _ => {
                                    connection.abort(1, b"forward open invalid");
                                    return;
                                }
                            },
                        };
                        if stream.attempt.matches(&open.channel).is_err() {
                            let _ = stream.finish_open(ChannelReady::OpenOutcomeUnknown).await;
                            connection.end(b"forward open attempt mismatch");
                            return;
                        }
                        let mut tasks = runtime.receiver_tasks.lock().await;
                        while tasks.try_join_next().is_some() {}
                        if handshake_cancel.is_cancelled() {
                            drop(tasks);
                            let _ = stream.finish_open(ChannelReady::Rejected).await;
                            return;
                        }
                        let owner = {
                            let mut state = runtime.state.lock().unwrap();
                            let existing_channel = state.channels.contains_key(&open.channel.id);
                            match state.provider_rule(peer, protocol, open.target).map(|rule| rule.id.clone()) {
                                Err(_) => Err(ChannelReady::Rejected),
                                Ok(_) if (!existing_channel
                                    && !open.channel.resume
                                    && state.flows.len() >= MAX_FLOWS)
                                    || state.receivers.len() >= MAX_FLOWS + state.channels.len() =>
                                {
                                    Err(ChannelReady::Busy)
                                }
                                Ok(rule) => allocate_service_handle(&runtime.handles)
                                    .map_err(|_| ChannelReady::Busy)
                                    .map(|id| {
                                        let cancel = CancellationToken::new();
                                        state.receivers.insert(
                                            id,
                                            Receiver {
                                                peer,
                                                protocol,
                                                target: Some((open.target, rule)),
                                                cancel: cancel.clone(),
                                                connection: connection.clone(),
                                            },
                                        );
                                        ReceiverOwner { runtime: runtime.clone(), id, cancel }
                                    }),
                            }
                        };
                        let owner = match owner {
                            Ok(owner) => owner,
                            Err(ready) => {
                                drop(tasks);
                                let _ = stream.finish_open(ready).await;
                                return;
                            }
                        };
                        let serve_runtime = runtime.clone();
                        tasks.spawn(async move {
                            let work = async {
                                let result = serve_runtime
                                    .serve_channel(stream, connection.clone(), &owner, peer, open)
                                    .await;
                                connection.end(b"forward provider ended");
                                result
                            };
                            tokio::select! { biased; _ = owner.cancel.cancelled() => {}, _ = work => {} }
                        });
                    });
                    Ok(())
                }
            };
            if let Err((stream, ready)) = spawn_result {
                stream.finish_open(ready).await?;
                return Err("forward receiver unavailable".into());
            }
            return Ok(());
        }
        if protocol == Protocol::Tcp && connection.is_member() {
            connection.abort(1, b"member TCP requires a paired carrier");
            return Err("member TCP requires a paired carrier".into());
        }
        let mut tasks = self.receiver_tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        let owner = {
            let mut state = self.state.lock().unwrap();
            if state.check_provider(peer, protocol).is_err() {
                Err(ChannelReady::Rejected)
            } else if state.receivers.len() >= MAX_FLOWS + state.channels.len() {
                Err(ChannelReady::Busy)
            } else {
                let id = allocate_service_handle(&self.handles)?;
                let cancel = CancellationToken::new();
                state.receivers.insert(
                    id,
                    Receiver {
                        peer,
                        protocol,
                        target: None,
                        cancel: cancel.clone(),
                        connection: connection.clone(),
                    },
                );
                Ok(ReceiverOwner {
                    runtime: self.clone(),
                    id,
                    cancel,
                })
            }
        };
        let owner = match owner {
            Ok(owner) => owner,
            Err(_) => {
                drop(tasks);
                connection.abort(1, b"forward receiver unavailable");
                return Err("forward receiver unavailable".into());
            }
        };
        let runtime = self.clone();
        tasks.spawn(async move {
            let work = runtime.serve(connection, protocol, &owner);
            tokio::select! { biased; _ = owner.cancel.cancelled() => {}, _ = work => {} }
        });
        Ok(())
    }
    fn claim(
        self: &Arc<Self>,
        peer: VerifyingKey,
        protocol: Protocol,
        target: SocketAddr,
        receiver: Option<&ReceiverOwner>,
        cancel: CancellationToken,
    ) -> Result<FlowOwner, ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.closed || cancel.is_cancelled() {
            return Err("forward stopped".into());
        }
        let serve_rule = if let Some(receiver) = receiver {
            let rule = state.provider_rule(peer, protocol, target)?.id.clone();
            let receiver = state
                .receivers
                .get_mut(&receiver.id)
                .ok_or("forward receiver ended")?;
            receiver.target = Some((target, rule.clone()));
            Some(rule)
        } else {
            if !state
                .access
                .as_ref()
                .is_some_and(|access| forwarding::peer_permitted(access, peer, protocol))
            {
                return Err("forward unavailable or denied".into());
            }
            None
        };
        let flow = Flow {
            peer,
            protocol,
            target,
            serve_rule,
            cancel: cancel.clone(),
            connection: None,
            dropped_datagrams: 0,
            channel: None,
        };
        if state.flows.len() >= MAX_FLOWS {
            return Err(if receiver.is_some() {
                OpenBusy.into()
            } else {
                "local forward capacity reached".into()
            });
        }
        let id = allocate_service_handle(&self.handles)?;
        state.flows.insert(id, flow);
        Ok(FlowOwner {
            runtime: self.clone(),
            id,
            cancel,
        })
    }
    fn attach(&self, owner: &FlowOwner, connection: ServiceTransport) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        let flow = state.flows.get_mut(&owner.id).ok_or("forward ended")?;
        if flow.cancel.is_cancelled() {
            connection.abort(0, b"forward stopped");
            return Err("forward stopped".into());
        }
        flow.connection = Some(connection);
        Ok(())
    }
    fn cancel_all(&self) {
        {
            let mut handshakes = self.handshakes.lock().unwrap();
            handshakes.closed = true;
            handshakes.cancel.cancel();
        }
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        for listener in state.listeners.values() {
            listener.cancel.cancel();
        }
        for flow in state.flows.values() {
            flow.cancel.cancel();
            if let Some(connection) = &flow.connection {
                connection.abort(0, b"forward stopped");
            }
        }
        for receiver in state.receivers.values() {
            receiver.cancel.cancel();
            receiver.connection.abort(0, b"forward receiver stopped");
        }
    }
    pub async fn close(&self) -> Result<(), ClientError> {
        self.cancel_all();
        let _setup = self.setup.lock().await;
        let listeners = std::mem::take(&mut self.state.lock().unwrap().listeners);
        let mut failed = false;
        for (_, listener) in listeners {
            failed |= listener.join.await.is_err();
        }
        let mut handshakes = std::mem::take(&mut self.handshakes.lock().unwrap().tasks);
        while let Some(result) = handshakes.join_next().await {
            failed |= result.is_err();
        }
        let mut tasks = self.receiver_tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            failed |= result.is_err();
        }
        if failed {
            return Err("forward listener failed".into());
        }
        Ok(())
    }
    pub(crate) async fn join_retired(&self, protocol: Protocol) -> Result<(), ClientError> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = self.joined.notified();
                let pending = {
                    let state = self.state.lock().unwrap();
                    state.receivers.values().any(|receiver| {
                        receiver.protocol == protocol && receiver.cancel.is_cancelled()
                    }) || state.flows.values().any(|flow| {
                        flow.serve_rule.is_some()
                            && flow.protocol == protocol
                            && flow.cancel.is_cancelled()
                    })
                };
                if !pending {
                    break;
                }
                done.await;
            }
        })
        .await?;
        Ok(())
    }
    pub fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({"channel_buffers":self.channel_budget.status(),"native_listener":true,"provider":true,"max_listeners":MAX_LISTENERS,"max_flows":MAX_FLOWS,
            "serve_rules":state.serve.rules,"active_flows":state.flows.len(),"provider_workers":state.receivers.len(),"max_provider_workers":MAX_FLOWS + state.channels.len(),
            "services":([Protocol::Tcp,Protocol::Udp].map(|protocol| {
                let master_enabled = state.serve.master_enabled(protocol);
                let targets: BTreeSet<_> = state.serve.rules.rules().iter()
                    .filter(|rule| master_enabled && rule.enabled && rule.protocol == protocol.into())
                    .map(|rule| rule.target).collect();
                let enabled = !targets.is_empty();
                json!({"protocol":protocol,"enabled":enabled,"master_enabled":master_enabled,"targets":enabled.then_some(targets)})
            })),
            "flows":state.flows.iter().map(|(id,flow)|json!({"id":id.to_string(),"protocol":flow.protocol,"peer":flow.peer,
                "target":flow.target,"provider":flow.serve_rule.is_some(),"serve_rule":flow.serve_rule,"channel":flow.channel,"dropped_datagrams":flow.dropped_datagrams,"transport":flow.connection.as_ref().map(ServiceTransport::status)})).collect::<Vec<_>>(),
            "listeners":state.listeners.iter().map(|(id,l)|json!({"id":id.to_string(),"protocol":l.protocol,"peer":l.peer,
                "target":l.target,"listen":l.listen,"running":l.active(),
                "counters":*l.counters.lock().unwrap()})).collect::<Vec<_>>()})
    }
    pub(crate) fn provider_enabled(&self, protocol: Protocol) -> bool {
        self.state.lock().unwrap().serve.provider_enabled(protocol)
    }

    pub(crate) fn provider_status(&self, protocol: Protocol) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        (
            state.serve.master_enabled(protocol),
            state.serve.provider_enabled(protocol),
        )
    }
    async fn serve(
        self: &Arc<Self>,
        connection: ServiceTransport,
        protocol: Protocol,
        receiver: &ReceiverOwner,
    ) -> Result<(), ClientError> {
        // Paired carriers are handled before this worker is started.
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let result = async {
            let mut stream = tokio::time::timeout(Duration::from_secs(10), connection.stream(false)).await??;
            let open: forwarding::Open = tokio::time::timeout(Duration::from_secs(10), stream.read_control()).await??;
            open.validate(protocol)?;
            let owner = match self.claim(peer, protocol, open.target, Some(receiver), receiver.cancel.child_token()) {
                Ok(owner) => owner,
                Err(denial) => {
                    stream.write_control(&forwarding::Ready { connected: false }).await?;
                    stream.finish()?;
                    // Let the rejection reach the caller before closing its legacy connection.
                    let _ = tokio::time::timeout(Duration::from_secs(5), stream.wait_until_sent()).await;
                    return Err(denial);
                }
            };
            self.attach(&owner, connection.clone())?;
            tokio::select! {
                biased;
                _ = owner.cancel.cancelled() => Err("forward stopped".into()),
                result = async {
                    match protocol {
                        Protocol::Tcp => {
                            let socket = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(open.target)).await??;
                            stream.write_control(&forwarding::Ready { connected: true }).await?;
                            match open.tcp_response_bytes {
                                Some(bytes) => forwarding::serve_tcp_exchange(stream, socket, bytes).await?,
                                None => tcp_bridge(socket, stream).await?,
                            }
                            // Preserve final bytes until the consumer releases its reader.
                            tokio::time::timeout(IDLE, connection.wait_for_drain()).await?;
                            Ok(())
                        },
                        Protocol::Udp => {
                            let socket = UdpSocket::bind(wildcard(open.target)).await?;
                            socket.connect(open.target).await?;
                            stream.write_control(&forwarding::Ready { connected: true }).await?;
                            udp_bridge(socket, stream, &owner).await
                        }
                    }
                } => result,
            }
        }.await;
        connection.end(b"forward provider ended");
        result
    }
    async fn reserve_channel(
        self: &Arc<Self>,
        receiver: &ReceiverOwner,
        peer: VerifyingKey,
        open: &MemberTcpOpen,
        stream: &BoundChannel,
    ) -> Result<ChannelOpen, ClientError> {
        let target = open.target;
        let request = &open.channel;
        // Serialize only the reservation. The target connect happens after it,
        // so concurrent copies of one Open can never create another socket.
        let _setup = self.setup.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if receiver.cancel.is_cancelled()
                || state.provider_rule(peer, Protocol::Tcp, target).is_err()
            {
                return Ok(ChannelOpen::Decline(ChannelReady::Rejected));
            }
            if let Some(retained) = state.channels.get_mut(&request.id) {
                if retained.peer != peer || retained.target != target || retained.mode != open.mode
                {
                    return Err("business channel identity mismatch".into());
                }
                let stopped = retained
                    .cancel
                    .is_cancelled()
                    .then_some(ChannelReady::Ended);
                return Ok(match retained.slot.reserve(request, stopped) {
                    Ok(slot) => ChannelOpen::Replace(slot),
                    Err(ReplacementDenied::Duplicate) => {
                        ChannelOpen::Duplicate(retained.connected.clone())
                    }
                    Err(ReplacementDenied::Reply(ChannelReady::Rejected)) => {
                        return Err("business channel identity mismatch".into());
                    }
                    Err(ReplacementDenied::Reply(ready)) => ChannelOpen::Decline(ready),
                });
            }
        }
        let (slot, replacements) = match stream.open_slot(request) {
            Ok(channel) => channel,
            Err(ready) => return Ok(ChannelOpen::Decline(ready)),
        };
        let owner = self.claim(
            peer,
            Protocol::Tcp,
            target,
            Some(receiver),
            receiver.cancel.child_token(),
        )?;
        let (connected, outcome) = tokio::sync::watch::channel(false);
        let mut state = self.state.lock().unwrap();
        state.flows.get_mut(&owner.id).unwrap().channel = Some(request.id.clone());
        state.channels.insert(
            request.id.clone(),
            ChannelAttachment {
                peer,
                target,
                mode: open.mode,
                slot,
                connected: outcome,
                cancel: owner.cancel.clone(),
            },
        );
        Ok(ChannelOpen::New {
            owner,
            replacements,
            connected,
        })
    }

    async fn serve_channel(
        self: &Arc<Self>,
        stream: BoundChannel,
        transport: ServiceTransport,
        receiver: &ReceiverOwner,
        peer: VerifyingKey,
        open: MemberTcpOpen,
    ) -> Result<(), ClientError> {
        let reservation = self.reserve_channel(receiver, peer, &open, &stream).await;
        let target = open.target;
        let (owner, replacements, connected) = match reservation {
            Err(error) => {
                let ready = if error.is::<OpenBusy>() {
                    ChannelReady::Busy
                } else {
                    ChannelReady::Rejected
                };
                stream.finish_open(ready).await?;
                return Err(error);
            }
            Ok(reserv) => match reserv {
                ChannelOpen::New {
                    owner,
                    replacements,
                    connected,
                } => (owner, replacements, connected),
                ChannelOpen::Replace(slot) => {
                    slot.send((transport, stream));
                    return Ok(());
                }
                ChannelOpen::Duplicate(mut connected) => {
                    let available = tokio::time::timeout(Duration::from_secs(10), async {
                        while !*connected.borrow_and_update() {
                            if connected.changed().await.is_err() {
                                return false;
                            }
                        }
                        true
                    })
                    .await?;
                    stream
                        .finish_open(if available {
                            ChannelReady::Connected { attached: false }
                        } else {
                            ChannelReady::Ended
                        })
                        .await?;
                    return Ok(());
                }
                ChannelOpen::Decline(ready) => {
                    stream.finish_open(ready).await?;
                    return Ok(());
                }
            },
        };
        self.attach(&owner, transport.clone())?;
        tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => Err("forward stopped".into()),
            result = async {
                let socket = match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(target)).await {
                    Ok(Ok(socket)) => socket,
                    _ => {
                        stream.finish_open(ChannelReady::Rejected).await?;
                        return Ok(());
                    }
                };
                #[cfg(feature = "nat-lab-test-hooks")]
                {
                    let size = self.target_send_buffer.load(std::sync::atomic::Ordering::Relaxed);
                    if size > 0 { socket2::SockRef::from(&socket).set_send_buffer_size(size)?; }
                }
                connected.send_replace(true);
                let (read, write) = socket.into_split();
                let channel = BusinessChannel::tcp_responder(self.channel_budget.clone(), open.mode);
                #[cfg(feature = "nat-lab-test-hooks")]
                let channel = self.instrument_channel(channel);
                let network = async {
                    #[cfg(feature = "nat-lab-test-hooks")]
                    let ready_hook = self.ready_hook.clone();
                    // The channel fence aborts both streams on business failure.
                    // Only the final, successful pair needs a TCP drain.
                    let last = channel.serve_provider(
                        (transport, stream),
                        replacements,
                        "business channel ended",
                        |next| {
                            self.attach(&owner, next.clone())?;
                            Ok(next)
                        },
                        #[cfg(feature = "nat-lab-test-hooks")]
                        move |transport: &ServiceTransport| ready_hook.clone().wait(transport.clone()),
                        #[cfg(not(feature = "nat-lab-test-hooks"))]
                        async |_| Ok(()),
                    ).await?;
                    tokio::time::timeout(IDLE, last.wait_for_drain()).await?;
                    Ok(())
                };
                channel.run(read, write, network).await
            } => result,
        }
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    fn instrument_channel(&self, mut channel: BusinessChannel) -> BusinessChannel {
        channel.set_test_hooks(self.channel_hooks.clone());
        channel
    }

    fn outgoing_channel(
        &self,
        owner: &FlowOwner,
        request: &ChannelRequest,
    ) -> Result<BusinessChannel, ClientError> {
        self.state
            .lock()
            .unwrap()
            .flows
            .get_mut(&owner.id)
            .ok_or("forward ended")?
            .channel = Some(request.id.clone());
        let channel = BusinessChannel::new(self.channel_budget.clone(), ChannelClass::Forwarding);
        #[cfg(feature = "nat-lab-test-hooks")]
        let channel = self.instrument_channel(channel);
        Ok(channel)
    }

    async fn carry_outgoing(
        &self,
        channel: &BusinessChannel,
        resources: &crate::resources::ResourceEndpoint,
        address: EndpointAddr,
        target: SocketAddr,
        (transport, stream, request): (ServiceTransport, BoundChannel, ChannelRequest),
        mode: TcpMode,
        owner: &FlowOwner,
    ) -> Result<(), ClientError> {
        channel
            .carry_tcp(target, mode, transport, stream, request, |at, previous| {
                let address = address.clone();
                async move {
                    let (next, stream, request) = resources
                        .reconnect_channel(address, MemberService::TcpChannel, at, &previous)
                        .await?;
                    self.attach(owner, next.clone())?;
                    Ok((next, stream, request))
                }
            })
            .await
    }
}

fn wildcard(target: SocketAddr) -> SocketAddr {
    SocketAddr::new(
        if target.is_ipv4() {
            "0.0.0.0".parse().unwrap()
        } else {
            "::".parse().unwrap()
        },
        0,
    )
}

async fn tcp_bridge(socket: TcpStream, stream: DataStream) -> Result<(), ClientError> {
    let (mut local_read, mut local_write) = socket.into_split();
    let (mut remote_write, mut remote_read) = stream.split();
    let result = {
        let upload = async {
            let mut buffer = vec![0u8; crate::data_stream::CHUNK_BYTES];
            loop {
                let count = tokio::time::timeout(IDLE, local_read.read(&mut buffer)).await??;
                if count == 0 {
                    remote_write.finish()?;
                    return Ok::<_, ClientError>(());
                }
                remote_write.write_chunk(&buffer[..count]).await?;
            }
        };
        let download = async {
            loop {
                let bytes = match remote_read.read_chunk_or_end().await? {
                    Some(bytes) => bytes,
                    None => {
                        local_write.shutdown().await?;
                        return Ok::<_, ClientError>(());
                    }
                };
                tokio::time::timeout(IDLE, local_write.write_all(&bytes)).await??;
            }
        };
        tokio::try_join!(upload, download)
    };
    if result.is_err() {
        remote_write.cancel();
        remote_read.cancel();
    }
    result?;
    Ok(())
}
/// None means one unsupported host datagram was consumed. Other receive errors
/// remain errors; they must not be silently converted into a packet drop.
async fn receive_udp_datagram(
    socket: &UdpSocket,
    bytes: &mut [u8],
) -> std::io::Result<Option<(usize, SocketAddr)>> {
    match socket.recv_from(bytes).await {
        Ok((count, _)) if count > forwarding::MAX_DATAGRAM => Ok(None),
        Ok(value) => Ok(Some(value)),
        // Windows consumes the oversized message and returns WSAEMSGSIZE.
        // This also protects the listener if an OS supports a larger payload
        // than the fixed full ordinary-UDP buffer above.
        Err(error) if error.raw_os_error() == Some(10040) => Ok(None),
        Err(error) => Err(error),
    }
}

struct UdpActivity(tokio::sync::watch::Sender<Instant>);

impl UdpActivity {
    fn new(now: Instant) -> Self {
        Self(tokio::sync::watch::channel(now).0)
    }

    fn record(&self, now: Instant) {
        self.0.send_replace(now);
    }

    fn deadline(&self) -> Instant {
        *self.0.borrow() + IDLE
    }

    async fn wait_for_idle(&self) {
        loop {
            let deadline = self.deadline();
            if Instant::now() >= deadline {
                return;
            }
            // Activity can only move the deadline later. Recheck when the old
            // deadline fires, without waking the timer for every datagram.
            tokio::time::sleep_until(deadline).await;
        }
    }
}

async fn udp_bridge(
    socket: UdpSocket,
    stream: DataStream,
    owner: &FlowOwner,
) -> Result<(), ClientError> {
    let (mut write, mut read) = stream.split();
    let activity = UdpActivity::new(Instant::now());
    let upload = async {
        loop {
            let bytes = read.read_chunk_without_timeout().await?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "application stream ended")
            })?;
            if bytes.len() > forwarding::MAX_DATAGRAM {
                return Err("UDP datagram too large".into());
            }
            socket.send(&bytes).await?;
            activity.record(Instant::now());
        }
        #[allow(unreachable_code)]
        Ok::<_, ClientError>(())
    };
    let download = async {
        let mut bytes = vec![0u8; UDP_RECEIVE_BYTES];
        loop {
            let Some((count, _)) = receive_udp_datagram(&socket, &mut bytes).await? else {
                owner.datagram_dropped();
                continue;
            };
            write.write_chunk(&bytes[..count]).await?;
            activity.record(Instant::now());
        }
        #[allow(unreachable_code)]
        Ok::<_, ClientError>(())
    };
    tokio::select! {
        biased;
        _ = activity.wait_for_idle() => Ok(()),
        result = async { tokio::try_join!(upload, download).map(|_| ()) } => result,
    }
}

fn enqueue_datagram(sender: &tokio::sync::mpsc::Sender<Vec<u8>>, bytes: &[u8]) -> bool {
    let Ok(permit) = sender.try_reserve() else {
        return false;
    };
    permit.send(bytes.to_vec());
    true
}

async fn udp_consumer(
    socket: Arc<UdpSocket>,
    source: SocketAddr,
    first: Vec<u8>,
    mut pending: tokio::sync::mpsc::Receiver<Vec<u8>>,
    stream: DataStream,
) -> Result<(), ClientError> {
    let (mut write, mut read) = stream.split();
    let activity = UdpActivity::new(Instant::now());
    let upload = async {
        write.write_chunk(&first).await?;
        drop(first);
        activity.record(Instant::now());
        while let Some(bytes) = pending.recv().await {
            write.write_chunk(&bytes).await?;
            activity.record(Instant::now());
        }
        Ok::<_, ClientError>(())
    };
    let download = async {
        loop {
            let bytes = read.read_chunk_without_timeout().await?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "application stream ended")
            })?;
            if bytes.len() > forwarding::MAX_DATAGRAM {
                return Err("UDP datagram too large".into());
            }
            socket.send_to(&bytes, source).await?;
            activity.record(Instant::now());
        }
        #[allow(unreachable_code)]
        Ok::<_, ClientError>(())
    };
    tokio::select! {
        biased;
        _ = activity.wait_for_idle() => Ok(()),
        result = async { tokio::try_join!(upload, download).map(|_| ()) } => result,
    }
}

impl NativeClient {
    /// Constrain the real provider socket in a bounded-exchange backpressure fixture.
    #[cfg(feature = "nat-lab-test-hooks")]
    #[doc(hidden)]
    pub fn test_forwarding_target_send_buffer(&self, bytes: usize) {
        self.runtime()
            .forwarding
            .target_send_buffer
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    #[doc(hidden)]
    pub fn test_forwarding_target_write_waits(&self) -> u64 {
        self.runtime()
            .forwarding
            .channel_hooks
            .write_waits
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_forward_ready(&self, paused: bool) {
        self.runtime().forwarding.ready_hook.set_paused(paused);
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_channel_buffers(&self) -> Value {
        self.runtime().forwarding.channel_budget.status()
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_channel_progress(&self, paused: bool) -> u64 {
        let client_runtime = self.runtime();
        use std::sync::atomic::Ordering;
        client_runtime
            .forwarding
            .channel_hooks
            .paused
            .store(paused, Ordering::SeqCst);
        client_runtime.forwarding.channel_budget.notify();
        client_runtime
            .forwarding
            .channel_hooks
            .suppressed
            .load(Ordering::SeqCst)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_forward_reconciliation(&self, paused: bool) {
        let runtime = self.runtime();
        runtime
            .forwarding
            .channel_hooks
            .reconciliation_paused
            .store(paused, std::sync::atomic::Ordering::SeqCst);
        runtime.forwarding.channel_budget.notify();
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_forward_reconciliation(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::SeqCst;
        let runtime = self.runtime();
        let hooks = &runtime.forwarding.channel_hooks;
        (
            hooks.reconciliation_snapshots.load(SeqCst),
            hooks.recovery_windows.load(SeqCst),
        )
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_interrupt_forward_control(&self, id: &str) -> bool {
        let Ok(id) = id.parse() else { return false };
        let runtime = self.runtime();
        let state = runtime.forwarding.state.lock().unwrap();
        state
            .flows
            .get(&id)
            .and_then(|flow| flow.connection.as_ref())
            .is_some_and(ServiceTransport::test_interrupt_channel_control)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_limit_channel_delivery(&self, bytes: u64) {
        let client_runtime = self.runtime();
        client_runtime
            .forwarding
            .channel_hooks
            .delivery_limit
            .store(bytes, std::sync::atomic::Ordering::SeqCst);
        client_runtime.forwarding.channel_budget.notify();
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_forget_forward_open(&self, id: &str) {
        let client_runtime = self.runtime();
        client_runtime
            .forwarding
            .state
            .lock()
            .unwrap()
            .channels
            .remove(id);
    }

    /// TCP returns exactly the requested bytes after the provider delivers
    /// the request and its EOF. UDP returns one whole datagram, even if empty.
    pub async fn forward_exchange(
        &self,
        address: EndpointAddr,
        operation: Exchange,
        target: SocketAddr,
        payload: &[u8],
    ) -> Result<Vec<u8>, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        operation.validate(payload)?;
        let protocol = operation.protocol();
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let owner = client_runtime.forwarding.claim(
            peer,
            protocol,
            target,
            None,
            CancellationToken::new(),
        )?;
        tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => Err("forward stopped".into()),
            result = async {
                let resources = &client_runtime.resources;
                let forwarding = &client_runtime.forwarding;
                let contact = resources.dial_service(address.clone(), protocol.into()).await?;
                if let Exchange::Tcp { response_bytes } = operation && contact.is_member() {
                    let carrier = contact.channel(MemberService::TcpChannel, None).await?;
                    forwarding.attach(&owner, carrier.0.clone())?;
                    let channel = forwarding.outgoing_channel(&owner, &carrier.2)?;
                    let network = forwarding.carry_outgoing(&channel, resources, address, target, carrier, TcpMode::Exchange, &owner);
                    return channel.exchange_tcp(payload, response_bytes, network).await;
                }
                let connection = contact.open(protocol.into()).await?;
                client_runtime.forwarding.attach(&owner, connection.clone())?;
                let stream = connection.stream(true).await?;
                Ok(forwarding::exchange(stream, target, payload, operation).await?)
            } => result,
        }
    }
    /// Cancel a concrete flow observed through forwarding_status and await its
    /// owner, including a transport setup which has actually returned Pending.
    pub async fn cancel_forwarding_flow(&self, id: &str) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        let id: u64 = id.parse()?;
        let (cancel, connection) = {
            let state = client_runtime.forwarding.state.lock().unwrap();
            let flow = state.flows.get(&id).ok_or("unknown forward flow")?;
            (flow.cancel.clone(), flow.connection.clone())
        };
        cancel.cancel();
        if let Some(connection) = connection {
            connection.abort(0, b"forward flow cancelled");
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = client_runtime.forwarding.joined.notified();
                if !client_runtime
                    .forwarding
                    .state
                    .lock()
                    .unwrap()
                    .flows
                    .contains_key(&id)
                {
                    break;
                }
                done.await;
            }
        })
        .await?;
        Ok(())
    }
    pub async fn enable_forwarding(
        &self,
        protocol: Protocol,
        targets: Vec<SocketAddr>,
    ) -> Result<Value, ClientError> {
        self.update_serve_config(ServeEdit::EnableTargets {
            protocol,
            targets,
            allowed_peers: None,
        })
        .await
    }

    pub(crate) fn serve_rule_summaries(&self) -> Vec<miocube_types::host_ipc::ServeRuleSummary> {
        let runtime = self.runtime();
        let web = runtime.web.provider_enabled();
        let state = runtime.forwarding.state.lock().unwrap();
        state.serve.rules.summaries(|protocol| match protocol {
            ServeProtocol::Tcp => state.serve.tcp_enabled,
            ServeProtocol::Udp => state.serve.udp_enabled,
            ServeProtocol::WebTcp => web,
        })
    }

    pub fn serve_whitelist(&self) -> ServeWhitelist {
        self.runtime()
            .forwarding
            .state
            .lock()
            .unwrap()
            .serve
            .rules
            .clone()
    }

    /// Apply a local whitelist and await teardown of the flows it revokes.
    pub async fn set_serve_whitelist(
        &self,
        whitelist: ServeWhitelist,
    ) -> Result<Value, ClientError> {
        self.update_serve_config(ServeEdit::Replace(whitelist))
            .await
    }

    pub(crate) async fn set_forwarding_master(
        &self,
        protocol: Protocol,
        enabled: bool,
    ) -> Result<Value, ClientError> {
        self.update_serve_config(ServeEdit::SetMaster { protocol, enabled })
            .await
    }

    pub(crate) async fn update_serve_config(
        &self,
        edit: ServeEdit<'_>,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let forwarding = &client_runtime.forwarding;
        let _setup = forwarding.setup.lock().await;
        client_runtime
            .policy
            .commit_forwarding(forwarding, move |config| config.apply_edit(edit))
            .await?;
        Ok(forwarding.status())
    }

    pub async fn disable_forwarding(&self, protocol: Protocol) -> Result<Value, ClientError> {
        self.set_forwarding_master(protocol, false).await
    }
    pub fn forwarding_status(&self) -> Value {
        let client_runtime = self.runtime();
        client_runtime.forwarding.status()
    }

    /// Wait until this listener is no longer running, without consuming its join
    /// handle. The lease owner still calls stop_forwarding to reap the worker.
    pub(crate) async fn wait_forwarding_stopped(&self, id: &str) -> Result<(), ClientError> {
        let id = id.parse::<u64>()?;
        let stopped = self
            .runtime()
            .forwarding
            .state
            .lock()
            .unwrap()
            .listeners
            .get(&id)
            .map(|listener| listener.outcome.clone());
        if let Some(outcome) = stopped {
            Listener::stopped(outcome).await?;
        }
        Ok(())
    }

    pub async fn stop_forwarding(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let _setup = client_runtime.forwarding.setup.lock().await;
        let listener = client_runtime
            .forwarding
            .state
            .lock()
            .unwrap()
            .listeners
            .remove(&id.parse()?)
            .ok_or("unknown forward")?;
        listener.cancel.cancel();
        listener.join.await?;
        Ok(client_runtime.forwarding.status())
    }
    pub async fn start_forwarding(
        &self,
        address: EndpointAddr,
        protocol: Protocol,
        target: SocketAddr,
        bind: SocketAddr,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        if !bind.ip().is_loopback() {
            return Err("forward listener must use loopback".into());
        }
        let _setup = client_runtime.forwarding.setup.lock().await;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        {
            let state = client_runtime.forwarding.state.lock().unwrap();
            if !state.can_start_listener(peer, protocol) {
                return Err("forward unavailable or denied".into());
            }
        }
        let cancel = CancellationToken::new();
        let mut socket = match protocol {
            Protocol::Tcp => BoundSocket::Tcp(TcpListener::bind(bind).await?),
            Protocol::Udp => BoundSocket::Udp {
                socket: Arc::new(UdpSocket::bind(bind).await?),
                scratch: vec![0; UDP_RECEIVE_BYTES],
            },
        };
        let listen = socket.local_addr()?;
        let resources = client_runtime.resources.clone();
        let runtime = client_runtime.forwarding.clone();
        let child_cancel = cancel.clone();
        let counters = Arc::new(Mutex::new(ListenerCounters::default()));
        let worker_counters = counters.clone();
        let mut state = client_runtime.forwarding.state.lock().unwrap();
        if !state.can_start_listener(peer, protocol) {
            return Err("forward unavailable or denied".into());
        }
        let id = allocate_service_handle(&client_runtime.forwarding.handles)?;
        let (finished, outcome) = tokio::sync::watch::channel(None);
        // Stop child flows even if the worker is aborted.
        let stop_on_exit = cancel.clone().drop_guard();
        let join = tokio::spawn(async move {
            let _stop_on_exit = stop_on_exit;
            let mut tasks = JoinSet::new();
            let mut udp_peers = BTreeMap::<SocketAddr, tokio::sync::mpsc::Sender<Vec<u8>>>::new();
            let result = loop {
                tokio::select! {
                    biased;
                    _ = child_cancel.cancelled() => break Ok(()),
                    result = tasks.join_next(), if !tasks.is_empty() => { if let Some(Ok(Some(peer))) = result { udp_peers.remove(&peer); } },
                    result = socket.accept() => {
                        let input = match result {
                            Ok(input) => input,
                            Err(error) => break Err(error),
                        };
                        let input = match input {
                            Accepted::DroppedDatagram => {
                                worker_counters.lock().unwrap().dropped_datagrams += 1;
                                continue;
                            },
                            Accepted::Udp(socket, source, payload) => {
                                if let Some(sender) = udp_peers.get(&source) {
                                    if !enqueue_datagram(sender, payload) {
                                        worker_counters.lock().unwrap().dropped_datagrams += 1;
                                    }
                                    continue;
                                }
                                if tasks.len() >= MAX_FLOWS { worker_counters.lock().unwrap().dropped_datagrams += 1; continue; }
                                let (sender, receiver) = tokio::sync::mpsc::channel(16);
                                udp_peers.insert(source, sender);
                                Input::Udp(socket.clone(), source, payload.to_vec(), receiver)
                            },
                            Accepted::Tcp(socket) => {
                                if tasks.len() >= MAX_FLOWS { worker_counters.lock().unwrap().failed += 1; continue; }
                                Input::Tcp(socket)
                            },
                        };
                        worker_counters.lock().unwrap().accepted += 1;
                        let runtime = runtime.clone(); let resources = resources.clone(); let address = address.clone(); let cancel = child_cancel.child_token();
                        let counters = worker_counters.clone();
                        tasks.spawn(async move {
                            let source = match &input { Input::Udp(_, source, ..) => Some(*source), _ => None };
                            let mut original = None;
                            let result = async {
                                let owner = runtime.claim(peer, protocol, target, None, cancel.clone())?;
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err("forward stopped".into()),
                                    result = async {
                                        let contact = resources.dial_service(address.clone(), protocol.into()).await?;
                                        if protocol == Protocol::Tcp && contact.is_member() {
                                            let Input::Tcp(socket) = input else { unreachable!("TCP listener input") };
                                            let carrier = contact.channel(MemberService::TcpChannel, None).await?;
                                            original = Some(carrier.0.clone());
                                            runtime.attach(&owner, carrier.0.clone())?;
                                            let channel = runtime.outgoing_channel(&owner, &carrier.2)?;
                                            let network = runtime.carry_outgoing(&channel, &resources, address, target, carrier, TcpMode::Stream, &owner);
                                            let (read, write) = socket.into_split();
                                            return channel.run(read, write, network).await;
                                        }
                                        let connection = contact.open(protocol.into()).await?;
                                        original = Some(connection.clone());
                                        runtime.attach(&owner, connection.clone())?;
                                        match input {
                                            Input::Tcp(socket) => {
                                                let stream = forwarding::open_on_stream(connection.stream(true).await?, target).await?;
                                                tcp_bridge(socket, stream).await
                                            }
                                            Input::Udp(socket, source, payload, pending) => {
                                                let stream = forwarding::open_on_stream(connection.stream(true).await?, target).await?;
                                                udp_consumer(socket, source, payload, pending, stream).await
                                            }
                                        }
                                    } => result,
                                }
                            }.await;
                            let mut counters = counters.lock().unwrap();
                            if result.is_err() {
                                counters.failed += 1;
                                counters.last_error = Some(
                                    if result.as_ref().is_err_and(|error| error.is::<OpenOutcomeUnknown>()) {
                                        "open_outcome_unknown"
                                    } else if result.as_ref().is_err_and(|error| error.is::<OpenBusy>()) {
                                        "peer_busy_not_opened"
                                    } else if result.as_ref().err().is_some_and(|error| error.is::<RecoveryExpired>()) {
                                        "business_channel_recovery_expired"
                                    } else if original.as_ref().is_some_and(ServiceTransport::member_ended) {
                                        "member_connection_terminated"
                                    } else {
                                        "forward_flow_ended"
                                    }
                                );
                            }
                            else { counters.completed += 1; }
                            source
                        });
                    }
                }
            };
            finished.send_replace(Some(result));
            child_cancel.cancel();
            while tasks.join_next().await.is_some() {}
        });
        state.listeners.insert(
            id,
            Listener {
                peer,
                protocol,
                target,
                listen,
                cancel,
                join,
                outcome,
                counters,
            },
        );
        Ok(json!({"id":id.to_string(),"listen":listen,"protocol":protocol,"target":target}))
    }
}
enum BoundSocket {
    Tcp(TcpListener),
    Udp {
        socket: Arc<UdpSocket>,
        scratch: Vec<u8>,
    },
}
enum Accepted<'a> {
    Tcp(TcpStream),
    Udp(&'a Arc<UdpSocket>, SocketAddr, &'a [u8]),
    DroppedDatagram,
}
enum Input {
    Tcp(TcpStream),
    Udp(
        Arc<UdpSocket>,
        SocketAddr,
        Vec<u8>,
        tokio::sync::mpsc::Receiver<Vec<u8>>,
    ),
}
impl BoundSocket {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::Tcp(s) => s.local_addr(),
            Self::Udp { socket, .. } => socket.local_addr(),
        }
    }
    async fn accept(&mut self) -> std::io::Result<Accepted<'_>> {
        match self {
            Self::Tcp(s) => Ok(Accepted::Tcp(s.accept().await?.0)),
            Self::Udp { socket, scratch } => {
                let Some((count, peer)) = receive_udp_datagram(socket, scratch).await? else {
                    return Ok(Accepted::DroppedDatagram);
                };
                Ok(Accepted::Udp(socket, peer, &scratch[..count]))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manual_admission::AdmissionStage,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{Service, ServiceRule, now},
    };
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn serve_revocation_closes_all_matching_target_and_member_streams()
    -> Result<(), ClientError> {
        let work = tempfile::tempdir()?;
        let config = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![],
        });
        let provider = NativeClient::create_with_resources(
            work.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            config.clone(),
        )
        .await?;
        provider
            .export_recovery_card_to(work.path().join("card"), Some("test-passphrase"))
            .await?;
        provider.acknowledge_recovery_saved().await?;
        let invitation = provider.issue_precode(now() + 300, Some(1)).await?;
        let consumer = NativeClient::join_with_resources(
            work.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            config,
        )
        .await?;
        assert_eq!(
            consumer.request_admission(&invitation).await?,
            AdmissionStage::Complete
        );
        provider.sync_services(consumer.address()).await?;

        let peer = VerifyingKey::from_bytes(consumer.address().id.as_bytes())?;
        let provider_id = VerifyingKey::from_bytes(provider.address().id.as_bytes())?;
        let revision = provider
            .set_service_rule(
                provider_id,
                Service::TcpForward,
                None,
                ServiceRule {
                    allowed: BTreeSet::from([peer]),
                    ..Default::default()
                },
            )
            .await?;
        let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let unaffected = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let target_addr = target.local_addr()?;
        let unaffected_addr = unaffected.local_addr()?;
        // The signed ACL alone authorizes neither an absent target nor a
        // configured target that has no grant for this peer.
        assert!(provider.serve_whitelist().rules().is_empty());
        for service in provider.forwarding_status()["services"].as_array().unwrap() {
            assert_eq!(service["master_enabled"], false);
        }
        // Deny the final rename, not the edit: the candidate must not leak
        // into the live whitelist or into a later successful commit.
        let config_path = provider
            .runtime()
            .node
            .lock()
            .await
            .directory
            .join(ServeConfig::FILE);
        std::fs::create_dir(&config_path)?;
        let error = provider
            .enable_forwarding(Protocol::Tcp, vec![target_addr])
            .await
            .unwrap_err();
        assert!(error.is::<io::Error>());
        assert!(provider.serve_whitelist().rules().is_empty());
        std::fs::remove_dir(&config_path)?;
        provider
            .enable_forwarding(Protocol::Tcp, vec![unaffected_addr])
            .await?;
        assert_eq!(provider.serve_whitelist().rules().len(), 1);
        for unavailable in [&target, &unaffected] {
            assert_forward_denied(&consumer, &provider, unavailable).await?;
        }

        provider
            .enable_forwarding(Protocol::Tcp, vec![target_addr, unaffected_addr])
            .await?;
        let mut allowed = provider.serve_whitelist();
        let target_id = allowed
            .rules()
            .iter()
            .find(|rule| rule.target == target_addr)
            .unwrap()
            .id
            .clone();
        for rule in provider.serve_whitelist().rules() {
            allowed.allow_peer(&rule.id, peer)?;
        }
        provider.set_serve_whitelist(allowed.clone()).await?;

        let mut listens = Vec::new();
        let mut listener_ids = Vec::new();
        for addr in [target_addr, unaffected_addr] {
            let result = consumer
                .start_forwarding(
                    provider.address(),
                    Protocol::Tcp,
                    addr,
                    (Ipv4Addr::LOCALHOST, 0).into(),
                )
                .await?;
            listens.push(result["listen"].as_str().unwrap().parse::<SocketAddr>()?);
            listener_ids.push(result["id"].as_str().unwrap().to_owned());
        }
        let (mut other_app, mut other_socket) =
            established_forward(listens[1], &unaffected).await?;

        // A failed removal must not retire an authorized, already open stream.
        let backup = config_path.with_extension("bak");
        std::fs::rename(&config_path, &backup)?;
        std::fs::create_dir(&config_path)?;
        let error = provider
            .update_serve_config(ServeEdit::RemoveTarget {
                protocol: Protocol::Tcp,
                target: unaffected_addr,
            })
            .await
            .unwrap_err();
        assert!(error.is::<io::Error>());
        assert_eq!(provider.serve_whitelist(), allowed);
        assert_forward_payload(&mut other_app, &mut other_socket).await?;
        std::fs::remove_dir(&config_path)?;
        std::fs::rename(backup, &config_path)?;

        let mut disabled = allowed.clone();
        disabled.set_enabled(&target_id, false)?;
        let mut peer_revoked = allowed.clone();
        assert!(peer_revoked.revoke_peer(&target_id, peer)?);

        for edit in [
            ServeEdit::Remove(&target_id),
            ServeEdit::SetEnabled {
                id: &target_id,
                enabled: false,
            },
            ServeEdit::Replace(peer_revoked),
        ] {
            provider.set_serve_whitelist(allowed.clone()).await?;
            let (mut app_a, mut socket_a) = established_forward(listens[0], &target).await?;
            let (mut app_b, mut socket_b) = established_forward(listens[0], &target).await?;
            assert_eq!(provider.forwarding_status()["active_flows"], 3);
            provider.update_serve_config(edit).await?;
            assert_eq!(provider.forwarding_status()["active_flows"], 1);
            for stream in [&mut app_a, &mut app_b, &mut socket_a, &mut socket_b] {
                assert_forward_closed(stream).await?;
            }
            assert_forward_denied(&consumer, &provider, &target).await?;
            assert_forward_payload(&mut other_app, &mut other_socket).await?;
        }

        provider.set_serve_whitelist(disabled.clone()).await?;
        provider.disable_forwarding(Protocol::Tcp).await?;
        assert_forward_closed(&mut other_socket).await?;
        assert_forward_closed(&mut other_app).await?;
        assert_eq!(provider.forwarding_status()["active_flows"], 0);
        assert_eq!(provider.serve_whitelist(), disabled);
        provider.set_forwarding_master(Protocol::Tcp, true).await?;
        assert_eq!(provider.serve_whitelist(), disabled);
        assert_forward_denied(&consumer, &provider, &target).await?;
        let (mut other_app, mut other_socket) =
            established_forward(listens[1], &unaffected).await?;

        // Revoke the signed ACL while the surviving target still grants this peer.
        provider
            .set_service_rule(
                provider_id,
                Service::TcpForward,
                Some(revision),
                ServiceRule::default(),
            )
            .await?;
        assert_forward_closed(&mut other_socket).await?;
        assert_forward_closed(&mut other_app).await?;
        provider
            .serve_whitelist()
            .authorize_target(peer, unaffected_addr, Protocol::Tcp.into())?;
        assert_forward_denied(&consumer, &provider, &unaffected).await?;
        assert_udp_removal_interrupts_exchange(&provider, &consumer, provider_id, peer).await?;
        {
            let first = consumer.wait_forwarding_stopped(&listener_ids[0]);
            let second = consumer.wait_forwarding_stopped(&listener_ids[1]);
            tokio::pin!(first, second);
            assert!(futures_util::poll!(&mut first).is_pending());
            assert!(futures_util::poll!(&mut second).is_pending());
            consumer.stop_forwarding(&listener_ids[0]).await?;
            tokio::time::timeout(Duration::from_secs(1), first).await??;
            assert!(futures_util::poll!(&mut second).is_pending());
            consumer.wait_forwarding_stopped(&listener_ids[0]).await?;
        }
        consumer.close().await?;
        provider.close().await?;
        Ok(())
    }

    async fn assert_udp_removal_interrupts_exchange(
        provider: &NativeClient,
        consumer: &NativeClient,
        provider_id: VerifyingKey,
        peer: VerifyingKey,
    ) -> Result<(), ClientError> {
        provider
            .set_service_rule(
                provider_id,
                Service::UdpForward,
                None,
                ServiceRule {
                    allowed: BTreeSet::from([peer]),
                    ..Default::default()
                },
            )
            .await?;
        // WSL2 can drop large IPv4 loopback replies before the bridge sees them.
        let socket = UdpSocket::bind("[::1]:0").await?;
        let target = socket.local_addr()?;
        provider
            .update_serve_config(ServeEdit::Add {
                protocol: Protocol::Udp,
                target,
                label: None,
                allowed_peers: BTreeSet::from([peer]),
            })
            .await?;
        let udp_rule = || {
            provider
                .serve_rule_summaries()
                .into_iter()
                .find(|r| {
                    r.protocol == miocube_types::host_ipc::ServeRuleProtocol::Udp
                        && r.target == target
                })
                .unwrap()
        };
        let mut saved = udp_rule();
        assert!(saved.enabled && !saved.master_enabled);
        provider.set_forwarding_master(Protocol::Udp, true).await?;
        saved.master_enabled = true;
        assert_eq!(udp_rule(), saved);
        let rules = provider.serve_whitelist();
        let exchange =
            consumer.forward_exchange(provider.address(), Exchange::Udp, target, b"live");
        tokio::pin!(exchange);
        let mut bytes = [0; 8];
        let (count, _) = tokio::select! {
            result = &mut exchange => panic!("UDP exchange ended before removal: {result:?}"),
            received = tokio::time::timeout(Duration::from_secs(10), socket.recv_from(&mut bytes)) => received??,
        };
        assert_eq!(&bytes[..count], b"live");
        assert_eq!(provider.forwarding_status()["active_flows"], 1);
        let status = provider
            .update_serve_config(ServeEdit::RemoveTarget {
                protocol: Protocol::Udp,
                target,
            })
            .await?;
        assert_eq!(status["active_flows"], 0);
        assert_eq!(status["provider_workers"], 0);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), exchange)
                .await?
                .is_err()
        );
        // Reinstalling the saved rule restores the same target. Empty UDP
        // replies are real packets; large ones must never be truncated.
        provider.set_serve_whitelist(rules).await?;
        for size in [0, 1, 4097, forwarding::MAX_EXCHANGE + 1] {
            let response = vec![b'x'; size];
            let answer = async {
                let (count, from) = socket.recv_from(&mut bytes).await?;
                assert_eq!(&bytes[..count], b"probe");
                socket.send_to(&response, from).await
            };
            let call =
                consumer.forward_exchange(provider.address(), Exchange::Udp, target, b"probe");
            let (sent, result) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(answer, call)
            })
            .await
            .unwrap_or_else(|_| panic!("UDP exchange after rule restore timed out: {size} bytes"));
            assert_eq!(sent?, size);
            if size > forwarding::MAX_EXCHANGE {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<io::Error>()
                        .unwrap()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            } else {
                assert_eq!(result?, response);
            }
        }
        Ok(())
    }

    async fn assert_forward_denied(
        consumer: &NativeClient,
        provider: &NativeClient,
        target: &TcpListener,
    ) -> Result<(), ClientError> {
        let error = consumer
            .forward_exchange(
                provider.address(),
                Exchange::Tcp { response_bytes: 1 },
                target.local_addr()?,
                b"denied",
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), target.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    async fn established_forward(
        listen: SocketAddr,
        target: &TcpListener,
    ) -> Result<(TcpStream, TcpStream), ClientError> {
        let mut app = TcpStream::connect(listen).await?;
        let (mut socket, _) =
            tokio::time::timeout(Duration::from_secs(10), target.accept()).await??;
        assert_forward_payload(&mut app, &mut socket).await?;
        Ok((app, socket))
    }

    async fn assert_forward_payload(
        app: &mut TcpStream,
        socket: &mut TcpStream,
    ) -> Result<(), ClientError> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut byte = [0];
            app.write_all(b"a").await?;
            socket.read_exact(&mut byte).await?;
            assert_eq!(&byte, b"a");
            socket.write_all(b"b").await?;
            app.read_exact(&mut byte).await?;
            assert_eq!(&byte, b"b");
            Ok::<_, io::Error>(())
        })
        .await??;
        Ok(())
    }

    async fn assert_forward_closed(stream: &mut TcpStream) -> Result<(), ClientError> {
        let mut byte = [0];
        let result = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte)).await?;
        assert!(match result {
            Ok(0) => true,
            Err(error) => matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            ),
            Ok(_) => false,
        });
        Ok(())
    }

    #[tokio::test]
    async fn udp_listener_reuses_scratch_and_queues_only_admitted_bytes() -> Result<(), ClientError>
    {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let target = socket.local_addr()?;
        let mut listener = BoundSocket::Udp {
            socket: Arc::new(socket),
            scratch: vec![0; UDP_RECEIVE_BYTES],
        };
        let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (sender, mut pending) = tokio::sync::mpsc::channel(2);
        let mut allocation = None;
        for (bytes, admitted) in [(b"first".as_slice(), true), (b"", true), (b"full", false)] {
            source.send_to(bytes, target).await?;
            let Accepted::Udp(_, peer, payload) =
                tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??
            else {
                panic!("expected UDP datagram");
            };
            assert_eq!(peer, source.local_addr()?);
            assert_eq!(payload, bytes);
            assert_eq!(
                payload.as_ptr(),
                *allocation.get_or_insert(payload.as_ptr())
            );
            assert_eq!(enqueue_datagram(&sender, payload), admitted);
        }
        let first = pending.try_recv()?;
        assert_eq!(first.as_slice(), b"first");
        assert_eq!(first.capacity(), first.len());
        assert_eq!(pending.try_recv()?.capacity(), 0);
        assert!(pending.try_recv().is_err());
        drop(pending);
        assert!(!enqueue_datagram(&sender, b"closed"));
        Ok(())
    }

    #[test]
    fn udp_idle_deadline_moves_after_activity_in_either_direction() {
        let start = Instant::now();
        let activity = UdpActivity::new(start);
        assert_eq!(activity.deadline(), start + IDLE);
        let upload = start + Duration::from_secs(30);
        activity.record(upload);
        assert_eq!(activity.deadline(), upload + IDLE);
        let download = start + Duration::from_secs(75);
        assert!(download < activity.deadline());
        activity.record(download);
        assert_eq!(activity.deadline(), download + IDLE);
    }

    #[tokio::test]
    async fn listener_outcome_survives_worker_exit_and_multiple_observers() {
        let (finished, outcome) = tokio::sync::watch::channel(None);
        finished.send_replace(Some(Err(io::ErrorKind::ConnectionAborted.into())));
        drop(finished);
        for observer in [outcome.clone(), outcome] {
            assert_eq!(
                Listener::stopped(observer).await.unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
        }
    }

    #[tokio::test]
    async fn listener_activity_excludes_cancelled_and_finished_workers() {
        let mut listener = Listener {
            peer: VerifyingKey::from_bytes(iroh::SecretKey::generate().public().as_bytes())
                .unwrap(),
            protocol: Protocol::Udp,
            target: "127.0.0.1:1234".parse().unwrap(),
            listen: "127.0.0.1:1235".parse().unwrap(),
            cancel: CancellationToken::new(),
            join: tokio::spawn(std::future::pending()),
            outcome: tokio::sync::watch::channel(None).1,
            counters: Arc::new(Mutex::new(ListenerCounters::default())),
        };
        assert!(listener.active());
        listener.cancel.cancel();
        assert!(!listener.active());
        listener.join.abort();
        let _ = (&mut listener.join).await;
        listener.cancel = CancellationToken::new();
        assert!(!listener.active());
    }
}

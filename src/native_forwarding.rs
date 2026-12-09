//! Real native sockets behind the existing identity, admission and service ACL.
use crate::{
    business_channel::{
        BusinessChannel, ChannelClass, ChannelContext, ChannelError, OpenBusy, OpenOutcomeUnknown,
        RecoveryExpired,
    },
    channel_stream::{ChannelStream, MemberPair, unavailable_replacement},
    data_stream::DataStream,
    forwarding::{
        self, ChannelOrigin, ChannelReady, ChannelRequest, MemberTcpOpen, Protocol, TcpMode,
    },
    native_client::{ClientError, NativeClient, allocate_service_handle},
    native_member_services::{MemberService, ServiceTransport},
    service_policy::ServiceAccess,
};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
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
    provider: bool,
    target: SocketAddr,
    cancel: CancellationToken,
    connection: Option<ServiceTransport>,
    dropped_datagrams: u64,
    channel: Option<String>,
}
struct Receiver {
    peer: VerifyingKey,
    protocol: Protocol,
    target: Option<SocketAddr>,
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
    counters: Arc<Mutex<ListenerCounters>>,
}
impl Listener {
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
#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Default)]
struct ReadyHook {
    paused: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

struct ChannelAttachment {
    origin: ChannelOrigin,
    peer: VerifyingKey,
    target: SocketAddr,
    mode: TcpMode,
    incoming: tokio::sync::mpsc::Sender<(ServiceTransport, ChannelStream)>,
    connected: tokio::sync::watch::Receiver<bool>,
    generation: u64,
}
enum ChannelOpen {
    New {
        owner: FlowOwner,
        replacements: tokio::sync::mpsc::Receiver<(ServiceTransport, ChannelStream)>,
        connected: tokio::sync::watch::Sender<bool>,
    },
    Replace(tokio::sync::mpsc::OwnedPermit<(ServiceTransport, ChannelStream)>),
    Duplicate(tokio::sync::watch::Receiver<bool>),
    Decline(ChannelReady),
}

#[derive(Default)]
struct State {
    access: Option<ServiceAccess>,
    scopes: BTreeMap<Protocol, BTreeSet<SocketAddr>>,
    listeners: BTreeMap<u64, Listener>,
    flows: BTreeMap<u64, Flow>,
    receivers: BTreeMap<u64, Receiver>,
    channels: BTreeMap<String, ChannelAttachment>,
    closed: bool,
}

impl State {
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
    ready_hook: ReadyHook,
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
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            self.gate.update_service_policy(
                protocol.alpn(),
                access.guest_pairs_for(protocol.service()),
                Default::default(),
            );
        }
        let mut state = self.state.lock().unwrap();
        for receiver in state.receivers.values() {
            if !Self::provides(&state, access, receiver.peer, receiver.protocol)
                || receiver.target.is_some_and(|target| {
                    !state
                        .scopes
                        .get(&receiver.protocol)
                        .is_some_and(|targets| targets.contains(&target))
                })
            {
                receiver.cancel.cancel();
                receiver
                    .connection
                    .abort(1, b"forward receiver authorization ended");
            }
        }
        for flow in state.flows.values() {
            if !Self::permitted(&state, access, flow) {
                flow.cancel.cancel();
                if let Some(connection) = &flow.connection {
                    connection.abort(1, b"forward authorization ended");
                }
            }
        }
        for listener in state.listeners.values() {
            if !forwarding::peer_permitted(access, listener.peer, listener.protocol) {
                listener.cancel.cancel();
            }
        }
        state.access = Some(access.clone());
    }
    fn permitted(state: &State, access: &ServiceAccess, flow: &Flow) -> bool {
        forwarding::peer_permitted(access, flow.peer, flow.protocol)
            && (!flow.provider
                || Self::provides(state, access, flow.peer, flow.protocol)
                    && state
                        .scopes
                        .get(&flow.protocol)
                        .is_some_and(|targets| targets.contains(&flow.target)))
    }
    fn provides(
        state: &State,
        access: &ServiceAccess,
        peer: VerifyingKey,
        protocol: Protocol,
    ) -> bool {
        !state.closed
            && state.scopes.contains_key(&protocol)
            && access.member(access.local)
            && access.permits_service(protocol.service(), peer)
    }
    /// Transfer a long-lived service flow out of the generic ingress handler.
    /// Full business capacity must leave normal policy/control receipt usable.
    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
        protocol: Protocol,
    ) -> Result<(), ClientError> {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let authorized = {
            let state = self.state.lock().unwrap();
            state
                .access
                .as_ref()
                .is_some_and(|access| Self::provides(&state, access, peer, protocol))
        };
        if !authorized {
            if let Some(stream) = connection.take_channel()? {
                stream.finish_open(ChannelReady::Rejected).await?;
            } else {
                connection.abort(1, b"forward receiver unavailable");
            }
            return Err("forward receiver unavailable".into());
        }
        if let Some(mut stream) = connection.take_channel()? {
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
                            let target_allowed = state.access.as_ref().is_some_and(|access| {
                                Self::provides(&state, access, peer, protocol)
                                    && state
                                        .scopes
                                        .get(&protocol)
                                        .is_some_and(|targets| targets.contains(&open.target))
                            });
                            let existing_channel = state.channels.contains_key(&open.channel.id);
                            if !target_allowed {
                                Err(ChannelReady::Rejected)
                            } else if (!existing_channel
                                && !open.channel.resume
                                && state.flows.len() >= MAX_FLOWS)
                                || state.receivers.len() >= MAX_FLOWS + state.channels.len()
                            {
                                Err(ChannelReady::Busy)
                            } else if let Ok(id) = allocate_service_handle(&runtime.handles) {
                                let cancel = CancellationToken::new();
                                state.receivers.insert(
                                    id,
                                    Receiver {
                                        peer,
                                        protocol,
                                        target: Some(open.target),
                                        cancel: cancel.clone(),
                                        connection: connection.clone(),
                                    },
                                );
                                Ok(ReceiverOwner {
                                    runtime: runtime.clone(),
                                    id,
                                    cancel,
                                })
                            } else {
                                Err(ChannelReady::Busy)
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
            if !state
                .access
                .as_ref()
                .is_some_and(|access| Self::provides(&state, access, peer, protocol))
            {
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
        provider: bool,
        cancel: CancellationToken,
    ) -> Result<FlowOwner, ClientError> {
        let mut state = self.state.lock().unwrap();
        let flow = Flow {
            peer,
            protocol,
            target,
            provider,
            cancel: cancel.clone(),
            connection: None,
            dropped_datagrams: 0,
            channel: None,
        };
        if state.closed
            || cancel.is_cancelled()
            || !state
                .access
                .as_ref()
                .is_some_and(|access| Self::permitted(&state, access, &flow))
        {
            return Err("forward unavailable or denied".into());
        }
        if state.flows.len() >= MAX_FLOWS {
            return Err(if provider {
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
    async fn join_retired(&self, protocol: Protocol) -> Result<(), ClientError> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = self.joined.notified();
                let pending = {
                    let state = self.state.lock().unwrap();
                    state.receivers.values().any(|receiver| {
                        receiver.protocol == protocol && receiver.cancel.is_cancelled()
                    }) || state.flows.values().any(|flow| {
                        flow.provider && flow.protocol == protocol && flow.cancel.is_cancelled()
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
            "active_flows":state.flows.len(),"provider_workers":state.receivers.len(),"max_provider_workers":MAX_FLOWS + state.channels.len(),"services":([Protocol::Tcp,Protocol::Udp].map(|protocol|json!({"protocol":protocol,
                "enabled":state.scopes.contains_key(&protocol),"targets":state.scopes.get(&protocol)}))),
            "flows":state.flows.iter().map(|(id,flow)|json!({"id":id.to_string(),"protocol":flow.protocol,"peer":flow.peer,
                "target":flow.target,"provider":flow.provider,"channel":flow.channel,"dropped_datagrams":flow.dropped_datagrams,"transport":flow.connection.as_ref().map(ServiceTransport::status)})).collect::<Vec<_>>(),
            "listeners":state.listeners.iter().map(|(id,l)|json!({"id":id.to_string(),"protocol":l.protocol,"peer":l.peer,
                "target":l.target,"listen":l.listen,"running":l.active(),
                "counters":*l.counters.lock().unwrap()})).collect::<Vec<_>>()})
    }
    pub(crate) fn provider_enabled(&self, protocol: Protocol) -> bool {
        self.state.lock().unwrap().scopes.contains_key(&protocol)
    }
    async fn serve(
        self: &Arc<Self>,
        connection: ServiceTransport,
        protocol: Protocol,
        receiver: &ReceiverOwner,
    ) -> Result<(), ClientError> {
        // The guard closes rejected transports as well as accepted flows.
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let result = async {
            if let Some(mut stream) = connection.take_channel()? {
                let open: MemberTcpOpen = tokio::time::timeout(Duration::from_secs(10), stream.control.read_control()).await??;
                stream.attempt.matches(&open.channel)?;
                if let Some(current) = self.state.lock().unwrap().receivers.get_mut(&receiver.id) {
                    current.target = Some(open.target);
                }
                return self.serve_channel(stream, connection.clone(), receiver, peer, open).await;
            }
            if protocol == Protocol::Tcp && connection.is_member() {
                return Err("member TCP requires a paired carrier".into());
            }
            let mut stream = tokio::time::timeout(Duration::from_secs(10), connection.stream(false)).await??;
            let open: forwarding::Open = tokio::time::timeout(Duration::from_secs(10), stream.read_control()).await??;
            if open.channel.is_some() {
                return Err("business channel requires a paired carrier".into());
            }
            if let Some(current) = self.state.lock().unwrap().receivers.get_mut(&receiver.id) { current.target = Some(open.target); }
            let owner = self.claim(peer, protocol, open.target, true, receiver.cancel.child_token())?;
            self.attach(&owner, connection.clone())?;
            tokio::select! {
                biased;
                _ = owner.cancel.cancelled() => Err("forward stopped".into()),
                result = async {
                    match protocol {
                        Protocol::Tcp => {
                            let socket = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(open.target)).await??;
                            stream.write_control(&forwarding::Ready { connected: true }).await?;
                            tcp_bridge(socket, stream).await?;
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
        transport: &ServiceTransport,
    ) -> Result<ChannelOpen, ClientError> {
        let target = open.target;
        let request = &open.channel;
        // Serialize only the reservation. The target connect happens after it,
        // so concurrent copies of one Open can never create another socket.
        let _setup = self.setup.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if !state.access.as_ref().is_some_and(|access| {
                Self::provides(&state, access, peer, Protocol::Tcp)
                    && state
                        .scopes
                        .get(&Protocol::Tcp)
                        .is_some_and(|targets| targets.contains(&target))
            }) {
                return Ok(ChannelOpen::Decline(ChannelReady::Rejected));
            }
            if let Some(retained) = state.channels.get_mut(&request.id) {
                if retained.peer != peer
                    || retained.target != target
                    || retained.mode != open.mode
                    || retained.origin != request.origin
                {
                    return Err("business channel identity mismatch".into());
                }
                if request.generation <= retained.generation {
                    return Ok(ChannelOpen::Duplicate(retained.connected.clone()));
                }
                return Ok(match retained.incoming.clone().try_reserve_owned() {
                    Ok(slot) => {
                        retained.generation = request.generation;
                        ChannelOpen::Replace(slot)
                    }
                    Err(error) => ChannelOpen::Decline(unavailable_replacement(error)),
                });
            }
        }
        let member = transport
            .member_connection()
            .ok_or("member channel required")?;
        let data_stream = transport.flow_id().1.ok_or("member stream required")?;
        if request.resume
            || request.origin
                != MemberPair::origin(&member, MemberService::TcpChannel, data_stream)?
        {
            return Ok(ChannelOpen::Decline(ChannelReady::OpenOutcomeUnknown));
        }
        let owner = self.claim(
            peer,
            Protocol::Tcp,
            target,
            true,
            receiver.cancel.child_token(),
        )?;
        let (incoming, replacements) = tokio::sync::mpsc::channel(1);
        let (connected, outcome) = tokio::sync::watch::channel(false);
        let mut state = self.state.lock().unwrap();
        state.flows.get_mut(&owner.id).unwrap().channel = Some(request.id.clone());
        state.channels.insert(
            request.id.clone(),
            ChannelAttachment {
                origin: request.origin.clone(),
                peer,
                target,
                mode: open.mode,
                incoming,
                connected: outcome,
                generation: request.generation,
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
        mut stream: ChannelStream,
        mut transport: ServiceTransport,
        receiver: &ReceiverOwner,
        peer: VerifyingKey,
        open: MemberTcpOpen,
    ) -> Result<(), ClientError> {
        let reservation = self
            .reserve_channel(receiver, peer, &open, &transport)
            .await;
        let target = open.target;
        let (owner, mut replacements, connected) = match reservation {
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
                let mut channel = BusinessChannel::tcp_responder(self.channel_budget.clone(), open.mode);
                #[cfg(feature = "nat-lab-test-hooks")]
                channel.set_test_hooks(self.channel_hooks.clone());
                let network = async {
                loop {
                    let result = channel.accept_carrier(stream, &transport, async {
                        #[cfg(feature = "nat-lab-test-hooks")]
                        while self.ready_hook.paused.load(std::sync::atomic::Ordering::SeqCst) {
                            tokio::select! {
                                _ = self.ready_hook.changed.notified() => {},
                                error = transport.carrier_ended() => return Err(error),
                            }
                        }
                        Ok(())
                    }).await;
                    match result {
                        Ok(()) => {
                            tokio::time::timeout(IDLE, transport.wait_for_drain()).await?;
                            return Ok(());
                        }
                        Err(ChannelError::Business(error)) => {
                            transport.abort(1, b"original business ended");
                            return Err(error.into());
                        }
                        Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                        Err(ChannelError::NetworkInterrupted) => {}
                    }
                    let at = channel.begin_recovery();
                    let (next, next_stream) = tokio::time::timeout_at(at, replacements.recv()).await.map_err(|_| RecoveryExpired)?.ok_or("business channel ended")?;
                    self.attach(&owner, next.clone())?;
                    transport = next;
                    stream = next_stream;
                }
                };
                channel.run(read, write, network).await
            } => result,
        }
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
        let mut channel =
            BusinessChannel::new(self.channel_budget.clone(), ChannelClass::Forwarding);
        #[cfg(feature = "nat-lab-test-hooks")]
        channel.set_test_hooks(self.channel_hooks.clone());
        Ok(channel)
    }

    async fn carry_outgoing(
        &self,
        channel: &BusinessChannel,
        resources: &crate::resources::ResourceEndpoint,
        address: EndpointAddr,
        target: SocketAddr,
        (transport, stream, request): (ServiceTransport, ChannelStream, ChannelRequest),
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
        let client_runtime = self.runtime();
        client_runtime
            .forwarding
            .ready_hook
            .paused
            .store(paused, std::sync::atomic::Ordering::SeqCst);
        client_runtime
            .forwarding
            .ready_hook
            .changed
            .notify_waiters();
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

    /// One bounded request/response, using the same provider and wire as the
    /// browser operation. A local application listener is optional for SDK use.
    pub async fn forward_exchange(
        &self,
        address: EndpointAddr,
        protocol: Protocol,
        target: SocketAddr,
        payload: &[u8],
        response_bytes: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        if payload.len() > forwarding::MAX_EXCHANGE || response_bytes > forwarding::MAX_EXCHANGE {
            return Err("forward exchange too large".into());
        }
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let owner = client_runtime.forwarding.claim(
            peer,
            protocol,
            target,
            false,
            CancellationToken::new(),
        )?;
        tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => Err("forward stopped".into()),
            result = async {
                let resources = &client_runtime.resources;
                let forwarding = &client_runtime.forwarding;
                let contact = resources.dial_service(address.clone(), protocol.into()).await?;
                if protocol == Protocol::Tcp && matches!(contact, crate::native_member_services::ServiceContact::Member(_)) {
                    let carrier = contact.channel(MemberService::TcpChannel, None).await?;
                    forwarding.attach(&owner, carrier.0.clone())?;
                    let channel = forwarding.outgoing_channel(&owner, &carrier.2)?;
                    let network = forwarding.carry_outgoing(&channel, resources, address, target, carrier, TcpMode::Exchange, &owner);
                    return channel.exchange_tcp(payload, response_bytes, network).await;
                }
                let connection = contact.open(protocol.into()).await?;
                client_runtime.forwarding.attach(&owner, connection.clone())?;
                let stream = forwarding::open_on_stream(connection.stream(true).await?, target).await?;
                Ok(forwarding::exchange(stream, protocol, payload, response_bytes).await?)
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
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        if targets.is_empty()
            || targets.len() > 32
            || targets
                .iter()
                .any(|a| a.port() == 0 || a.ip().is_unspecified() || a.ip().is_multicast())
        {
            return Err("invalid forwarding targets".into());
        }
        let _setup = client_runtime.forwarding.setup.lock().await;
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access(&node).await?;
        if !access.member(access.local) {
            return Err("forward provider requires membership".into());
        }
        if let Some(change) = access.declaration_change(protocol.service(), true, true) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        client_runtime
            .forwarding
            .state
            .lock()
            .unwrap()
            .scopes
            .insert(protocol, targets.into_iter().collect());
        client_runtime
            .forwarding
            .enforce_access(&services.access(&node).await?);
        client_runtime.forwarding.join_retired(protocol).await?;
        Ok(client_runtime.forwarding.status())
    }
    pub async fn disable_forwarding(&self, protocol: Protocol) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let _setup = client_runtime.forwarding.setup.lock().await;
        client_runtime
            .forwarding
            .state
            .lock()
            .unwrap()
            .scopes
            .remove(&protocol);
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access(&node).await?;
        client_runtime.forwarding.enforce_access(&access);
        if let Some(change) = access.declaration_change(protocol.service(), true, false) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        client_runtime.forwarding.join_retired(protocol).await?;
        Ok(client_runtime.forwarding.status())
    }
    pub fn forwarding_status(&self) -> Value {
        let client_runtime = self.runtime();
        client_runtime.forwarding.status()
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
        let socket = match protocol {
            Protocol::Tcp => BoundSocket::Tcp(TcpListener::bind(bind).await?),
            Protocol::Udp => BoundSocket::Udp(Arc::new(UdpSocket::bind(bind).await?)),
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
        let join = tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            let mut udp_peers = BTreeMap::<SocketAddr, tokio::sync::mpsc::Sender<Vec<u8>>>::new();
            loop {
                tokio::select! {
                    biased;
                    _ = child_cancel.cancelled() => break,
                    result = tasks.join_next(), if !tasks.is_empty() => { if let Some(Ok(Some(peer))) = result { udp_peers.remove(&peer); } },
                    result = socket.accept() => {
                        let Ok(input) = result else { break };
                        let mut pending = None;
                        let input = match input {
                            Input::DroppedDatagram => {
                                worker_counters.lock().unwrap().dropped_datagrams += 1;
                                continue;
                            },
                            Input::Udp(socket, source, payload) => {
                                if let Some(sender) = udp_peers.get(&source) {
                                    if sender.try_send(payload).is_err() { worker_counters.lock().unwrap().dropped_datagrams += 1; }
                                    continue;
                                }
                                if tasks.len() >= MAX_FLOWS { worker_counters.lock().unwrap().dropped_datagrams += 1; continue; }
                                let (sender, receiver) = tokio::sync::mpsc::channel(16);
                                udp_peers.insert(source, sender);
                                pending = Some(receiver);
                                Input::Udp(socket, source, payload)
                            },
                            Input::Tcp(socket) => {
                                if tasks.len() >= MAX_FLOWS { worker_counters.lock().unwrap().failed += 1; continue; }
                                Input::Tcp(socket)
                            },
                        };
                        worker_counters.lock().unwrap().accepted += 1;
                        let runtime = runtime.clone(); let resources = resources.clone(); let address = address.clone(); let cancel = child_cancel.child_token();
                        let counters = worker_counters.clone();
                        tasks.spawn(async move {
                            let source = match &input { Input::Udp(_, source, _) => Some(*source), _ => None };
                            let mut original = None;
                            let result = async {
                                let owner = runtime.claim(peer, protocol, target, false, cancel.clone())?;
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err("forward stopped".into()),
                                    result = async {
                                        let contact = resources.dial_service(address.clone(), protocol.into()).await?;
                                        if protocol == Protocol::Tcp && matches!(contact, crate::native_member_services::ServiceContact::Member(_)) {
                                            let Input::Tcp(socket) = input else { unreachable!("TCP listener input") };
                                            let carrier = contact.channel(MemberService::TcpChannel, None).await?;
                                            original = carrier.0.member_connection();
                                            runtime.attach(&owner, carrier.0.clone())?;
                                            let channel = runtime.outgoing_channel(&owner, &carrier.2)?;
                                            let network = runtime.carry_outgoing(&channel, &resources, address, target, carrier, TcpMode::Stream, &owner);
                                            let (read, write) = socket.into_split();
                                            return channel.run(read, write, network).await;
                                        }
                                        let connection = contact.open(protocol.into()).await?;
                                        original = connection.member_connection();
                                        runtime.attach(&owner, connection.clone())?;
                                        match input {
                                            Input::Tcp(socket) => {
                                                let stream = forwarding::open_on_stream(connection.stream(true).await?, target).await?;
                                                tcp_bridge(socket, stream).await
                                            }
                                            Input::DroppedDatagram => Err("oversized datagram reached a flow".into()),
                                            Input::Udp(socket, source, payload) => {
                                                let stream = forwarding::open_on_stream(connection.stream(true).await?, target).await?;
                                                udp_consumer(socket, source, payload, pending.ok_or("missing datagram queue")?, stream).await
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
                                    } else if original.is_some_and(|connection| connection.close_reason().is_some()) {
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
            }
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
                counters,
            },
        );
        Ok(json!({"id":id.to_string(),"listen":listen,"protocol":protocol,"target":target}))
    }
}
enum BoundSocket {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>),
}
enum Input {
    Tcp(TcpStream),
    Udp(Arc<UdpSocket>, SocketAddr, Vec<u8>),
    DroppedDatagram,
}
impl BoundSocket {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::Tcp(s) => s.local_addr(),
            Self::Udp(s) => s.local_addr(),
        }
    }
    async fn accept(&self) -> std::io::Result<Input> {
        match self {
            Self::Tcp(s) => Ok(Input::Tcp(s.accept().await?.0)),
            Self::Udp(s) => {
                let mut payload = vec![0u8; UDP_RECEIVE_BYTES];
                let Some((count, peer)) = receive_udp_datagram(s, &mut payload).await? else {
                    return Ok(Input::DroppedDatagram);
                };
                payload.truncate(count);
                Ok(Input::Udp(s.clone(), peer, payload))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn listener_activity_excludes_cancelled_and_finished_workers() {
        let mut listener = Listener {
            peer: VerifyingKey::from_bytes(iroh::SecretKey::generate().public().as_bytes())
                .unwrap(),
            protocol: Protocol::Udp,
            target: "127.0.0.1:1234".parse().unwrap(),
            listen: "127.0.0.1:1235".parse().unwrap(),
            cancel: CancellationToken::new(),
            join: tokio::spawn(std::future::pending()),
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

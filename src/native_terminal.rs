//! Terminal service ownership, using the existing admitted connection and ACL.
use crate::{
    business_channel::{BusinessChannel, ChannelClass, ChannelContext, OpenBusy},
    channel_stream::{BoundChannel, ReplacementSlot, accept_scoped_terminal},
    data_stream::DataStream,
    forwarding::{ChannelReady, ChannelRequest},
    native_client::{ClientError, NativeClient, NativeClientRuntime, allocate_service_handle},
    native_member_services::{MemberService, ServiceTransport},
    service_policy::{Service, ServiceAccess},
    terminal::{self, TerminalInput, TerminalOutput, TerminalProvider, TerminalRequest},
    terminal_tmux::{self, ControlClient, Tmux},
};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const MAX_OPERATIONS: usize = 16;
struct Flow {
    peer: VerifyingKey,
    provider: bool,
    cancel: CancellationToken,
    connection: Option<ServiceTransport>,
    channel: Option<String>,
    header: bool,
}
impl Flow {
    fn stop(&self, reason: &[u8]) {
        self.cancel.cancel();
        if let Some(connection) = &self.connection {
            connection.abort(1, reason);
        }
    }
}
struct Attachment {
    peer: VerifyingKey,
    outgoing: mpsc::Sender<TerminalInput>,
    incoming: AsyncMutex<mpsc::Receiver<TerminalOutput>>,
    cancel: CancellationToken,
    input_closed: CancellationToken,
    outcome: Arc<Mutex<Option<bool>>>,
}

pub(crate) enum TerminalRead {
    Pending,
    Message(TerminalOutput),
    Ended { failed: bool },
}

impl TerminalRead {
    fn into_json(self) -> Value {
        match self {
            Self::Pending => json!({"pending":true,"attached":true}),
            Self::Message(message) => {
                json!({"pending":false,"attached":!message.detached(),"message":message})
            }
            Self::Ended { failed } => json!({"pending":false,"attached":false,"failed":failed}),
        }
    }
}

impl Attachment {
    async fn send(
        &self,
        message: TerminalInput,
        stop: &CancellationToken,
    ) -> Result<(), ClientError> {
        tokio::select! { biased;
            _ = stop.cancelled() => Err("terminal attachment ended".into()),
            result = self.outgoing.send(message) => result.map_err(|_| "terminal attachment ended".into()),
        }
    }

    async fn detach(&self, joined: impl Future<Output = ()>) -> Result<(), &'static str> {
        // Interrupt queued writers without cancelling the protocol receipt.
        self.input_closed.cancel();
        terminal::detach_attachment(
            &self.cancel,
            &self.incoming,
            self.send(TerminalInput::Detach, &self.cancel),
            joined,
        )
        .await
    }

    async fn read(&self, timeout: Duration) -> TerminalRead {
        let waiting = async { self.incoming.lock().await.recv().await };
        match tokio::time::timeout(timeout, waiting).await {
            Err(_) => TerminalRead::Pending,
            Ok(Some(message)) => TerminalRead::Message(message),
            Ok(None) => TerminalRead::Ended {
                failed: *self.outcome.lock().unwrap() != Some(true),
            },
        }
    }
}

struct RetainedTerminal {
    peer: VerifyingKey,
    workspace: String,
    member: bool,
    slot: ReplacementSlot<(ServiceTransport, BoundChannel)>,
}
#[derive(Default)]
struct State {
    access: Option<Arc<ServiceAccess>>,
    backend: Option<Arc<Tmux>>,
    enabled: bool,
    closed: bool,
    active: BTreeMap<u64, Flow>,
    // Keep dedicated-ALPN setup serialized for one peer. Outgoing operations
    // own the entry's lifetime; member connections still merge in their owner.
    contacts: BTreeMap<VerifyingKey, Arc<AsyncMutex<()>>>,
    attachments: BTreeMap<u64, Arc<Attachment>>,
    channels: BTreeMap<String, RetainedTerminal>,
    completed: u64,
    failed: u64,
}
/// Both failures are post-retirement: neither reopens terminal admission.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TerminalCleanupError {
    #[error("terminal owners did not settle")]
    OwnersPending,
    #[error("terminal attachment process settlement unproven")]
    ProcessUnconfirmed,
}

pub(crate) struct NativeTerminal {
    handles: Arc<std::sync::atomic::AtomicU64>,
    state: Mutex<State>,
    gate: crate::admission_gate::AdmissionGate,
    tasks: AsyncMutex<JoinSet<()>>,
    configuring: AsyncMutex<()>,
    joined: Notify,
    budget: Arc<ChannelContext>,
    #[cfg(feature = "nat-lab-test-hooks")]
    pub(crate) pairing_fault: crate::channel_stream::PairingFault,
    #[cfg(feature = "nat-lab-test-hooks")]
    ready_hook: Arc<crate::native_member_services::ReadyHook>,
    #[cfg(feature = "nat-lab-test-hooks")]
    input_changed: Notify,
    #[cfg(feature = "nat-lab-test-hooks")]
    input_paused: std::sync::atomic::AtomicBool,
    #[cfg(feature = "nat-lab-test-hooks")]
    input_waiting: std::sync::atomic::AtomicBool,
    #[cfg(feature = "nat-lab-test-hooks")]
    lose_create_reply: std::sync::atomic::AtomicBool,
    #[cfg(feature = "nat-lab-test-hooks")]
    hold_create_ack: Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
}
pub(crate) struct TerminalOwner(pub Arc<NativeTerminal>);
impl Drop for TerminalOwner {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}
struct Operation {
    runtime: Arc<NativeTerminal>,
    id: u64,
    cancel: CancellationToken,
    contact: Option<Arc<AsyncMutex<()>>>,
    completed: bool,
}
impl Drop for Operation {
    fn drop(&mut self) {
        let mut state = self.runtime.state.lock().unwrap();
        if let Some(flow) = state.active.remove(&self.id) {
            if !flow.provider
                && !state
                    .active
                    .values()
                    .any(|other| !other.provider && other.peer == flow.peer)
            {
                state.contacts.remove(&flow.peer);
            }
            if let Some(id) = &flow.channel {
                state.channels.remove(id);
            }
            flow.cancel.cancel();
            if self.completed {
                state.completed = state.completed.saturating_add(1);
            } else {
                state.failed = state.failed.saturating_add(1);
            }
            if let Some(connection) = flow.connection {
                if self.completed {
                    connection.end(b"Terminal operation completed");
                } else {
                    connection.abort(1, b"Terminal operation failed");
                }
            }
        }
        self.runtime.joined.notify_waiters();
    }
}

impl NativeTerminal {
    pub fn new(
        gate: crate::admission_gate::AdmissionGate,
        budget: Arc<ChannelContext>,
        handles: Arc<std::sync::atomic::AtomicU64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            handles,
            state: Default::default(),
            budget,
            #[cfg(feature = "nat-lab-test-hooks")]
            pairing_fault: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            ready_hook: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            input_changed: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            input_paused: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            input_waiting: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            lose_create_reply: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            hold_create_ack: Default::default(),
            gate,
            tasks: Default::default(),
            configuring: Default::default(),
            joined: Default::default(),
        })
    }
    fn permitted(state: &State, access: &ServiceAccess, flow: &Flow) -> bool {
        terminal::peer_permitted(access, flow.peer)
            && (!flow
                .connection
                .as_ref()
                .is_some_and(ServiceTransport::is_member)
                || access.member(access.local) && access.member(flow.peer))
            && (!flow.provider
                || state.enabled
                    && state.backend.is_some()
                    && access.member(access.local)
                    && access.permits_service(Service::Terminal, flow.peer))
    }
    pub fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }
    pub(crate) fn enforce_shared_access(&self, access: Arc<ServiceAccess>) {
        self.gate.update_service_policy(
            terminal::TERMINAL_ALPN,
            access.guest_pairs_for(Service::Terminal),
            Default::default(),
        );
        let mut state = self.state.lock().unwrap();
        for flow in state.active.values() {
            if !Self::permitted(&state, &access, flow) {
                flow.stop(b"Terminal authorization ended");
            }
        }
        state.access = Some(access);
    }
    fn disable_provider(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.enabled = false;
        for flow in state.active.values().filter(|flow| flow.provider) {
            flow.stop(b"Terminal authorization ended");
        }
        state.backend.is_some()
    }
    fn claim(
        self: &Arc<Self>,
        peer: VerifyingKey,
        provider: bool,
    ) -> Result<Operation, ClientError> {
        let mut state = self.state.lock().unwrap();
        let flow = Flow {
            peer,
            provider,
            cancel: CancellationToken::new(),
            connection: None,
            channel: None,
            header: provider,
        };
        if state.closed
            || !state
                .access
                .as_ref()
                .is_some_and(|access| Self::permitted(&state, access, &flow))
        {
            return Err("terminal unavailable or unauthorized".into());
        }
        if state.active.len() >= MAX_OPERATIONS + if provider { state.channels.len() } else { 0 } {
            return Err(if provider {
                OpenBusy.into()
            } else {
                "local terminal capacity reached".into()
            });
        }
        let id = allocate_service_handle(&self.handles)?;
        let cancel = flow.cancel.clone();
        let contact = (!provider).then(|| state.contacts.entry(peer).or_default().clone());
        state.active.insert(id, flow);
        Ok(Operation {
            runtime: self.clone(),
            id,
            cancel,
            contact,
            completed: false,
        })
    }
    fn activate(&self, owner: &Operation) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.active.values().filter(|f| !f.header).count() >= MAX_OPERATIONS {
            return Err("terminal capacity reached".into());
        }
        state
            .active
            .get_mut(&owner.id)
            .ok_or("terminal ended")?
            .header = false;
        Ok(())
    }
    fn authorize(&self, owner: &Operation) -> Result<Arc<Tmux>, ClientError> {
        let state = self.state.lock().unwrap();
        let flow = state
            .active
            .get(&owner.id)
            .ok_or("terminal operation ended")?;
        if owner.cancel.is_cancelled()
            || !state
                .access
                .as_ref()
                .is_some_and(|access| Self::permitted(&state, access, flow))
        {
            return Err("terminal authorization ended".into());
        }
        state
            .backend
            .clone()
            .ok_or_else(|| "terminal provider not configured".into())
    }
    fn attach_connection(
        &self,
        owner: &Operation,
        connection: ServiceTransport,
    ) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        if owner.cancel.is_cancelled() {
            connection.abort(1, b"Terminal cancelled");
            return Err("terminal operation cancelled".into());
        }
        state
            .active
            .get_mut(&owner.id)
            .ok_or("terminal operation ended")?
            .connection = Some(connection);
        Ok(())
    }
    pub(crate) fn provider_capability(&self) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        (state.backend.is_some(), state.enabled)
    }

    pub fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        let processes = state
            .backend
            .as_ref()
            .map_or(0, |backend| backend.live_clients.load(Ordering::Acquire));
        let cleanup_unknown = state
            .backend
            .as_ref()
            .is_some_and(|backend| backend.cleanup_unknown.load(Ordering::Acquire));
        json!({"provider_platform":cfg!(any(target_os="linux", windows)),"configured":state.backend.is_some(),
            "capable":state.backend.is_some(),"enabled":state.enabled,"closed":state.closed,"client_available":!state.closed,
            "queued_output_records":state.attachments.values().filter_map(|a|a.incoming.try_lock().ok().map(|q|q.len())).sum::<usize>(),
            "channel_buffers":self.budget.status(),
            "operations":state.active.iter().map(|(id,f)| json!({"id":id.to_string(),"channel":f.channel,"transport":f.connection.as_ref().map(|c|c.status())})).collect::<Vec<_>>(),
            "active_operations":state.active.len(),"attachment_handles":state.attachments.len(),
            "attachment_process_owners":processes,"process_cleanup_unknown":cleanup_unknown,
            "max_operations":MAX_OPERATIONS,"max_workspaces":terminal::MAX_WORKSPACES,
            "queue_capacity":terminal::QUEUE_CAPACITY,"max_chunk_bytes":terminal::MAX_BYTES,
            "completed_operations":state.completed,"failed_operations":state.failed,
            "workspace_lifetime":"tmux","detach_ends_workspace":false})
    }
    fn cancel_all(&self) {
        let state = self.state.lock().unwrap();
        for flow in state.active.values() {
            flow.stop(b"Terminal attachments stopped");
        }
    }
    async fn joined(&self, id: Option<u64>) {
        loop {
            let joined = self.joined.notified();
            let finished = {
                let state = self.state.lock().unwrap();
                id.map_or(state.active.is_empty(), |id| {
                    !state.active.contains_key(&id)
                })
            };
            if finished {
                return;
            }
            joined.await;
        }
    }
    pub async fn close(&self) -> Result<(), ClientError> {
        {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.enabled = false;
        }
        self.cancel_all();
        self.state.lock().unwrap().attachments.clear();
        tokio::time::timeout(Duration::from_secs(7), self.joined(None))
            .await
            .map_err(|_| TerminalCleanupError::OwnersPending)?;
        let mut tasks = self.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
        let state = self.state.lock().unwrap();
        if state.backend.as_ref().is_some_and(|backend| {
            backend.live_clients.load(Ordering::Acquire) != 0
                || backend.cleanup_unknown.load(Ordering::Acquire)
        }) {
            return Err(TerminalCleanupError::ProcessUnconfirmed.into());
        }
        Ok(())
    }
    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
    ) -> Result<(), ClientError> {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        let owner = match self.claim(peer, true) {
            Ok(owner) => owner,
            Err(error) => {
                drop(tasks);
                if let Some(channel) = connection.take_channel()? {
                    let ready = if error.is::<OpenBusy>() {
                        ChannelReady::Busy
                    } else {
                        ChannelReady::Rejected
                    };
                    channel.finish_open(ready).await?;
                } else {
                    connection.abort(1, b"Terminal unavailable");
                }
                return Err(error);
            }
        };
        self.attach_connection(&owner, connection.clone())?;
        let runtime = self.clone();
        tasks.spawn(async move {
            runtime.serve(owner, connection).await;
        });
        Ok(())
    }
    async fn serve(self: Arc<Self>, mut owner: Operation, connection: ServiceTransport) {
        let mut provisional = None;
        let result = async {
            if let Some(mut channel) = connection.take_channel()? {
                let request = tokio::select! { biased;
                    _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
                    _ = connection.closed() => return Err("terminal peer closed".into()),
                    result = channel.control.read_control::<TerminalRequest>() => result?,
                };
                request.validate()?;
                let TerminalRequest::AttachChannel { workspace, columns, rows, channel: request } = request else {
                    channel.finish_open(ChannelReady::Rejected).await?;
                    return Err("invalid terminal channel request".into());
                };
                return self.serve_retained(&owner, connection, channel, workspace, columns, rows, request).await;
            }
            let (mut stream, request) = tokio::select! { biased;
                _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
                _ = connection.closed() => return Err("terminal peer closed".into()),
                result = async {
                    let mut stream = connection.stream(false).await?;
                    let request:TerminalRequest = stream.read_control().await?;
                    request.validate()?;
                    Ok::<_, ClientError>((stream,request))
                } => result?,
            };
            if !matches!(request, TerminalRequest::AttachChannel {..}) { self.activate(&owner)?; }
            let backend = self.authorize(&owner)?;
            let reply = match request {
                TerminalRequest::Create { workspace } => {
                    let created = backend.create(workspace, &owner.cancel).await?;
                    let reply = json!({"ok":true,"workspace":created.name(),"retained":true});
                    provisional = Some(created);
                    #[cfg(feature = "nat-lab-test-hooks")]
                    if self.lose_create_reply.swap(false, Ordering::SeqCst) {
                        return Err("interrupted terminal creation reply".into());
                    }
                    reply
                }
                TerminalRequest::List => json!({"ok":true,"workspaces":backend.list(&owner.cancel).await?}),
                TerminalRequest::End { workspace } => {
                    backend.end(&workspace, &owner.cancel).await?;
                    json!({"ok":true,"workspace":workspace,"ended":true})
                }
                TerminalRequest::AttachChannel { workspace, columns, rows, channel } => {
                    let ServiceTransport::Legacy(legacy) = &connection else {
                        return Err("terminal attachment requires a paired member stream".into());
                    };
                    let stream = tokio::select! { biased;
                        _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
                        result = accept_scoped_terminal(legacy, stream, &channel) => result?,
                    };
                    return self.serve_retained(&owner, connection.clone(), stream, workspace, columns, rows, channel).await;
                }
                TerminalRequest::Attach { workspace, columns, rows } => {
                    if connection.is_member() {
                        return Err("member terminal attachment requires a paired carrier".into());
                    }
                    let (client, handoff) = backend.attach(&workspace, columns, rows, &owner.cancel).await?;
                    let response = json!({"ok":true,"workspace":workspace,"attached":true,
                        "max_chunk_bytes":terminal::MAX_BYTES,"queue_capacity":terminal::QUEUE_CAPACITY});
                    let ready = tokio::select! { biased;
                        _ = owner.cancel.cancelled() => Err("terminal attachment cancelled".into()),
                        result = async {
                            #[cfg(feature = "nat-lab-test-hooks")]
                            self.ready_hook.clone().wait(connection.clone()).await?;
                            stream.write_control(&response).await?;
                            Ok::<_, ClientError>(())
                        } => result,
                    };
                    if let Err(error) = ready {
                        let _ = client.close(&owner.cancel).await;
                        return Err(error);
                    }
                    if let Some(handoff) = handoff {
                        handoff.ready();
                    }
                    return self.serve_attachment(&owner, Some(&connection), stream, client).await;
                }
            };
            tokio::select! { biased;
                _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
                result = async { stream.write_control(&reply).await?; stream.finish() } => result?,
            }
            tokio::select! {
                biased;
                received = tokio::time::timeout(Duration::from_secs(5),
                    connection.received(b"Terminal operation completed", stream.read_chunk())) => {
                    if !received? {
                        return Err("terminal consumer did not acknowledge operation".into());
                    }
                }
                _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
            }
            Ok(())
        }.await;
        if let Some(created) = provisional
            && let Err(error) = created.settle(result.is_ok()).await
        {
            eprintln!("TERMINAL_CREATE_CLEANUP {error}");
            return;
        }
        if let Err(error) = &result {
            eprintln!("TERMINAL_PROVIDER_ENDED {error}");
        }
        owner.completed = result.is_ok();
    }
    async fn serve_attachment(
        &self,
        owner: &Operation,
        connection: Option<&ServiceTransport>,
        stream: DataStream,
        mut client: ControlClient,
    ) -> Result<(), ClientError> {
        let (mut writer, mut reader) = stream.split();
        let workspace = client.workspace().to_owned();
        let (events, mut incoming) = mpsc::channel(terminal::QUEUE_CAPACITY);
        let result = {
            let input = client.input.as_mut().ok_or("terminal input unavailable")?;
            let output = client
                .output
                .as_mut()
                .ok_or("terminal output unavailable")?;
            let finish_sending = CancellationToken::new();
            let receiving = async {
                loop {
                    let message = terminal::read_input(&mut reader).await?;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    while self.input_paused.load(Ordering::SeqCst) {
                        self.input_waiting.store(true, Ordering::SeqCst);
                        self.input_changed.notified().await;
                    }
                    #[cfg(feature = "nat-lab-test-hooks")]
                    self.input_waiting.store(false, Ordering::SeqCst);
                    self.authorize(owner)?;
                    ControlClient::write_input(input, &workspace, &message).await?;
                    if matches!(message, TerminalInput::Detach) {
                        return Ok::<_, ClientError>(());
                    }
                }
            };
            let reading = async {
                while let Some(bytes) = terminal_tmux::read_output(output).await? {
                    self.authorize(owner)?;
                    queue_output(&events, bytes).await?;
                }
                drop(events);
                Ok::<_, ClientError>(())
            };
            let sending = send_output_records(&mut writer, &mut incoming, &finish_sending, || {
                self.authorize(owner).map(|_| ())
            });
            tokio::pin!(receiving, reading, sending);
            tokio::select! { biased;
                _ = owner.cancel.cancelled() => Err("terminal authorization or attachment ended".into()),
                _ = async { match connection { Some(c) => c.closed().await, None => std::future::pending().await } } => Err("terminal peer disconnected".into()),
                result = &mut receiving => {
                    match result {
                        Err(error) => Err(error),
                        Ok(()) => {
                            finish_sending.cancel();
                            tokio::select! { biased;
                                _ = owner.cancel.cancelled() => Err("terminal attachment ended".into()),
                                _ = async { match connection { Some(c) => c.closed().await, None => std::future::pending().await } } => Err("terminal peer disconnected".into()),
                                result = tokio::time::timeout(Duration::from_secs(5), &mut sending) => result.map_err(|_| "terminal output drain timed out".into()).and_then(|result| result),
                            }
                        }
                    }
                },
                result = &mut reading => {
                    if let Err(failure) = result { Err(failure) }
                    else {
                        tokio::select! { biased;
                            _ = owner.cancel.cancelled() => Err("terminal attachment ended".into()),
                            _ = async { match connection { Some(c) => c.closed().await, None => std::future::pending().await } } => Err("terminal peer disconnected".into()),
                            result = tokio::time::timeout(Duration::from_secs(5), &mut sending) => result.map_err(|_| "terminal output drain timed out".into()).and_then(|result| result),
                        }
                    }
                },
                result = &mut sending => result,
            }
        };
        // Close/join the exact tmux attachment before publishing Detached.
        // The retained workspace is independent of this process.
        let cleanup = client.close(&owner.cancel).await;
        result?;
        cleanup?;
        tokio::select! { biased;
            _ = owner.cancel.cancelled() => return Err("terminal attachment cancelled".into()),
            result = tokio::time::timeout(Duration::from_secs(5), async {
                terminal::write_output(&mut writer, &TerminalOutput::Detached).await?;
                writer.finish()?;
                if !match connection { Some(c) => c.received(b"Terminal operation completed", receive_detach_receipt(&mut reader)).await, None => receive_detach_receipt(&mut reader).await.is_ok() } {
                    return Err("terminal consumer did not acknowledge detach".into());
                }
                Ok::<_, ClientError>(())
            }) => result??,
        }
        Ok(())
    }
    async fn serve_retained(
        &self,
        owner: &Operation,
        transport: ServiceTransport,
        stream: BoundChannel,
        workspace: String,
        columns: u16,
        rows: u16,
        request: ChannelRequest,
    ) -> Result<(), ClientError> {
        stream.attempt.matches(&request)?;
        let backend = match self.authorize(owner) {
            Ok(backend) => backend,
            Err(error) => {
                stream.finish_open(ChannelReady::Rejected).await?;
                return Err(error);
            }
        };
        let reservation = {
            let mut state = self.state.lock().unwrap();
            let peer = state.active.get(&owner.id).ok_or("terminal ended")?.peer;
            if let Some(retained) = state.channels.get_mut(&request.id) {
                if retained.peer != peer
                    || retained.workspace != workspace
                    || retained.member != transport.is_member()
                {
                    Err(ChannelReady::Rejected)
                } else {
                    match retained.slot.reserve(&request, None) {
                        Ok(slot) => {
                            state.active.get_mut(&owner.id).unwrap().connection = None;
                            slot.send((transport, stream));
                            return Ok(());
                        }
                        Err(denial) => Err(denial.into_ready()),
                    }
                }
            } else {
                stream.open_slot(&request).and_then(|(slot, incoming)| {
                    if state.active.values().filter(|f| !f.header).count() >= MAX_OPERATIONS {
                        return Err(ChannelReady::Busy);
                    }
                    let flow = state.active.get_mut(&owner.id).unwrap();
                    flow.header = false;
                    flow.channel = Some(request.id.clone());
                    state.channels.insert(
                        request.id.clone(),
                        RetainedTerminal {
                            peer,
                            workspace: workspace.clone(),
                            member: transport.is_member(),
                            slot,
                        },
                    );
                    Ok(incoming)
                })
            }
        };
        let replacements = match reservation {
            Ok(incoming) => incoming,
            Err(ready) => {
                stream.finish_open(ready).await?;
                return Ok(());
            }
        };
        let (client, mut handoff) = match backend
            .attach(&workspace, columns, rows, &owner.cancel)
            .await
        {
            Ok(client) => client,
            Err(error) => {
                stream.finish_open(ChannelReady::Rejected).await?;
                return Err(error.into());
            }
        };
        let (logical, read, write) = DataStream::local(terminal::MAX_BYTES);
        let channel = BusinessChannel::new(self.budget.clone(), ChannelClass::Terminal);
        let network = async {
            #[cfg(feature = "nat-lab-test-hooks")]
            let ready_hook = self.ready_hook.clone();
            channel
                .serve_provider_with_ready(
                    (transport, stream),
                    replacements,
                    "terminal channel ended",
                    |next| {
                        self.authorize(owner)?;
                        self.attach_connection(owner, next.clone())?;
                        Ok(next)
                    },
                    #[cfg(feature = "nat-lab-test-hooks")]
                    move |transport: &ServiceTransport| ready_hook.clone().wait(transport.clone()),
                    #[cfg(not(feature = "nat-lab-test-hooks"))]
                    async |_| Ok(()),
                    || {
                        if let Some(handoff) = handoff.take() {
                            handoff.ready();
                        }
                    },
                )
                .await?;
            Ok(())
        };
        let app = self.serve_attachment(owner, None, logical, client);
        // Cancel the carrier independently. The application must keep being
        // polled until it has detached and reaped its tmux control client.
        let carried = async {
            tokio::select! { biased;
                _ = owner.cancel.cancelled() => Err("terminal authorization or attachment ended".into()),
                result = channel.run(read, write, network) => result,
            }
        };
        tokio::pin!(app, carried);
        tokio::select! {
            result = &mut app => {
                result?;
                carried.await
            }
            result = &mut carried => {
                // Only a fatal carrier result interrupts the detach receipt.
                if result.is_err() {
                    owner.cancel.cancel();
                }
                let application = app.await;
                result?;
                application
            }
        }
    }

    async fn reconnect(
        &self,
        owner: &Operation,
        resources: &crate::resources::ResourceEndpoint,
        address: &EndpointAddr,
        at: tokio::time::Instant,
        previous: ChannelRequest,
    ) -> Result<terminal::AttachmentCarrier<ServiceTransport>, ClientError> {
        let carrier = resources
            .reconnect_channel(
                address.clone(),
                MemberService::TerminalChannel,
                at,
                &previous,
            )
            .await?;
        self.attach_connection(owner, carrier.0.clone())?;
        Ok(carrier)
    }

    fn attachment(&self, id: &str) -> Result<Arc<Attachment>, ClientError> {
        self.state
            .lock()
            .unwrap()
            .attachments
            .get(&id.parse::<u64>()?)
            .cloned()
            .ok_or_else(|| "unknown terminal attachment".into())
    }
}

impl NativeClient {
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_interrupt_terminal_control(&self, id: &str) -> bool {
        let Ok(id) = id.parse() else { return false };
        let runtime = self.runtime();
        let state = runtime.terminal.state.lock().unwrap();
        state
            .active
            .get(&id)
            .and_then(|flow| flow.connection.as_ref())
            .is_some_and(ServiceTransport::test_interrupt_channel_control)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_delay_terminal_resume_data(&self, channel: &str) -> bool {
        self.runtime().terminal.pairing_fault.arm(channel)
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_terminal_resume_halves(&self, generation: usize) -> Option<(bool, bool, bool)> {
        self.runtime().terminal.pairing_fault.seen(generation)
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_interrupt_first_terminal_resume_control(&self) -> bool {
        self.runtime()
            .terminal
            .pairing_fault
            .interrupt_first_control()
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_release_terminal_resume_data(&self, generation: usize) -> bool {
        self.runtime()
            .terminal
            .pairing_fault
            .release_data(generation)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_lose_terminal_create_reply(&self) {
        self.runtime()
            .terminal
            .lose_create_reply
            .store(true, Ordering::SeqCst);
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_hold_terminal_create_ack(&self) -> tokio::sync::oneshot::Receiver<String> {
        let (send, receive) = tokio::sync::oneshot::channel();
        *self.runtime().terminal.hold_create_ack.lock().unwrap() = Some(send);
        receive
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_terminal_ready(&self, paused: bool) {
        self.runtime().terminal.ready_hook.set_paused(paused);
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_terminal_input(&self, paused: bool) {
        let client_runtime = self.runtime();
        client_runtime
            .terminal
            .input_paused
            .store(paused, Ordering::SeqCst);
        client_runtime.terminal.input_changed.notify_waiters();
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_terminal_input_waiting(&self) -> bool {
        let client_runtime = self.runtime();
        client_runtime.terminal.input_waiting.load(Ordering::SeqCst)
    }
    pub async fn terminal_environments(&self) -> Result<Value, ClientError> {
        Tmux::environments().await
    }
    pub fn terminal_provider_config(&self) -> miocube_types::host_ipc::TerminalProviderConfigDto {
        let client_runtime = self.runtime();
        let state = client_runtime.terminal.state.lock().unwrap();
        let (directory, distribution) = state
            .backend
            .as_ref()
            .map(|backend| {
                (
                    backend.configuration.directory.clone(),
                    backend.configuration.distribution.clone(),
                )
            })
            .unwrap_or_default();
        miocube_types::host_ipc::TerminalProviderConfigDto {
            directory,
            distribution,
            enabled: state.enabled,
        }
    }
    pub async fn terminal_environments_dto(
        &self,
    ) -> Result<miocube_types::host_ipc::TerminalEnvironmentsDto, ClientError> {
        let preferred = self
            .runtime()
            .terminal
            .state
            .lock()
            .unwrap()
            .backend
            .as_ref()
            .and_then(|backend| backend.configuration.distribution.clone());
        Tmux::environments_dto(preferred.as_deref()).await
    }
    pub async fn configure_terminal_provider(
        &self,
        directory: String,
        distribution: Option<String>,
        enabled: bool,
    ) -> Result<miocube_types::host_ipc::TerminalProviderConfigDto, ClientError> {
        if enabled {
            self.enable_terminal(TerminalProvider {
                directory,
                distribution,
            })
            .await?;
        } else {
            self.disable_terminal().await?;
        }
        Ok(self.terminal_provider_config())
    }
    pub async fn create_terminal_workspace(
        &self,
        address: iroh::EndpointAddr,
        workspace: Option<String>,
    ) -> Result<String, ClientError> {
        let reply = self
            .request_terminal(address, TerminalRequest::Create { workspace })
            .await?;
        reply["workspace"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "remote terminal did not return a workspace".into())
    }
    pub async fn enable_terminal(
        &self,
        configuration: TerminalProvider,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let _configuring = client_runtime.terminal.configuring.lock().await;
        let owner = {
            let node = client_runtime.node.lock().await;
            let access = client_runtime.services.lock().await.access_shared(&node)?;
            if !access.member(access.local) {
                return Err("only members provide terminals".into());
            }
            format!("{}:{}", node.anchor.genesis, access.local)
        };
        let (existing, active_provider) = {
            let state = client_runtime.terminal.state.lock().unwrap();
            let active = state.active.values().any(|flow| flow.provider)
                || state
                    .backend
                    .as_ref()
                    .is_some_and(|backend| backend.live_clients.load(Ordering::Acquire) > 0);
            (state.backend.clone(), active)
        };
        let reconfiguring = existing
            .as_ref()
            .is_some_and(|backend| backend.configuration != configuration);
        let backend = if let Some(backend) = existing
            && !reconfiguring
        {
            backend
        } else {
            if reconfiguring && active_provider {
                return Err(
                    "cannot reconfigure terminal provider while attachments are active".into(),
                );
            }
            Tmux::configure(configuration, owner).await?
        };
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        if !access.member(access.local) {
            return Err("terminal provider membership ended".into());
        }
        {
            let mut state = client_runtime.terminal.state.lock().unwrap();
            if state.closed {
                return Err("terminal host closed".into());
            }
            if reconfiguring
                && (state.active.values().any(|flow| flow.provider)
                    || state
                        .backend
                        .as_ref()
                        .is_some_and(|b| b.live_clients.load(Ordering::Acquire) > 0))
            {
                return Err(
                    "cannot reconfigure terminal provider while attachments are active".into(),
                );
            }
            state.backend = Some(backend);
            state.enabled = true;
        }
        if let Some(change) = access.declaration_change(Service::Terminal, true, true) {
            if let Err(failure) = services.apply(&node, &client_runtime.files, change).await {
                client_runtime.terminal.state.lock().unwrap().enabled = false;
                return Err(failure);
            }
        }
        client_runtime
            .terminal
            .enforce_shared_access(services.access_shared(&node)?);
        Ok(client_runtime.terminal.status())
    }
    pub async fn disable_terminal(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let _configuring = client_runtime.terminal.configuring.lock().await;
        let capable = client_runtime.terminal.disable_provider();
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        client_runtime
            .terminal
            .enforce_shared_access(access.clone());
        if let Some(change) = access.declaration_change(Service::Terminal, capable, false) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        Ok(client_runtime.terminal.status())
    }
    pub fn terminal_status(&self) -> Value {
        let client_runtime = self.runtime();
        client_runtime.terminal.status()
    }

    async fn terminal_operation(
        client_runtime: &NativeClientRuntime,
        address: EndpointAddr,
    ) -> Result<Operation, ClientError> {
        client_runtime.require_ready()?;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let node = client_runtime.node.lock().await;
        let access = client_runtime.services.lock().await.access_shared(&node)?;
        client_runtime.terminal.enforce_shared_access(access);
        client_runtime.terminal.claim(peer, false)
    }
    pub async fn request_terminal(
        &self,
        address: EndpointAddr,
        request: TerminalRequest,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        if matches!(
            request,
            TerminalRequest::Attach { .. } | TerminalRequest::AttachChannel { .. }
        ) {
            return Err("use attach_terminal for attachment ownership".into());
        }
        request.validate()?;
        let mut owner = Self::terminal_operation(&client_runtime, address.clone()).await?;
        let result = tokio::select! { biased;
            _ = owner.cancel.cancelled() => Err("terminal request cancelled".into()),
            result = async {
                let connection = { let _contact = owner.contact.as_ref().expect("terminal contact owner").lock().await; client_runtime.resources.connect_service(address, MemberService::Terminal).await? };
                client_runtime.terminal.attach_connection(&owner, connection.clone())?;
                let (mut stream, response) = terminal::open_on_stream(connection.stream(true).await?, &request).await?;
                #[cfg(feature = "nat-lab-test-hooks")]
                if matches!(request, TerminalRequest::Create { .. }) {
                    let hold = client_runtime.terminal.hold_create_ack.lock().unwrap().take();
                    if let Some(hold) = hold {
                        let _ = hold.send(response["workspace"].as_str().unwrap().to_owned());
                        std::future::pending::<()>().await;
                    }
                }
                if connection.is_member() {
                    stream.write_chunk(&[]).await?;
                    stream.finish()?;
                }
                Ok::<_, ClientError>(response)
            } => result,
        };
        owner.completed = result.is_ok();
        result
    }
    /// The returned workspace belongs to this confirmed attachment. Pass this
    /// receipt to terminal::retained_workspace before publishing a LocalAPI handle.
    pub async fn attach_terminal(
        &self,
        address: EndpointAddr,
        workspace: String,
        columns: u16,
        rows: u16,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let target = terminal::AttachmentTarget::new(workspace.clone(), columns, rows)?;
        if client_runtime
            .terminal
            .state
            .lock()
            .unwrap()
            .attachments
            .len()
            >= MAX_OPERATIONS
        {
            return Err("terminal attachment limit reached".into());
        }
        let owner = Self::terminal_operation(&client_runtime, address.clone()).await?;
        let business = BusinessChannel::new(
            client_runtime.terminal.budget.clone(),
            ChannelClass::Terminal,
        );
        let carrier = tokio::select! { biased;
            _ = owner.cancel.cancelled() => return Err("terminal attach cancelled".into()),
            result = async {
                let carrier = {
                    let _contact = owner.contact.as_ref().expect("terminal contact owner").lock().await;
                    let contact = client_runtime.resources.dial_service(address.clone(), MemberService::TerminalChannel).await?;
                    contact.channel(MemberService::TerminalChannel, None).await?
                };
                client_runtime.terminal.attach_connection(&owner, carrier.0.clone())?;
                target.open(&business, carrier, |at, previous| {
                    client_runtime.terminal.reconnect(&owner, &client_runtime.resources, &address, at, previous)
                }).await
            } => result?,
        };
        client_runtime
            .terminal
            .state
            .lock()
            .unwrap()
            .active
            .get_mut(&owner.id)
            .unwrap()
            .channel = Some(carrier.2.id.clone());
        let id = owner.id;
        let (sender, outgoing) = mpsc::channel(terminal::QUEUE_CAPACITY);
        let (incoming, receiver) = terminal::output_queue();
        let outcome = Arc::new(Mutex::new(None));
        let slot = Arc::new(Attachment {
            peer: VerifyingKey::from_bytes(address.id.as_bytes())?,
            outgoing: sender,
            incoming: AsyncMutex::new(receiver),
            cancel: owner.cancel.clone(),
            input_closed: owner.cancel.child_token(),
            outcome: outcome.clone(),
        });
        let mut tasks = client_runtime.terminal.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        {
            let mut state = client_runtime.terminal.state.lock().unwrap();
            if state.closed
                || owner.cancel.is_cancelled()
                || state.attachments.len() >= MAX_OPERATIONS
            {
                return Err("terminal attach cancelled or handle limit reached".into());
            }
            state.attachments.insert(id, slot);
        }
        let runtime = client_runtime.terminal.clone();
        let resources = client_runtime.resources.clone();
        tasks.spawn(async move {
            let (logical, read, write) = DataStream::local(terminal::MAX_BYTES);
            let channel = business;
            let mut owner = owner;
            let work = async {
                let network = target.carry(&channel, carrier, |at, previous| {
                    runtime.reconnect(&owner, &resources, &address, at, previous)
                });
                let io = terminal::consume_on_stream(logical, std::future::pending(), &owner.cancel, outgoing, incoming, true);
                let carried = async {
                    let result = channel.run(read, write, network).await;
                    if let Err(error) = &result {
                        eprintln!("TERMINAL_CHANNEL_ENDED {error}");
                    }
                    result
                };
                terminal::finish_attachment(io, carried).await
            };
            let completed = tokio::select! { biased; _ = owner.cancel.cancelled() => false, result = work => result };
            *outcome.lock().unwrap() = Some(completed);
            owner.completed = completed;
        });
        Ok(
            json!({"id":id.to_string(),"workspace":workspace,"attached":true,"max_chunk_bytes":terminal::MAX_BYTES}),
        )
    }
    pub async fn send_terminal(&self, id: &str, message: TerminalInput) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        message.validate()?;
        let slot = client_runtime.terminal.attachment(id)?;
        slot.send(message, &slot.input_closed).await
    }

    pub(crate) async fn read_terminal_output(
        &self,
        id: &str,
        timeout: Duration,
    ) -> Result<TerminalRead, ClientError> {
        let client_runtime = self.runtime();
        if timeout > Duration::from_secs(5) {
            return Err("terminal read wait too long".into());
        }
        let slot = client_runtime.terminal.attachment(id)?;
        let permitted = || {
            let state = client_runtime.terminal.state.lock().unwrap();
            !state.closed
                && state
                    .access
                    .as_ref()
                    .is_some_and(|access| terminal::peer_permitted(access, slot.peer))
        };
        if !permitted() {
            return Ok(TerminalRead::Ended { failed: true });
        }
        let output = slot.read(timeout).await;
        // A grant can expire or be revoked while the read waits for data.
        if !permitted() {
            return Ok(TerminalRead::Ended { failed: true });
        }
        Ok(output)
    }

    pub async fn read_terminal(&self, id: &str, timeout: Duration) -> Result<Value, ClientError> {
        Ok(self.read_terminal_output(id, timeout).await?.into_json())
    }
    pub async fn detach_terminal(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let slot = client_runtime.terminal.attachment(id)?;
        let identifier = id.parse::<u64>()?;
        let detached = slot
            .detach(client_runtime.terminal.joined(Some(identifier)))
            .await;
        client_runtime
            .terminal
            .state
            .lock()
            .unwrap()
            .attachments
            .remove(&identifier);
        detached?;
        Ok(
            json!({"attached":false,"workspace_ended":false,"failed":*slot.outcome.lock().unwrap() != Some(true)}),
        )
    }
    pub async fn cancel_terminal(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let slot = client_runtime.terminal.attachment(id)?;
        let identifier = id.parse::<u64>()?;
        slot.cancel.cancel();
        tokio::time::timeout(
            Duration::from_secs(1),
            client_runtime.terminal.joined(Some(identifier)),
        )
        .await
        .map_err(|_| "terminal cancelled owner did not settle")?;
        client_runtime
            .terminal
            .state
            .lock()
            .unwrap()
            .attachments
            .remove(&identifier);
        Ok(json!({"attached":false,"workspace_ended":false,"cancelled":true}))
    }
}

/// Encode a validated terminal byte record. The control client supplies its
/// parser's per-command argument limit and owns the timed write to the pipe.
pub(crate) fn encode_tmux_bytes(
    workspace: &str,
    data: &[u8],
    command_bytes: usize,
) -> Result<Vec<u8>, ClientError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    const PREFIX: &[u8] = b"send-keys -t =";
    const TARGET: &[u8] = b": -H";
    terminal::validate_workspace(workspace)?;
    if data.len() > terminal::MAX_BYTES || command_bytes == 0 {
        return Err("invalid terminal input size".into());
    }
    let overhead = PREFIX.len() + workspace.len() + TARGET.len() + 1;
    let mut encoded =
        Vec::with_capacity(data.len() * 3 + overhead * data.len().div_ceil(command_bytes));
    for chunk in data.chunks(command_bytes) {
        encoded.extend_from_slice(PREFIX);
        encoded.extend_from_slice(workspace.as_bytes());
        encoded.extend_from_slice(TARGET);
        for &byte in chunk {
            encoded.extend_from_slice(&[
                b' ',
                HEX[(byte >> 4) as usize],
                HEX[(byte & 15) as usize],
            ]);
        }
        encoded.push(b'\n');
    }
    Ok(encoded)
}

async fn queue_output(
    events: &mpsc::Sender<TerminalOutput>,
    bytes: Vec<u8>,
) -> Result<(), ClientError> {
    if bytes.is_empty() {
        return Ok(());
    }
    // tmux reserves the escaped line length, which can exceed the decoded
    // record bound. Only retain that allocation when it fits one queue slot.
    if bytes.capacity() <= terminal::MAX_BYTES {
        events
            .send(TerminalOutput::Bytes { data: bytes })
            .await
            .map_err(|_| "terminal output consumer ended")?;
    } else {
        for chunk in bytes.chunks(terminal::MAX_BYTES) {
            events
                .send(TerminalOutput::Bytes {
                    data: chunk.to_vec(),
                })
                .await
                .map_err(|_| "terminal output consumer ended")?;
        }
    }
    Ok(())
}

async fn send_output_records(
    writer: &mut crate::data_stream::DataWriter,
    incoming: &mut mpsc::Receiver<TerminalOutput>,
    finish: &CancellationToken,
    mut authorize: impl FnMut() -> Result<(), ClientError>,
) -> Result<(), ClientError> {
    let mut pending = None;
    loop {
        let next = async {
            match pending.take() {
                Some(message) => Some(message),
                None => incoming.recv().await,
            }
        };
        let mut message = tokio::select! { biased;
            _ = finish.cancelled() => return Ok(()),
            message = next => match message { Some(message) => message, None => return Ok(()) },
        };
        authorize()?;
        if let TerminalOutput::Bytes { data } = &mut message {
            // PTY records can be tiny. Combine only already available output,
            // keeping interactive bytes immediate and the public record bound.
            while data.len() < terminal::MAX_BYTES {
                match incoming.try_recv() {
                    Ok(TerminalOutput::Bytes { data: mut tail })
                        if data.len() + tail.len() <= terminal::MAX_BYTES =>
                    {
                        data.append(&mut tail)
                    }
                    Ok(next) => {
                        pending = Some(next);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        // A normal detach may discard queued output, but must finish the record
        // already being written before appending the Detached record.
        terminal::write_output(writer, &message).await?;
    }
}

async fn receive_detach_receipt(
    reader: &mut crate::data_stream::DataReader,
) -> std::io::Result<Vec<u8>> {
    loop {
        let bytes = reader.read_chunk().await?;
        if bytes.is_empty() {
            return Ok(bytes);
        }
        // Input already in flight when the workspace ended precedes the
        // receipt. Its framing stays intact; no input is executed after close.
        terminal::input_record(&bytes)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn tmux_hex_preserves_binary_and_command_boundaries() {
        let workspace = "mio-0123456789abcdef0123456789abcdef";
        assert!(encode_tmux_bytes(workspace, &[], 1024).unwrap().is_empty());
        let mut data: Vec<_> = (0..=255u8).cycle().take(terminal::MAX_BYTES).collect();
        data[1024] = 0xfe;
        let encoded = encode_tmux_bytes(workspace, &data, 1024).unwrap();
        assert_eq!(encoded.len(), encoded.capacity());
        let text = std::str::from_utf8(&encoded).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(text.lines().count(), 16);
        let prefix = format!("send-keys -t ={workspace}: -H ");
        for (line, chunk) in text.lines().zip(data.chunks(1024)) {
            let hex = line.strip_prefix(prefix.as_str()).unwrap();
            assert_eq!(hex.len(), 3 * 1024 - 1);
            assert_eq!(hex::decode(hex.replace(' ', "")).unwrap(), chunk);
        }
    }

    #[tokio::test]
    async fn provider_moves_small_output_and_bounds_large_lines() {
        let (events, mut incoming) = mpsc::channel(2);
        let bytes = vec![0, 0xff, b'\n'];
        let allocation = bytes.as_ptr();
        queue_output(&events, bytes).await.unwrap();
        let TerminalOutput::Bytes { data } = incoming.try_recv().unwrap() else {
            panic!("expected output bytes");
        };
        assert_eq!(data.as_ptr(), allocation);
        assert_eq!(data, [0, 0xff, b'\n']);

        queue_output(&events, Vec::new()).await.unwrap();
        assert!(incoming.try_recv().is_err());
        let mut line = vec![1; terminal::MAX_BYTES];
        line.push(2);
        queue_output(&events, line).await.unwrap();
        for expected in [vec![1; terminal::MAX_BYTES], vec![2]] {
            let TerminalOutput::Bytes { data } = incoming.try_recv().unwrap() else {
                panic!("expected split output bytes");
            };
            assert_eq!(data, expected);
            assert!(data.capacity() <= terminal::MAX_BYTES);
        }
    }

    #[tokio::test]
    async fn pending_resize_does_not_block_output_or_take_detach_credit() {
        let (outgoing, mut input) = mpsc::channel(1);
        let (output, incoming) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let slot = Attachment {
            peer: VerifyingKey::from_bytes(iroh::SecretKey::generate().public().as_bytes())
                .unwrap(),
            outgoing,
            incoming: AsyncMutex::new(incoming),
            input_closed: cancel.child_token(),
            cancel,
            outcome: Default::default(),
        };
        slot.outgoing
            .try_send(TerminalInput::Bytes { data: vec![1] })
            .unwrap();
        let resize = slot.send(
            TerminalInput::Resize {
                columns: 80,
                rows: 24,
            },
            &slot.input_closed,
        );
        tokio::pin!(resize);
        assert!(futures_util::poll!(&mut resize).is_pending());
        output
            .try_send(TerminalOutput::Bytes { data: vec![0xff] })
            .unwrap();
        let read = slot.read(Duration::from_secs(1)).await;
        assert!(
            matches!(read, TerminalRead::Message(TerminalOutput::Bytes { data }) if data == [0xff])
        );

        let detach = slot.detach(std::future::ready(()));
        tokio::pin!(detach);
        assert!(futures_util::poll!(&mut detach).is_pending());
        assert!(matches!(
            futures_util::poll!(&mut resize),
            std::task::Poll::Ready(Err(_))
        ));
        assert!(!slot.cancel.is_cancelled());
        assert!(matches!(input.try_recv(), Ok(TerminalInput::Bytes { .. })));
        detach.await.unwrap();
        assert!(matches!(input.try_recv(), Ok(TerminalInput::Detach)));
    }

    #[test]
    fn terminal_json_preserves_pending_message_and_end_states() {
        assert_eq!(
            TerminalRead::Pending.into_json(),
            json!({"pending":true,"attached":true})
        );
        assert_eq!(
            TerminalRead::Message(TerminalOutput::Detached).into_json(),
            json!({"pending":false,"attached":false,"message":{"type":"detached"}})
        );
        assert_eq!(
            TerminalRead::Ended { failed: true }.into_json(),
            json!({"pending":false,"attached":false,"failed":true})
        );
    }

    #[tokio::test]
    async fn normal_detach_finishes_partial_output_before_detached() {
        let (stream, mut outbound, _inbound) = DataStream::local(8);
        let (mut writer, _) = stream.split();
        let (events, mut incoming) = mpsc::channel(2);
        let payload = vec![b'P'; terminal::MAX_BYTES];
        events
            .try_send(TerminalOutput::Bytes {
                data: payload.clone(),
            })
            .unwrap();
        events
            .try_send(TerminalOutput::Bytes {
                data: b"queued".to_vec(),
            })
            .unwrap();
        let finish = CancellationToken::new();
        let sending = async {
            send_output_records(&mut writer, &mut incoming, &finish, || Ok(()))
                .await
                .unwrap();
            terminal::write_output(&mut writer, &TerminalOutput::Detached)
                .await
                .unwrap();
            writer.finish().unwrap();
        };
        let peer = async {
            assert_eq!(
                outbound.read_u32().await.unwrap() as usize,
                terminal::MAX_BYTES + 1
            );
            assert_eq!(outbound.read_u8().await.unwrap(), 1);
            let mut observed = vec![0; terminal::MAX_BYTES];
            outbound.read_exact(&mut observed[..16]).await.unwrap();
            finish.cancel();
            outbound.read_exact(&mut observed[16..]).await.unwrap();
            assert_eq!(observed, payload);
            assert_eq!(outbound.read_u32().await.unwrap(), 1);
            assert_eq!(outbound.read_u8().await.unwrap(), 3);
            assert_eq!(outbound.read(&mut [0]).await.unwrap(), 0);
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(sending, peer)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn detach_receipt_drains_in_flight_input_without_executing_it() {
        let (stream, _outbound, mut inbound) = DataStream::local(64);
        let (_, mut reader) = stream.split();
        // This prefix and input byte have already been consumed by the normal
        // input loop when the provider decides to end the attachment.
        inbound.write_u32(4).await.unwrap();
        inbound.write_all(&[1, b'a']).await.unwrap();
        {
            let reading = terminal::read_input(&mut reader);
            tokio::pin!(reading);
            assert!(futures_util::poll!(&mut reading).is_pending());
        }
        inbound.write_all(b"bc").await.unwrap();
        inbound.write_u32(0).await.unwrap();
        assert!(
            receive_detach_receipt(&mut reader)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

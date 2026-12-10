//! Terminal service ownership, using the existing admitted connection and ACL.
use crate::{
    business_channel::{BusinessChannel, ChannelContext, ChannelClass, ChannelError, OpenBusy, OpenReceiptLost, RecoveryExpired},
    channel_stream::{ChannelStream, accept_scoped_terminal, unavailable_replacement},
    data_stream::DataStream,
    forwarding::{ChannelOrigin, ChannelReady, ChannelRequest},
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
    outcome: Arc<Mutex<Option<bool>>>,
}
struct RetainedTerminal {
    peer: VerifyingKey,
    workspace: String,
    origin: ChannelOrigin,
    member: bool,
    generation: u64,
    incoming: mpsc::Sender<(ServiceTransport, ChannelStream)>,
}
#[derive(Default)]
struct State {
    access: Option<ServiceAccess>,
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
    ready_paused: std::sync::atomic::AtomicBool,
    #[cfg(feature = "nat-lab-test-hooks")]
    ready_changed: Notify,
    #[cfg(feature = "nat-lab-test-hooks")]
    input_paused: std::sync::atomic::AtomicBool,
    #[cfg(feature = "nat-lab-test-hooks")]
    input_waiting: std::sync::atomic::AtomicBool,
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
                && !state.active.values().any(|other| !other.provider && other.peer == flow.peer)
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
            ready_paused: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            ready_changed: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            input_paused: Default::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            input_waiting: Default::default(),
            gate,
            tasks: Default::default(),
            configuring: Default::default(),
            joined: Default::default(),
        })
    }
    fn permitted(state: &State, access: &ServiceAccess, flow: &Flow) -> bool {
        terminal::peer_permitted(access, flow.peer)
            && (!flow.connection.as_ref().is_some_and(ServiceTransport::is_member)
                || access.member(access.local) && access.member(flow.peer))
            && (!flow.provider
                || state.enabled
                    && state.backend.is_some()
                    && access.member(access.local)
                    && access.permits_service(Service::Terminal, flow.peer))
    }
    pub fn enforce_access(&self, access: &ServiceAccess) {
        self.gate.update_service_policy(
            terminal::TERMINAL_ALPN,
            access.guest_pairs_for(Service::Terminal),
            Default::default(),
        );
        let mut state = self.state.lock().unwrap();
        for flow in state.active.values() {
            if !Self::permitted(&state, access, flow) {
                flow.stop(b"Terminal authorization ended");
            }
        }
        state.access = Some(access.clone());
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
            return Err(if provider { OpenBusy.into() } else { "local terminal capacity reached".into() });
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
        self.state.lock().unwrap().closed = true;
        self.cancel_all();
        self.state.lock().unwrap().attachments.clear();
        tokio::time::timeout(Duration::from_secs(7), self.joined(None))
            .await
            .map_err(|_| "terminal owners did not settle")?;
        let mut tasks = self.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
        let state = self.state.lock().unwrap();
        if state.backend.as_ref().is_some_and(|backend| {
            backend.live_clients.load(Ordering::Acquire) != 0
                || backend.cleanup_unknown.load(Ordering::Acquire)
        }) {
            return Err("terminal attachment process settlement unproven".into());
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
                    let ready = if error.is::<OpenBusy>() { ChannelReady::Busy } else { ChannelReady::Rejected };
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
                TerminalRequest::Create => json!({"ok":true,"workspace":backend.create(&owner.cancel).await?,"retained":true}),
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
                    let client = backend.attach(&workspace, columns, rows, &owner.cancel).await?;
                    let response = json!({"ok":true,"workspace":workspace,"attached":true,
                        "max_chunk_bytes":terminal::MAX_BYTES,"queue_capacity":terminal::QUEUE_CAPACITY});
                    let ready = tokio::select! { biased;
                        _ = owner.cancel.cancelled() => Err("terminal attachment cancelled".into()),
                        result = stream.write_control(&response) => result.map_err(Into::into),
                    };
                    if let Err(error) = ready {
                        let _ = client.close(&owner.cancel).await;
                        return Err(error);
                    }
                    return self.serve_attachment(&owner, Some(&connection), stream, client).await;
                }
            };
            tokio::select! { biased;
                _ = owner.cancel.cancelled() => return Err("terminal operation cancelled".into()),
                result = async { stream.write_control(&reply).await?; stream.finish() } => result?,
            }
            if !tokio::time::timeout(Duration::from_secs(5),
                connection.received(b"Terminal operation completed", stream.read_chunk())).await? {
                return Err("terminal consumer did not acknowledge operation".into());
            }
            Ok(())
        }.await;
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
            let output = client.output.as_mut().ok_or("terminal output unavailable")?;
            let finish_sending = CancellationToken::new();
            let receiving = async {
                loop {
                    let message = terminal::read_input(&mut reader).await?;
                    #[cfg(feature = "nat-lab-test-hooks")]
                    while self.input_paused.load(Ordering::SeqCst) {
                        self.input_waiting.store(true, Ordering::SeqCst);
                        self.ready_changed.notified().await;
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
                    for chunk in bytes.chunks(terminal::MAX_BYTES) {
                        events
                            .send(TerminalOutput::Bytes {
                                data: chunk.to_vec(),
                            })
                            .await
                            .map_err(|_| "terminal output consumer ended")?;
                    }
                }
                drop(events);
                Ok::<_, ClientError>(())
            };
            let sending = send_output_records(
                &mut writer, &mut incoming, &finish_sending,
                || self.authorize(owner).map(|_| ()),
            );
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
        mut transport: ServiceTransport,
        mut stream: ChannelStream,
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
        let (sender, mut replacements) = mpsc::channel(1);
        let reservation = {
            let mut state = self.state.lock().unwrap();
            let peer = state.active.get(&owner.id).ok_or("terminal ended")?.peer;
            if let Some(retained) = state.channels.get_mut(&request.id) {
                if retained.peer != peer
                    || retained.workspace != workspace
                    || retained.origin != request.origin
                    || retained.member != transport.is_member()
                {
                    Err(ChannelReady::Rejected)
                } else if request.generation <= retained.generation {
                    Err(ChannelReady::Connected { attached: false })
                } else {
                    match retained.incoming.clone().try_reserve_owned() {
                        Ok(slot) => {
                            retained.generation = request.generation;
                            state.active.get_mut(&owner.id).unwrap().connection = None;
                            Ok(Some(slot))
                        }
                        Err(error) => Err(unavailable_replacement(error)),
                    }
                }
            } else if request.resume
                || request.origin != terminal_origin(&transport, stream.data.0.id().into())?
            {
                Err(ChannelReady::OpenOutcomeUnknown)
            } else if state.active.values().filter(|f| !f.header).count() >= MAX_OPERATIONS {
                Err(ChannelReady::Busy)
            } else {
                state.active.get_mut(&owner.id).unwrap().header = false;
                state.active.get_mut(&owner.id).unwrap().channel = Some(request.id.clone());
                state.channels.insert(
                    request.id.clone(),
                    RetainedTerminal {
                        peer,
                        workspace: workspace.clone(),
                        origin: request.origin,
                        member: transport.is_member(),
                        generation: request.generation,
                        incoming: sender,
                    },
                );
                Ok(None)
            }
        };
        match reservation {
            Ok(Some(slot)) => {
                slot.send((transport, stream));
                return Ok(());
            }
            Err(ready) => {
                stream.finish_open(ready).await?;
                return Ok(());
            }
            Ok(None) => {}
        }
        let client = match backend.attach(&workspace, columns, rows, &owner.cancel).await {
            Ok(client) => client,
            Err(error) => {
                stream.finish_open(ChannelReady::Rejected).await?;
                return Err(error.into());
            }
        };
        let (logical, read, write) = DataStream::local(terminal::MAX_BYTES);
        let channel = BusinessChannel::new(self.budget.clone(), ChannelClass::Terminal);
        let network = async {
            loop {
                let outcome = channel.accept_carrier(stream, &transport, async {
                    #[cfg(feature = "nat-lab-test-hooks")]
                    while self.ready_paused.load(Ordering::SeqCst) {
                        tokio::select! {
                            _ = self.ready_changed.notified() => {},
                            error = transport.carrier_ended() => return Err(error),
                        }
                    }
                    Ok(())
                }).await;
                match outcome {
                    Ok(()) => return Ok(()),
                    Err(ChannelError::Business(error)) => return Err(error.into()),
                    Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                    Err(ChannelError::NetworkInterrupted) => {}
                }
                let at = channel.begin_recovery();
                (transport, stream) = tokio::time::timeout_at(at, replacements.recv())
                    .await
                    .map_err(|_| RecoveryExpired)?
                    .ok_or("terminal channel ended")?;
                self.authorize(owner)?;
                self.attach_connection(owner, transport.clone())?;
            }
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

    async fn reopen(
        &self,
        owner: &Operation,
        resources: &crate::resources::ResourceEndpoint,
        address: &EndpointAddr,
        workspace: &str,
        columns: u16,
        rows: u16,
        request: &mut ChannelRequest,
        at: tokio::time::Instant,
    ) -> Result<(ServiceTransport, ChannelStream, ()), ClientError> {
        loop {
            let (next, stream, attempt) = resources
                .reconnect_channel(address.clone(), MemberService::TerminalChannel, at, request)
                .await?;
            *request = attempt;
            self.attach_connection(owner, next.clone())?;
            let wire = TerminalRequest::AttachChannel {
                workspace: workspace.into(),
                columns,
                rows,
                channel: request.clone(),
            };
            match stream.open_terminal(&wire, Some(at)).await {
                Ok(stream) => return Ok((next, stream, ())),
                Err(error) if error.is::<OpenReceiptLost>() => continue,
                Err(error) => return Err(error),
            }
        }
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
        state.active.get(&id)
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
        self.runtime().terminal.pairing_fault.interrupt_first_control()
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_release_terminal_resume_data(&self, generation: usize) -> bool {
        self.runtime().terminal.pairing_fault.release_data(generation)
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_terminal_ready(&self, paused: bool) {
        let client_runtime = self.runtime();
        client_runtime.terminal.ready_paused.store(paused, Ordering::SeqCst);
        client_runtime.terminal.ready_changed.notify_waiters();
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_pause_terminal_input(&self, paused: bool) {
        let client_runtime = self.runtime();
        client_runtime.terminal.input_paused.store(paused, Ordering::SeqCst);
        client_runtime.terminal.ready_changed.notify_waiters();
    }
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn test_terminal_input_waiting(&self) -> bool {
        let client_runtime = self.runtime();
        client_runtime.terminal.input_waiting.load(Ordering::SeqCst)
    }
    pub async fn terminal_environments(&self) -> Result<Value, ClientError> {
        Tmux::environments().await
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
            let access = client_runtime.services.lock().await.access(&node).await?;
            if !access.member(access.local) {
                return Err("only members provide terminals".into());
            }
            format!("{}:{}", node.anchor.genesis, access.local)
        };
        let existing = client_runtime.terminal.state.lock().unwrap().backend.clone();
        let backend = if let Some(backend) = existing {
            if backend.configuration != configuration {
                return Err("terminal provider environment already configured".into());
            }
            backend
        } else {
            Tmux::configure(configuration, owner).await?
        };
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access(&node).await?;
        if !access.member(access.local) {
            return Err("terminal provider membership ended".into());
        }
        {
            let mut state = client_runtime.terminal.state.lock().unwrap();
            if state.closed {
                return Err("terminal host closed".into());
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
        client_runtime.terminal.enforce_access(&services.access(&node).await?);
        Ok(client_runtime.terminal.status())
    }
    pub async fn disable_terminal(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let _configuring = client_runtime.terminal.configuring.lock().await;
        let capable = client_runtime.terminal.disable_provider();
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access(&node).await?;
        client_runtime.terminal.enforce_access(&access);
        if let Some(change) = access.declaration_change(Service::Terminal, capable, false) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        Ok(client_runtime.terminal.status())
    }
    pub fn terminal_status(&self) -> Value {
        let client_runtime = self.runtime();
        client_runtime.terminal.status()
    }

    async fn terminal_operation(client_runtime: &NativeClientRuntime, address: EndpointAddr) -> Result<Operation, ClientError> {
        client_runtime.require_ready()?;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let node = client_runtime.node.lock().await;
        let access = client_runtime.services.lock().await.access(&node).await?;
        client_runtime.terminal.enforce_access(&access);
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
    pub async fn attach_terminal(
        &self,
        address: EndpointAddr,
        workspace: String,
        columns: u16,
        rows: u16,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let request = TerminalRequest::Attach {
            workspace: workspace.clone(),
            columns,
            rows,
        };
        request.validate()?;
        if client_runtime.terminal.state.lock().unwrap().attachments.len() >= MAX_OPERATIONS {
            return Err("terminal attachment limit reached".into());
        }
        let owner = Self::terminal_operation(&client_runtime, address.clone()).await?;
        let business = BusinessChannel::new(client_runtime.terminal.budget.clone(), ChannelClass::Terminal);
        let (connection, stream, channel_request) = tokio::select! { biased;
            _ = owner.cancel.cancelled() => return Err("terminal attach cancelled".into()),
            result = async {
                let (connection, stream, mut channel) = {
                    let _contact = owner.contact.as_ref().expect("terminal contact owner").lock().await;
                    let contact = client_runtime.resources.dial_service(address.clone(), MemberService::TerminalChannel).await?;
                    contact.channel(MemberService::TerminalChannel, None).await?
                };
                client_runtime.terminal.attach_connection(&owner, connection.clone())?;
                let wire = TerminalRequest::AttachChannel { workspace:workspace.clone(), columns, rows, channel:channel.clone() };
                match stream.open_terminal(&wire, None).await {
                    Ok(stream) => Ok::<_,ClientError>((connection, stream, channel)),
                    Err(error) if error.is::<OpenReceiptLost>() => {
                        let at = business.begin_recovery();
                        let (connection, stream, ()) = client_runtime.terminal.reopen(&owner,&client_runtime.resources,&address,&workspace,columns,rows,&mut channel,at).await.map_err(crate::business_channel::first_open_failure)?;
                        Ok((connection, stream, channel))
                    }
                    Err(error) => Err(crate::business_channel::first_open_failure(error)),
                }
            } => result?,
        };
        client_runtime.terminal
            .state
            .lock()
            .unwrap()
            .active
            .get_mut(&owner.id)
            .unwrap()
            .channel = Some(channel_request.id.clone());
        let id = owner.id;
        let (sender, outgoing) = mpsc::channel(terminal::QUEUE_CAPACITY);
        let (incoming, receiver) = mpsc::channel(terminal::QUEUE_CAPACITY);
        let outcome = Arc::new(Mutex::new(None));
        let slot = Arc::new(Attachment {
            peer: VerifyingKey::from_bytes(address.id.as_bytes())?,
            outgoing: sender,
            incoming: AsyncMutex::new(receiver),
            cancel: owner.cancel.clone(),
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
        let ready_workspace = workspace.clone();
        let resources = client_runtime.resources.clone();
        tasks.spawn(async move {
            let (logical, read, write) = DataStream::local(terminal::MAX_BYTES);
            let channel = business;
            let mut owner = owner;
            let work = async {
                let mut request = channel_request;
                let network = async {
                    let mut carrier = Some((connection, stream));
                    while let Some((connection, stream)) = carrier {
                        carrier = channel.carry_or_reopen(stream, &connection, |deadline| {
                            runtime.reopen(
                                &owner, &resources, &address, &workspace, columns, rows,
                                &mut request, deadline,
                            )
                        }).await?;
                    }
                    Ok(())
                };
                let io = terminal::consume_on_stream(logical, std::future::pending(), &owner.cancel, outgoing, incoming, true);
                tokio::pin!(io);
                let carried = channel.run(read, write, network);
                tokio::pin!(carried);
                tokio::select! {
                    result = &mut io => if result { carried.await.is_ok() } else { false },
                    result = &mut carried => {
                        if let Err(error)=&result {eprintln!("TERMINAL_CHANNEL_ENDED {error}");}
                        io.await
                    }
                }
            };
            let completed = tokio::select! { biased; _ = owner.cancel.cancelled() => false, result = work => result };
            *outcome.lock().unwrap() = Some(completed);
            owner.completed = completed;
        });
        Ok(
            json!({"id":id.to_string(),"workspace":ready_workspace,"attached":true,"max_chunk_bytes":terminal::MAX_BYTES}),
        )
    }
    pub async fn send_terminal(&self, id: &str, message: TerminalInput) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        message.validate()?;
        let slot = client_runtime.terminal.attachment(id)?;
        Self::send_to_terminal(&slot, message).await
    }

    async fn send_to_terminal(slot: &Attachment, message: TerminalInput) -> Result<(), ClientError> {
        tokio::select! { biased;
            _ = slot.cancel.cancelled() => Err("terminal attachment ended".into()),
            result = slot.outgoing.send(message) => result.map_err(|_| "terminal attachment ended".into()),
        }
    }
    pub async fn read_terminal(&self, id: &str, timeout: Duration) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        if timeout > Duration::from_secs(5) {
            return Err("terminal read wait too long".into());
        }
        let slot = client_runtime.terminal.attachment(id)?;
        if !client_runtime
            .terminal
            .state
            .lock()
            .unwrap()
            .access
            .as_ref()
            .is_some_and(|access| terminal::peer_permitted(access, slot.peer))
        {
            return Ok(json!({"pending":false,"attached":false,"failed":true}));
        }
        let waiting = async { slot.incoming.lock().await.recv().await };
        match tokio::time::timeout(timeout, waiting).await {
            Err(_) => Ok(json!({"pending":true,"attached":true})),
            Ok(Some(message)) => {
                Ok(json!({"pending":false,"attached":!message.detached(),"message":message}))
            }
            Ok(None) => Ok(
                json!({"pending":false,"attached":false,"failed":*slot.outcome.lock().unwrap() != Some(true)}),
            ),
        }
    }
    pub async fn detach_terminal(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let slot = client_runtime.terminal.attachment(id)?;
        let identifier = id.parse::<u64>()?;
        let _close = slot.cancel.clone().drop_guard();
        let protocol = tokio::time::timeout(Duration::from_secs(5), async {
            if !slot.cancel.is_cancelled() {
                let _ = Self::send_to_terminal(&slot, TerminalInput::Detach).await;
            }
            let mut output=slot.incoming.lock().await;
            loop {
                tokio::select! {
                    _=client_runtime.terminal.joined(Some(identifier))=>break,
                    message=output.recv()=>if message.is_none() {client_runtime.terminal.joined(Some(identifier)).await;break;},
                }
            }
        })
        .await;
        if protocol.is_err() {
            slot.cancel.cancel();
        }
        let joined = tokio::time::timeout(
            Duration::from_secs(1),
            client_runtime.terminal.joined(Some(identifier)),
        )
        .await;
        client_runtime.terminal
            .state
            .lock()
            .unwrap()
            .attachments
            .remove(&identifier);
        if joined.is_err() {
            return Err("terminal cancelled owner did not settle".into());
        }
        if protocol.is_err() {
            return Err("terminal detach exceeded deadline; workspace retained".into());
        }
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
        client_runtime.terminal
            .state
            .lock()
            .unwrap()
            .attachments
            .remove(&identifier);
        Ok(json!({"attached":false,"workspace_ended":false,"cancelled":true}))
    }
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
                        if data.len() + tail.len() <= terminal::MAX_BYTES => data.append(&mut tail),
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

fn terminal_origin(
    transport: &ServiceTransport,
    stream: u64,
) -> Result<ChannelOrigin, ClientError> {
    let mut connection = [0; 32];
    if let Some(member) = transport.member_connection() {
        member
            .export_keying_material(&mut connection, b"miopunch-terminal-open", &[])
            .map_err(|_| "terminal origin unavailable")?;
    } else if let ServiceTransport::Legacy(member) = transport {
        member
            .export_keying_material(&mut connection, b"miopunch-terminal-open", &[])
            .map_err(|_| "terminal origin unavailable")?;
    }
    Ok(ChannelOrigin { connection, stream })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

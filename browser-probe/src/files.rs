//! Real Blob/OPFS file operations for the independently identified WASM node.
use super::*;
use super::member_services::{ServiceConnection as Connection, ServiceDialer};
use crate::{
    business_channel::ChannelBudget,
    channel_stream::ChannelStream,
    forwarding::ChannelOrigin,
    data_stream::{CHUNK_BYTES, DataStream},
    file_transfer::{
        self, ACTIVE_TASKS, FileError, FileFuture, FileOffer, FileReceipt, FileRequest, FileSink,
        FileSource, FileTaskStatus, FileTasks, FileUpload, MAX_BASENAME, NameUnits, PartialFile,
        Reply, SendError, SendProgress, SendStream,
        channel::{self, FileChannels, FileFlow},
    },
};
use futures_util::FutureExt;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
};
use tokio::sync::Notify;

#[wasm_bindgen(module = "/src/file_storage.js")]
extern "C" {
    fn file_capable() -> bool;
    #[wasm_bindgen(catch)]
    fn file_metadata(file: &JsValue) -> Result<String, JsValue>;
    #[wasm_bindgen(catch)]
    async fn file_slice(file: &JsValue, offset: f64, length: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn files_enable(namespace: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_open(namespace: &str, id: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_write(
        sink: &JsValue,
        offset: f64,
        bytes: &js_sys::Uint8Array,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_checkpoint(sink: &JsValue, offset: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_resume(sink: &JsValue, offset: f64) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_save(sink: &JsValue, basename: &str) -> Result<bool, JsValue>;
    fn sink_acknowledge(sink: &JsValue);
    #[wasm_bindgen(catch)]
    async fn sink_abort(sink: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn received_file(namespace: &str, name: &str) -> Result<JsValue, JsValue>;
}
pub(super) fn capable() -> bool {
    file_capable()
}

struct BrowserSource(JsValue);
impl FileSource for BrowserSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            let bytes = file_slice(&self.0, offset as f64, length as u32)
                .await
                .map_err(|_| FileError::SourceFailed)?;
            Ok(js_sys::Uint8Array::new(&bytes).to_vec())
        })
    }
}

impl FileUpload for BrowserSource {
    fn transfer<'a>(
        &'a mut self,
        mut stream: DataStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError> {
        Box::pin(async move {
            file_transfer::transfer_file(&mut stream, offer, self, |event| progress.update(event))
            .await
        })
    }
}

struct BrowserSink {
    handle: Option<JsValue>,
    basename: String,
    published: Option<PathBuf>,
}
impl BrowserSink {
    async fn abort(&mut self) -> Result<(), FileError> {
        if let Some(sink) = self.handle.take() {
            sink_abort(&sink).await.map_err(|_| FileError::SaveFailed)?;
        }
        Ok(())
    }
}
impl Drop for BrowserSink {
    fn drop(&mut self) {
        if let Some(sink) = self.handle.take() {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = sink_abort(&sink).await;
            });
        }
    }
}
impl FileSink for BrowserSink {
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            sink_write(
                self.handle.as_ref().ok_or(FileError::SaveFailed)?,
                offset as f64,
                &js_sys::Uint8Array::from(bytes.as_slice()),
            )
            .await
            .map_err(|_| FileError::SaveFailed)
        })
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            sink_checkpoint(self.handle.as_ref().ok_or(FileError::SaveFailed)?, offset as f64)
                .await.map_err(|_| FileError::SaveFailed)
        })
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let saved = sink_resume(self.handle.as_ref().ok_or(FileError::UnknownTask)?, offset as f64)
                .await.map_err(|_| FileError::SaveFailed)?;
            if saved.is_null() || file_transfer::source_digest(&mut BrowserSource(saved), offset)
                .await.map_err(|_| FileError::SaveFailed)? != prefix
            {
                return Err(FileError::UnknownTask);
            }
            Ok(())
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move {
            let sink = self.handle.as_ref().ok_or(FileError::SaveFailed)?;
            for name in file_transfer::saved_names(&self.basename, MAX_BASENAME, NameUnits::Bytes) {
                if sink_save(sink, &name)
                    .await
                    .map_err(|_| FileError::SaveFailed)?
                {
                    sink_acknowledge(sink);
                    self.handle = None;
                    self.published = Some(PathBuf::from(&name));
                    return Ok(name);
                }
            }
            Err(FileError::SaveFailed)
        })
    }
    fn local_path(&self) -> Option<&Path> {
        self.published.as_deref()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(self.abort())
    }
}

type Partial = Rc<tokio::sync::Mutex<PartialFile<BrowserSink>>>;

struct RetainedSend {
    address: EndpointAddr,
    offer: FileOffer,
    source: BrowserSource,
}

pub(super) struct BrowserFiles {
    pub(super) enabled: Cell<bool>,
    gate: BrowserGate,
    namespace: String,
    partials: RefCell<BTreeMap<String, Partial>>,
    paused_sends: RefCell<BTreeMap<String, RetainedSend>>,
    channel_budget: Arc<ChannelBudget>,
    channels: Arc<FileChannels<Connection>>,
    pub(super) tasks: FileTasks,
    cancel: tokio_util::sync::CancellationToken,
    running: Cell<usize>,
    joined: Notify,
    connections: RefCell<Vec<Connection>>,
    generation: Cell<u64>,
}

pub(super) struct FileOwner(pub Rc<BrowserFiles>);
impl Drop for FileOwner {
    fn drop(&mut self) {
        self.0.cancel.cancel();
        self.0.tasks.stop_all(false, FileError::ServiceDisabled);
        self.0.channels.stop_receivers(FileError::ServiceDisabled, |_| true);
        for connection in self.0.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::ServiceDisabled);
        }
    }
}

struct Running(Rc<BrowserFiles>);
impl Running {
    fn new(service: &Rc<BrowserFiles>) -> Self {
        service.running.set(service.running.get() + 1);
        Self(service.clone())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get() - 1);
        self.0.joined.notify_waiters();
    }
}

impl BrowserFiles {
    pub fn start(
        endpoint: RestrictedEndpoint,
        gate: BrowserGate,
        incoming: Rc<incoming::IncomingDispatcher>,
        budget: Duration,
        channel_budget: Arc<ChannelBudget>,
    ) -> Rc<Self> {
        let service = Rc::new(Self {
            enabled: Cell::new(false),
            gate: gate.clone(),
            namespace: endpoint.id().to_string(),
            partials: RefCell::new(BTreeMap::new()),
            paused_sends: Default::default(),
            channel_budget,
            channels: Default::default(),
            tasks: FileTasks::default(),
            cancel: tokio_util::sync::CancellationToken::new(),
            running: Cell::new(0),
            joined: Notify::new(),
            connections: RefCell::new(Vec::new()),
            generation: Cell::new(0),
        });
        for _ in 0..ACTIVE_TASKS {
            let owner = Running::new(&service);
            let endpoint = endpoint.clone();
            let gate = gate.clone();
            let incoming = incoming.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let service = owner.0.clone();
                let _owner = owner;
                loop {
                    let work = async {
                        service.expire().await;
                        let (accepting, deadline) = n0_future::time::timeout(
                            Duration::from_secs(60),
                            incoming.receive_service(
                                file_transfer::FILE_ALPN,
                                budget,
                                &service.cancel,
                            ),
                        )
                        .await
                        .map_err(|_| error("file service maintenance tick"))??;
                        let attempt = crate::connection_coordinator::AttemptContext::new(
                            deadline,
                            service.cancel.clone(),
                        );
                        use crate::connection_coordinator::{
                            AttemptRole, MemberPathAdapter, SessionPurpose,
                        };
                        let caps = gate.capabilities(AttemptRole::Responder);
                        let coordinator =
                            crate::connection_coordinator::ConnectionCoordinator::new_restricted(
                                endpoint.clone(),
                                caps.permitted,
                                vec![],
                            );
                        let connection = coordinator
                            .accept_accepting(accepting, SessionPurpose::MemberBusiness, attempt)
                            .await
                            .map_err(error)?;
                        gate.qualified_snapshot(&connection).await?;
                        Ok::<_, JsValue>(Connection::from(connection))
                    }
                    .fuse();
                    let stopped = service.cancel.cancelled().fuse();
                    futures_util::pin_mut!(work, stopped);
                    let result = futures_util::select_biased! { _ = stopped => break, result = work => result };
                    if let Ok(connection) = result {
                        let _connection = RequestConnection(Some(connection.clone()));
                        service.connections.borrow_mut().push(connection.clone());
                        service.receive(connection.clone()).await;
                        service
                            .connections
                            .borrow_mut()
                            .retain(|item| !item.same_flow(&connection));
                    }
                    if service.cancel.is_cancelled() {
                        break;
                    }
                }
            });
        }
        service
    }

    async fn expire(&self) {
        let expired: Vec<_> = self
            .partials
            .borrow()
            .keys()
            .filter(|id| self.tasks.expired(id))
            .cloned()
            .collect();
        for id in expired {
            let partial = self.partials.borrow().get(&id).cloned();
            if let Some(partial) = partial {
                let mut partial = partial.lock().await;
                if self.tasks.expired(&id) {
                    file_transfer::discard_partial(
                        &mut *partial,
                        &self.tasks,
                        FileError::Interrupted,
                    )
                    .await;
                    self.partials.borrow_mut().remove(&id);
                }
            }
        }
    }

    pub(super) fn request_cancel(self: &Rc<Self>, id: &str) -> Result<bool, FileError> {
        self.stop_task(id, FileError::Cancelled)
    }

    fn stop_task(self: &Rc<Self>, id: &str, reason: FileError) -> Result<bool, FileError> {
        let requested = self.tasks.stop(id, reason)?;
        if requested
            && self
                .tasks
                .status_for(id)
                .is_some_and(|status| status.direction == "receive")
        {
            let owner = Running::new(self);
            let id = id.to_owned();
            wasm_bindgen_futures::spawn_local(async move {
                let service = owner.0.clone();
                let _owner = owner;
                let partial = service.partials.borrow().get(&id).cloned();
                if let Some(partial) = partial {
                    file_transfer::discard_partial(
                        &mut *partial.lock().await,
                        &service.tasks,
                        reason,
                    )
                    .await;
                    service.partials.borrow_mut().remove(&id);
                }
            });
        }
        Ok(requested)
    }

    async fn prepare(
        &self,
        offer: &FileOffer,
        peer: &str,
        cancel: &tokio_util::sync::CancellationToken,
        retained_only: bool,
    ) -> Result<Partial, FileError> {
        offer.validate()?;
        let generation = self.generation.get();
        if !self.enabled.get() {
            return Err(FileError::ServiceDisabled);
        }
        let access = self
            .gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
            .map_err(|_| FileError::Rejected)?;
        if !peer
            .parse()
            .ok()
            .is_some_and(|peer| access.can_receive(peer))
        {
            return Err(FileError::Rejected);
        }
        self.expire().await;
        if !self.enabled.get() || generation != self.generation.get() {
            return Err(FileError::ServiceDisabled);
        }
        let existing = self.partials.borrow().get(&offer.id).cloned();
        if let Some(partial) = existing {
            let matches = {
                let file = partial.lock().await;
                file.offer == *offer && file.peer == peer
            };
            return if matches {
                Ok(partial)
            } else {
                Err(FileError::Rejected)
            };
        }
        if retained_only {
            return Err(FileError::UnknownTask);
        }
        if self.partials.borrow().len() >= file_transfer::TASK_HISTORY {
            let completed = self.partials.borrow().iter().find_map(|(id, partial)| {
                partial
                    .try_lock()
                    .ok()
                    .filter(|file| file.receipt.is_some())
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                self.partials.borrow_mut().remove(&id);
            } else {
                return Err(FileError::Busy);
            }
        }
        if offer.name.len() > MAX_BASENAME {
            return Err(FileError::SaveFailed);
        }
        let sink = match sink_open(&self.namespace, &offer.id).await {
            Ok(sink)
                if !cancel.is_cancelled()
                    && self.enabled.get()
                    && generation == self.generation.get() =>
            {
                BrowserSink {
                    handle: Some(sink),
                    basename: offer.name.clone(),
                    published: None,
                }
            }
            Ok(sink) => {
                let mut sink = BrowserSink {
                    handle: Some(sink),
                    basename: offer.name.clone(),
                    published: None,
                };
                let reason = file_transfer::reject_prepared(
                    &mut sink,
                    &self.tasks,
                    &offer.id,
                    if cancel.is_cancelled() { self.tasks.stop_reason(&offer.id) } else { FileError::ServiceDisabled },
                )
                .await;
                return Err(reason);
            }
            Err(_) => {
                return Err(FileError::SaveFailed);
            }
        };
        let partial = Rc::new(tokio::sync::Mutex::new(PartialFile::new(
            offer.clone(),
            peer.into(),
            sink,
        )));
        self.partials
            .borrow_mut()
            .insert(offer.id.clone(), partial.clone());
        Ok(partial)
    }

    async fn reject_receive(&self, offer: &FileOffer, peer: &str, reason: FileError) {
        let partial = self.partials.borrow().get(&offer.id).cloned();
        if let Some(partial) = partial {
            let remove = file_transfer::reject_owned_partial(
                &mut *partial.lock().await,
                &self.tasks,
                offer,
                peer,
                reason,
            )
            .await;
            if remove {
                self.partials.borrow_mut().remove(&offer.id);
            }
        } else {
            self.tasks.fail_receive(&offer.id, reason);
        }
    }

    pub(super) async fn receive(self: &Rc<Self>, connection: Connection) {
        let peer = connection.remote_id();
        let guest = self.gate.service_snapshot().is_ok_and(|saved| {
            saved.guest.is_some() || saved.guest_pair(peer, file_transfer::FILE_ALPN)
        });
        if !guest {
            connection.close(file_transfer::stop_code(FileError::Rejected).into(), b"member files require a paired channel");
            return;
        }
        let _owner = Running::new(self);
        if let Ok(stream) = connection.stream(false).await {
            self.receive_operation(peer.to_string(), FileFlow::Scoped(connection), stream).await;
        }
    }

    pub(super) fn receive_member(self: &Rc<Self>, connection: Connection, stream: ChannelStream, origin: ChannelOrigin) {
        if self.connections.borrow().len() >= 16 {
            stop_receive_transport(&connection, FileError::Busy);
            return;
        }
        self.connections.borrow_mut().push(connection.clone());
        let owner = Running::new(self);
        wasm_bindgen_futures::spawn_local(async move {
            let service = &owner.0;
            let peer = connection.remote_id();
            if !service.enabled.get() || !service.permits(peer, true) {
                let reason = if service.enabled.get() { FileError::Rejected } else { FileError::ServiceDisabled };
                stop_receive_transport(&connection, reason);
            } else if connection.track(&service.gate, file_transfer::FILE_ALPN).is_ok() {
                service.channels.serve(peer, origin, connection.clone(), stream, service.channel_budget.clone(),
                    |flow, records| service.receive_operation(peer.to_string(), flow, records)).await;
            }
            service.connections.borrow_mut().retain(|flow| !flow.same_flow(&connection));
        });
    }

    fn permits(&self, peer: iroh::EndpointId, receive: bool) -> bool {
        self.gate.service_snapshot().and_then(|saved| saved.service_access()).ok().is_some_and(|access| {
            VerifyingKey::from_bytes(peer.as_bytes()).ok().is_some_and(|peer| {
                if receive { access.can_receive(peer) } else { access.can_send(peer) }
            })
        })
    }

    async fn receive_operation(self: &Rc<Self>, peer: String, connection: FileFlow<Connection>, mut stream: DataStream) {
        let request = match stream.read_control::<FileRequest>().await {
            Ok(request) => request,
            Err(_) => return,
        };
        let allowed = peer.parse().ok().is_some_and(|peer| self.permits(peer, true));
        let Some(request) = request
            .transfer_or_answer(
                &mut stream,
                &self.tasks,
                &peer,
                self.enabled.get() && allowed,
            )
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let offer = &request.offer;
        if !self.enabled.get() || !allowed {
            let reason = if self.enabled.get() {
                FileError::Rejected
            } else {
                FileError::ServiceDisabled
            };
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        if offer.selected_destination || offer.tree_entries.is_some() {
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: if offer.selected_destination {
                        FileError::Rejected
                    } else {
                        FileError::UnsupportedDirectory
                    },
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let needs_approval = self.enabled.get()
            && self
                .gate
                .service_snapshot()
                .and_then(|saved| saved.service_access())
                .ok()
                .is_some_and(|access| {
                    peer.parse()
                        .ok()
                        .is_some_and(|peer| !access.member(peer) && access.can_receive(peer))
                });
        let mut reservation = match request.reserve(&self.tasks, &peer, needs_approval) {
            Ok(reservation) => reservation,
            Err(reason) => {
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        if let Err(reason) = reservation.await_approval(&connection).await {
            self.reject_receive(offer, &peer, reason).await;
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        if let Some(receipt) = reservation.completed_receipt() {
            let _ = stream.write_control(&Reply::Saved { receipt }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        reservation.preparing();
        let partial = match self
            .prepare(offer, &peer, &reservation.token(), request.retained_only())
            .await
        {
            Ok(partial) => partial,
            Err(reason) => {
                self.reject_receive(offer, &peer, reason).await;
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        let mut partial = partial.lock().await;
        if partial.offer != *offer || partial.peer != peer {
            let remove = file_transfer::reject_owned_partial(
                &mut partial,
                &self.tasks,
                offer,
                &peer,
                FileError::Rejected,
            )
            .await;
            drop(partial);
            if remove {
                self.partials.borrow_mut().remove(&offer.id);
            }
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: FileError::Rejected,
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let id = offer.id.clone();
        let result =
            file_transfer::run_receive(&mut stream, &mut partial, &self.tasks, &connection, request.retained_only()).await;
        if result.is_err() && !matches!(result, Err(FileError::Interrupted | FileError::Paused)) {
            self.partials.borrow_mut().remove(&id);
        }
        drop(partial);
        wait_for_sender(&connection).await;
    }

    async fn disable(&self) {
        self.enabled.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.tasks.stop_all(true, FileError::ServiceDisabled);
        self.channels.stop_receivers(FileError::ServiceDisabled, |_| true);
        for connection in self.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::ServiceDisabled);
        }
        let partials: Vec<_> = self
            .partials
            .borrow()
            .iter()
            .map(|(id, partial)| (id.clone(), partial.clone()))
            .collect();
        for (id, partial) in partials {
            if !self.cancel.is_cancelled()
                && self.tasks.status_for(&id).is_some_and(|task| task.state == file_transfer::FileState::Paused)
            {
                continue;
            }
            file_transfer::discard_partial(
                &mut *partial.lock().await,
                &self.tasks,
                self.tasks.stop_reason(&id),
            )
            .await;
            self.partials.borrow_mut().remove(&id);
        }
    }

    pub(super) fn reset_for_network(self: &Rc<Self>) {
        self.paused_sends.borrow_mut().clear();
        self.enabled.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.tasks.stop_all(false, FileError::AccessRevoked);
        self.channels.stop_receivers(FileError::AccessRevoked, |_| true);
        for connection in self.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::AccessRevoked);
        }
        let partials = std::mem::take(&mut *self.partials.borrow_mut());
        let files = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            for partial in partials.into_values() {
                file_transfer::discard_partial(&mut *partial.lock().await, &files.tasks, FileError::AccessRevoked).await;
            }
        });
    }

    pub async fn close(&self) {
        self.cancel.cancel();
        self.tasks.stop_all(false, FileError::ServiceDisabled);
        self.channels.stop_receivers(FileError::ServiceDisabled, |_| true);
        for connection in self.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::ServiceDisabled);
        }
        loop {
            let joined = self.joined.notified();
            if self.running.get() == 0 {
                break;
            }
            joined.await;
        }
        self.disable().await;
    }
    pub(super) fn enforce_access(self: &Rc<Self>) {
        let Ok(access) = self
            .gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
        else {
            return;
        };
        self.channels.stop_receivers(FileError::AccessRevoked, |peer| !self.permits(peer, true));
        for connection in self.connections.borrow().iter() {
            if !VerifyingKey::from_bytes(connection.remote_id().as_bytes())
                .ok()
                .is_some_and(|peer| access.can_receive(peer))
            {
                stop_receive_transport(connection, FileError::AccessRevoked);
            }
        }
        for task in self.tasks.status() {
            if task.state.active()
                && !task.peer.parse().ok().is_some_and(|peer| {
                    if task.direction == "receive" {
                        access.can_receive(peer)
                    } else {
                        access.can_send(peer)
                    }
                })
            {
                let _ = self.stop_task(&task.id, FileError::AccessRevoked);
            }
        }
    }
}

fn stop_receive_transport(connection: &Connection, reason: FileError) {
    let code = file_transfer::stop_code(reason);
    let code = if connection.is_member() { channel::member_stop_code(code) } else { code };
    connection.close(code.into(), b"file receive stopped");
}

async fn wait_for_sender(connection: &FileFlow<Connection>) {
    if let FileFlow::Scoped(connection) = connection {
        let _ = n0_future::time::timeout(Duration::from_secs(5), connection.closed()).await;
        connection.close(0u32.into(), b"browser file receive ended");
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Explicit local opt-in to this node's origin-private file directory.
    pub async fn enable_files(&mut self) -> Result<(), JsValue> {
        self.refresh_service_snapshot().await?;
        if !matches!(self.saved.stage(), "Complete" | "GuestActive") || self.files.enabled.get() {
            return Err(rejected());
        }
        let generation = self.files.generation.get();
        self.check_store().await?;
        files_enable(&self.files.namespace).await?;
        if self.files.cancel.is_cancelled()
            || self.files.enabled.get()
            || generation != self.files.generation.get()
        {
            return Err(rejected());
        }
        self.gate.update_saved(|saved| {
            if generation != self.files.generation.get() {
                return Err(rejected());
            }
            *saved = saved.declare_files(true)?;
            Ok(())
        })
        .await?;
        self.files
            .generation
            .set(self.files.generation.get().wrapping_add(1));
        self.files.enabled.set(true);
        Ok(())
    }
    pub async fn disable_files(&mut self) -> Result<(), JsValue> {
        self.files.disable().await;
        self.gate.update_saved(|saved| {
            *saved = saved.declare_files(false)?;
            Ok(())
        })
        .await
    }
    pub fn file_status(&self) -> String {
        serde_json::json!({"enabled":self.files.enabled.get(), "tasks":self.files.tasks.status(),
            "chunk_bytes":CHUNK_BYTES,"active_limit":ACTIVE_TASKS,"history_limit":file_transfer::TASK_HISTORY}).to_string()
    }
    pub fn cancel_file(&self, task: String) -> Result<bool, JsValue> {
        self.files.request_cancel(&task).map_err(error)
    }
    pub fn disconnect_file(&self, task: String) -> Result<(), JsValue> {
        self.files.tasks.disconnect(&task).map_err(error)
    }
    pub fn approve_file(&self, task: String) -> Result<bool, JsValue> {
        self.files.tasks.decide_file(&task, true).map_err(error)
    }
    pub fn reject_file(&self, task: String) -> Result<bool, JsValue> {
        self.files.tasks.decide_file(&task, false).map_err(error)
    }
    /// Returns a real saved File handle; the host may export it through platform
    /// save UI. This does not allocate or serialize its complete contents.
    pub async fn received_file(&self, name: String) -> Result<JsValue, JsValue> {
        self.check_store().await?;
        if !file_transfer::is_basename(&name) || name.len() > MAX_BASENAME {
            return Err(error(FileError::InvalidFile));
        }
        received_file(&self.files.namespace, &name).await
    }

    pub async fn send_file(&self, target: String, file: JsValue) -> Result<String, JsValue> {
        self.check_store().await?;
        let target: iroh_base::EndpointId = target.parse().map_err(error)?;
        let saved = self.gate.service_snapshot()?;
        if !matches!(saved.stage(), "Complete" | "GuestActive") || !self.files.permits(target, false) {
            return Err(rejected());
        }
        let address = saved.service_address_for(target)?;
        let metadata: Metadata = serde_json::from_str(&file_metadata(&file)?).map_err(error)?;
        let id = hex::encode(rand::random::<[u8; 16]>());
        let cancel = self.files.tasks.begin(FileTaskStatus::new(
            id.clone(), "send", target.to_string(), metadata.name.clone(), metadata.size,
        )).map_err(error)?;
        let dialer = self.service_dialer();
        let owner = Running::new(&self.files);
        let budget = self.caller_budget;
        let task = id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let service = &owner.0;
            let work = async {
                let mut source = BrowserSource(file);
                let offer = FileOffer {
                    selected_destination: false,
                    tree_entries: None,
                    id: task.clone(),
                    name: metadata.name,
                    size: metadata.size,
                    sha256: file_transfer::source_digest(&mut source, metadata.size).await?,
                };
                Ok::<_, FileError>(RetainedSend { address, offer, source })
            };
            let prepared = tokio::select! { biased;
                _ = cancel.cancelled() => Err(service.tasks.stop_reason(&task)),
                prepared = work => prepared,
            };
            let result = match prepared {
                Ok(prepared) => service.send_prepared(prepared, dialer, budget, cancel, false).await,
                Err(reason) => Err(reason),
            };
            service.tasks.finish(&task, &result);
        });
        Ok(id)
    }

    /// Continue the same file task. A replacement Blob is accepted only when
    /// its content matches the original selection.
    pub async fn continue_file(&self, task: String, replacement: Option<JsValue>) -> Result<(), JsValue> {
        self.check_store().await?;
        let status = self.files.tasks.status_for(&task).ok_or_else(|| error(FileError::UnknownTask))?;
        let target: iroh::EndpointId = status.peer.parse().map_err(error)?;
        if !self.files.permits(target, false) {
            return Err(error(FileError::AccessRevoked));
        }
        let (mut retained, cancel) = {
            let mut paused = self.files.paused_sends.borrow_mut();
            if !paused.contains_key(&task) {
                return Err(error(FileError::UnknownTask));
            }
            let cancel = self.files.tasks.begin_resume(&task).map_err(error)?;
            (paused.remove(&task).expect("owned paused Blob"), cancel)
        };
        let dialer = self.service_dialer();
        let owner = Running::new(&self.files);
        let budget = self.caller_budget;
        wasm_bindgen_futures::spawn_local(async move {
            let service = &owner.0;
            let checked = async {
                let mut source = if let Some(file) = replacement {
                    let metadata: Metadata = serde_json::from_str(&file_metadata(&file).map_err(|_| FileError::SourceFailed)?)
                        .map_err(|_| FileError::SourceFailed)?;
                    if metadata.size != status.size {
                        return Err(FileError::IntegrityMismatch);
                    }
                    Some(BrowserSource(file))
                } else {
                    None
                };
                let digest = file_transfer::source_digest(source.as_mut().unwrap_or(&mut retained.source), status.size).await?;
                if retained.offer.sha256 != digest {
                    return Err(FileError::IntegrityMismatch);
                }
                if let Some(source) = source {
                    retained.source = source;
                }
                Ok(())
            };
            let checked = tokio::select! { biased;
                _ = cancel.cancelled() => Err(service.tasks.stop_reason(&task)),
                result = checked => result,
            };
            let result = match checked {
                Ok(()) => service.send_prepared(retained, dialer, budget, cancel, true).await,
                Err(reason) if !cancel.is_cancelled() => {
                    service.paused_sends.borrow_mut().insert(task.clone(), retained);
                    service.tasks.update(&task, |status| status.error = Some(reason));
                    Err(FileError::Paused)
                }
                Err(reason) => Err(reason),
            };
            service.tasks.finish(&task, &result);
        });
        Ok(())
    }
}

#[derive(Deserialize)]
struct Metadata {
    name: String,
    size: u64,
}

impl BrowserFiles {
    async fn send_prepared(
        self: &Rc<Self>,
        mut retained: RetainedSend,
        dialer: ServiceDialer,
        budget: Duration,
        cancel: tokio_util::sync::CancellationToken,
        resume: bool,
    ) -> Result<FileReceipt, FileError> {
        let id = retained.offer.id.clone();
        let result = {
            let work = file_transfer::run_send(
                &self.tasks, &retained.offer, budget, resume,
                |deadline| self.open_file(dialer.clone(), retained.address.clone(), deadline, cancel.clone()),
                &mut retained.source,
            );
            tokio::select! { biased;
                _ = cancel.cancelled() => Err(self.tasks.stop_reason(&id)),
                result = work => result,
            }
        };
        if result == Err(FileError::Paused) {
            self.paused_sends.borrow_mut().insert(id, retained);
        }
        result
    }

    async fn open_file(
        &self,
        dialer: ServiceDialer,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(SendStream<FileFlow<Connection>>, DataStream), FileError> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure};
        if !self.permits(address.id, false) {
            return Err(FileError::AccessRevoked);
        }
        let (connection, pair) = dialer.file_channel(address.clone(), deadline, cancel.clone(), None)
            .await.map_err(|failure| match failure {
                ContactDialFailure::Terminal(ConnectError::IdentityOrAdmissionRejected) => FileError::Rejected,
                _ => FileError::Interrupted,
            })?;
        self.gate.qualified_snapshot(&connection).await.map_err(|_| FileError::Rejected)?;
        let (flow, stream) = if let Some((stream, request)) = pair {
            channel::open((connection, stream, request), self.channel_budget.clone(), deadline, move |at, previous| {
                let address = address.clone();
                let cancel = cancel.clone();
                let dialer = dialer.clone();
                async move { dialer.reconnect_file(&address, at, &cancel, &previous).await }
            }).await?
        } else {
            let stream = connection.stream(true).await.map_err(|error| {
                connection.peer_error().unwrap_or_else(|| file_transfer::wire(error))
            })?;
            (FileFlow::Scoped(connection), stream)
        };
        Ok((SendStream::new(flow, |flow| {
            if let FileFlow::Scoped(connection) = flow {
                connection.close(0u32.into(), b"browser file send ended");
            }
        }), stream))
    }
}

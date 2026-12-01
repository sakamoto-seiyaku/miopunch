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
        ReceiveCheckpoint, Reply, SendCheckpoint, SendError, SendProgress, SendStream, TaskRecord,
        channel::{self, FileChannels, FileFlow},
    },
};
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
};
use tokio::sync::Notify;

#[path = "file_journal.rs"]
mod journal;

#[wasm_bindgen(module = "/src/file_storage.js")]
extern "C" {
    fn file_capable() -> bool;
    #[wasm_bindgen(catch)]
    fn file_metadata(file: &JsValue) -> Result<String, JsValue>;
    fn source_handle(selection: &JsValue) -> JsValue;
    #[wasm_bindgen(catch)]
    async fn source_file(selection: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn file_slice(file: &JsValue, offset: f64, length: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn files_enable(namespace: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_open(namespace: &str, id: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_reopen(namespace: &str, id: &str, handle: &JsValue) -> Result<JsValue, JsValue>;
    fn sink_handle(sink: &JsValue) -> JsValue;
    #[wasm_bindgen(catch)]
    async fn sink_write(
        sink: &JsValue,
        offset: f64,
        bytes: &js_sys::Uint8Array,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_checkpoint(sink: &JsValue, offset: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_persist(sink: &JsValue, offset: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_snapshot(sink: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_resume(sink: &JsValue, offset: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_release(sink: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_save(sink: &JsValue, basename: &str) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_reserve(sink: &JsValue, basename: &str) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_saved_during_close(sink: &JsValue) -> Result<JsValue, JsValue>;
    fn sink_acknowledge(sink: &JsValue);
    #[wasm_bindgen(catch)]
    async fn sink_abort(sink: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn received_file(namespace: &str, name: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn published_file(namespace: &str, name: &str) -> Result<JsValue, JsValue>;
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
            file_transfer::transfer_file(&mut stream, offer, self, progress)
            .await
        })
    }
}

struct BrowserSink {
    handle: Option<JsValue>,
    basename: String,
    published: Option<PathBuf>,
    task: String,
    location: String,
    journal: journal::Journal,
    retained: bool,
}
impl BrowserSink {
    fn new(service: &BrowserFiles, offer: &FileOffer, handle: JsValue, retained: bool) -> Self {
        Self {
            handle: Some(handle), basename: offer.name.clone(), published: None,
            task: offer.id.clone(), location: service.partial_path(&offer.id),
            journal: service.journal.borrow().clone(), retained,
        }
    }

    async fn abort(&mut self) -> Result<(), FileError> {
        if let Some(sink) = self.handle.take() {
            sink_abort(&sink).await.map_err(|_| FileError::SaveFailed)?;
        }
        if self.retained {
            self.journal.remove(&self.task).await?;
        }
        Ok(())
    }

    async fn restore_hash(&self, offset: u64, prefix: &str, allow_tail: bool) -> Result<Sha256, FileError> {
        let sink = self.handle.as_ref().ok_or(FileError::UnknownTask)?;
        let saved = sink_snapshot(sink).await.map_err(|_| FileError::SaveFailed)?;
        if saved.is_null() {
            return Err(FileError::UnknownTask);
        }
        let metadata: Metadata = serde_json::from_str(&file_metadata(&saved).map_err(|_| FileError::SaveFailed)?)
            .map_err(|_| FileError::SaveFailed)?;
        if metadata.size < offset || !allow_tail && metadata.size != offset {
            return Err(FileError::UnknownTask);
        }
        let hash = file_transfer::source_hash(&mut BrowserSource(saved), offset)
            .await.map_err(|_| FileError::SaveFailed)?;
        if hex::encode(hash.clone().finalize()) != prefix {
            return Err(FileError::UnknownTask);
        }
        sink_resume(sink, offset as f64).await.map_err(|_| FileError::SaveFailed)?;
        Ok(hash)
    }

    async fn publish(&mut self, checkpoint: Option<&ReceiveCheckpoint>) -> Result<String, FileError> {
        let sink = self.handle.as_ref().ok_or(FileError::SaveFailed)?;
        let basename = self.basename.clone();
        for name in file_transfer::saved_names(&basename, MAX_BASENAME, NameUnits::Bytes) {
            if let Some(checkpoint) = checkpoint {
                if !sink_reserve(sink, &name).await.map_err(|_| FileError::SaveFailed)? {
                    continue;
                }
                self.journal.write(journal::Record::Publishing {
                    checkpoint: checkpoint.clone(), location: self.location.clone(),
                    receipt: checkpoint.receipt(name.clone()), destination: name.clone(),
                }, &sink_handle(sink)).await?;
            }
            if sink_save(sink, &name).await.map_err(|_| FileError::SaveFailed)? {
                self.finish_save(&name);
                return Ok(name);
            }
        }
        Err(FileError::SaveFailed)
    }

    fn finish_save(&mut self, name: &str) {
        if let Some(sink) = self.handle.take() {
            sink_acknowledge(&sink);
        }
        self.published = Some(PathBuf::from(name));
    }
}
impl Drop for BrowserSink {
    fn drop(&mut self) {
        if let Some(sink) = self.handle.take() {
            let retained = self.retained;
            wasm_bindgen_futures::spawn_local(async move {
                if retained { let _ = sink_release(&sink).await; }
                else { let _ = sink_abort(&sink).await; }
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
        Box::pin(async move { self.restore_hash(offset, prefix, false).await.map(|_| ()) })
    }
    fn persist<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let sink = self.handle.as_ref().ok_or(FileError::SaveFailed)?;
            sink_persist(sink, checkpoint.offset as f64).await.map_err(|_| FileError::SaveFailed)?;
            // An IndexedDB transaction continues if this Rust future is
            // cancelled. Its task must be eligible for explicit cleanup.
            self.retained = true;
            self.journal.write(journal::Record::Receive { checkpoint: checkpoint.clone(), location: self.location.clone() }, &sink_handle(sink)).await?;
            Ok(())
        })
    }
    fn persist_receipt<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint, receipt: &'a FileReceipt) -> FileFuture<'a, ()> {
        Box::pin(async move {
            self.journal.write(journal::Record::Saved { identity: checkpoint.identity.clone(), receipt: receipt.clone(), location: receipt.saved_name.clone() }, &JsValue::NULL).await
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(self.publish(None))
    }
    fn save_checkpoint<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, String> {
        Box::pin(self.publish(Some(checkpoint)))
    }
    fn saved_during_close(&mut self) -> FileFuture<'_, Option<String>> {
        Box::pin(async move {
            let Some(sink) = &self.handle else { return Ok(None) };
            let saved = sink_saved_during_close(sink).await.map_err(|_| FileError::SaveFailed)?.as_string();
            if let Some(name) = &saved { self.finish_save(name); }
            Ok(saved)
        })
    }
    fn local_path(&self) -> Option<&Path> {
        self.published.as_deref()
    }
    fn partial_path(&self) -> Option<PathBuf> {
        self.handle.is_some().then(|| PathBuf::from(&self.location))
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(self.abort())
    }
}

type Partial = Rc<tokio::sync::Mutex<PartialFile<BrowserSink>>>;

struct RetainedSend {
    address: EndpointAddr,
    offer: FileOffer,
    source: Option<BrowserSource>,
    handle: JsValue,
    commit_possible: bool,
}

pub(super) struct BrowserFiles {
    pub(super) enabled: Cell<bool>,
    gate: BrowserGate,
    namespace: String,
    partials: RefCell<BTreeMap<String, Partial>>,
    reopened: RefCell<BTreeMap<String, (ReceiveCheckpoint, JsValue)>>,
    paused_sends: RefCell<BTreeMap<String, RetainedSend>>,
    channel_budget: Arc<ChannelBudget>,
    channels: Arc<FileChannels<Connection>>,
    pub(super) tasks: FileTasks,
    cancel: tokio_util::sync::CancellationToken,
    running: Cell<usize>,
    joined: Notify,
    connections: RefCell<Vec<Connection>>,
    generation: Cell<u64>,
    journal: RefCell<journal::Journal>,
}

pub(super) struct FileOwner(pub Rc<BrowserFiles>);
impl Drop for FileOwner {
    fn drop(&mut self) {
        self.0.cancel.cancel();
        self.0.tasks.stop_all(false, FileError::Interrupted);
        self.0.channels.stop_receivers(FileError::Interrupted, |_| true);
        for connection in self.0.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::Interrupted);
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
    pub async fn start(
        endpoint: RestrictedEndpoint,
        gate: BrowserGate,
        incoming: Rc<incoming::IncomingDispatcher>,
        budget: Duration,
        channel_budget: Arc<ChannelBudget>,
        lease: u32,
        network: Option<Hash>,
    ) -> Result<Rc<Self>, JsValue> {
        let namespace = endpoint.id().to_string();
        let journal = journal::Journal::new(lease, file_scope(&namespace, network));
        let tasks = FileTasks::default();
        let mut reopened = BTreeMap::new();
        let mut paused_sends = BTreeMap::new();
        for (record, handle) in journal.records().await? {
            let record = recover_publication(&namespace, &journal, record, &handle).await?;
            let (path, source_required) = match &record {
                journal::Record::Send { checkpoint, .. } => {
                    let identity = &checkpoint.identity;
                    let source_required = handle.is_null();
                    let peer = identity.peer.parse().map_err(error)?;
                    paused_sends.insert(identity.offer.id.clone(), RetainedSend {
                        address: EndpointAddr::new(peer), offer: identity.offer.clone(), source: None, handle,
                        commit_possible: checkpoint.commit_possible,
                    });
                    (None, source_required)
                }
                journal::Record::Receive { checkpoint, location } => {
                    let id = &checkpoint.identity.offer.id;
                    if checkpoint.identity.offer.tree_entries.is_some()
                        || *location != opfs_partial_path(&namespace, id) || handle.is_null()
                    {
                        return Err(error(FileError::SaveFailed));
                    }
                    reopened.insert(id.clone(), (checkpoint.clone(), handle));
                    (Some(PathBuf::from(location)), false)
                }
                journal::Record::Saved { receipt, location, .. } => {
                    if receipt.saved_name != *location {
                        return Err(error(FileError::SaveFailed));
                    }
                    (Some(PathBuf::from(location)), false)
                }
                journal::Record::Publishing { .. } => unreachable!("resolved OPFS save intent"),
            };
            tasks.restore(&record, path, source_required).map_err(error)?;
        }
        let service = Rc::new(Self {
            enabled: Cell::new(false),
            gate: gate.clone(),
            namespace,
            partials: RefCell::new(BTreeMap::new()),
            reopened: RefCell::new(reopened),
            paused_sends: RefCell::new(paused_sends),
            channel_budget,
            channels: Default::default(),
            tasks,
            cancel: tokio_util::sync::CancellationToken::new(),
            running: Cell::new(0),
            joined: Notify::new(),
            connections: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            journal: RefCell::new(journal),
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
        Ok(service)
    }

    fn partial_path(&self, id: &str) -> String {
        opfs_partial_path(&self.namespace, id)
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
            let (checkpoint, handle) = self.reopened.borrow().get(&offer.id).cloned().ok_or(FileError::UnknownTask)?;
            if checkpoint.identity.offer != *offer || checkpoint.identity.peer != peer {
                return Err(FileError::Rejected);
            }
            let handle = sink_reopen(&self.namespace, &offer.id, &handle).await.map_err(|_| FileError::SaveFailed)?;
            if handle.is_null() {
                return Err(FileError::UnknownTask);
            }
            let sink = BrowserSink::new(self, offer, handle, true);
            let hash = sink.restore_hash(checkpoint.offset, &checkpoint.prefix, true).await?;
            if cancel.is_cancelled() || generation != self.generation.get() {
                return Err(if cancel.is_cancelled() { self.tasks.stop_reason(&offer.id) } else { FileError::ServiceDisabled });
            }
            let partial = Rc::new(tokio::sync::Mutex::new(PartialFile::reopen(checkpoint, Vec::new(), sink, hash)));
            self.reopened.borrow_mut().remove(&offer.id);
            self.partials.borrow_mut().insert(offer.id.clone(), partial.clone());
            return Ok(partial);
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
                BrowserSink::new(self, offer, sink, false)
            }
            Ok(sink) => {
                let mut sink = BrowserSink::new(self, offer, sink, false);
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
        let partial = Rc::new(tokio::sync::Mutex::new(PartialFile::durable(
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
            if (!service.enabled.get() && !stream.attempt.resume) || !service.permits(peer, true) {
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

    pub(super) fn reset_for_network(self: &Rc<Self>, network: Hash) {
        let journal = self.journal.borrow().scoped(file_scope(&self.namespace, Some(network)));
        self.journal.replace(journal);
        self.paused_sends.borrow_mut().clear();
        self.reopened.borrow_mut().clear();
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
        self.enabled.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.tasks.stop_all(false, FileError::Interrupted);
        self.channels.stop_receivers(FileError::Interrupted, |_| true);
        for connection in self.connections.borrow().iter() {
            stop_receive_transport(connection, FileError::Interrupted);
        }
        loop {
            let joined = self.joined.notified();
            if self.running.get() == 0 {
                break;
            }
            joined.await;
        }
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

fn opfs_partial_path(namespace: &str, id: &str) -> String {
    format!("miopunch-file-partials-{namespace}/.partial-{id}")
}

fn file_scope(namespace: &str, network: Option<Hash>) -> String {
    format!("{}:{}", namespace, network.map_or_else(String::new, |hash| hash.to_string()))
}

async fn recover_publication(
    namespace: &str,
    journal: &journal::Journal,
    record: journal::Record,
    handle: &JsValue,
) -> Result<journal::Record, JsValue> {
    let journal::Record::Publishing { checkpoint, location, receipt, destination } = record else { return Ok(record) };
    let id = &checkpoint.identity.offer.id;
    if location != opfs_partial_path(namespace, id) || destination != receipt.saved_name
        || checkpoint.identity.offer.tree_entries.is_some() || handle.is_null()
    {
        return Err(error(FileError::SaveFailed));
    }
    let file = published_file(namespace, &destination).await?;
    if !file.is_null() {
        let metadata: Metadata = serde_json::from_str(&file_metadata(&file)?).map_err(error)?;
        if metadata.size == receipt.size && file_transfer::source_digest(&mut BrowserSource(file), receipt.size).await.map_err(error)? == receipt.sha256 {
            let staging = sink_reopen(namespace, id, handle).await?;
            if !staging.is_null() { sink_abort(&staging).await?; }
            let saved = journal::Record::Saved { identity: checkpoint.identity, receipt, location: destination };
            journal.write(saved.clone(), &JsValue::NULL).await.map_err(error)?;
            return Ok(saved);
        }
    }
    Ok(journal::Record::Receive { checkpoint, location })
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
        let handle = source_handle(&file);
        let file = source_file(&file).await?;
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
                Ok::<_, FileError>(RetainedSend { address, offer, source: Some(source), handle, commit_possible: false })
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
        let address = self.gate.service_snapshot()?.service_address_for(target)?;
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
            retained.address = address;
            if retained.commit_possible {
                let store = service.journal.borrow().clone();
                let check = file_transfer::check_saved_before_resume(&retained.offer, budget,
                    |deadline| service.open_file(dialer.clone(), retained.address.clone(), deadline, cancel.clone()));
                let outcome = tokio::select! { biased;
                    _ = cancel.cancelled() => file_transfer::ContinueFrom::Unconfirmed,
                    outcome = check => outcome,
                };
                match outcome {
                    file_transfer::ContinueFrom::Settled(result) => {
                        let result = store.remove(&task).await.and(result);
                        service.tasks.finish(&task, &result);
                        return;
                    }
                    file_transfer::ContinueFrom::Unconfirmed => {
                        service.tasks.update(&task, |status| status.error = Some(FileError::ResultUnconfirmed));
                        service.paused_sends.borrow_mut().insert(task.clone(), retained);
                        service.tasks.finish(&task, &Err(FileError::Paused));
                        return;
                    }
                    file_transfer::ContinueFrom::Partial => retained.commit_possible = false,
                }
            }
            let checked = async {
                let selection = match (replacement, retained.source.is_none()) {
                    (Some(selection), _) => Some(selection),
                    (None, true) => Some(retained.handle.clone()),
                    (None, false) => None,
                };
                let mut opened = if let Some(selection) = selection {
                    let handle = source_handle(&selection);
                    let file = source_file(&selection).await.map_err(|_| FileError::SourceFailed)?;
                    let metadata: Metadata = serde_json::from_str(&file_metadata(&file).map_err(|_| FileError::SourceFailed)?)
                        .map_err(|_| FileError::SourceFailed)?;
                    if metadata.size != status.size {
                        return Err(FileError::IntegrityMismatch);
                    }
                    Some((handle, BrowserSource(file)))
                } else {
                    None
                };
                let source = match &mut opened {
                    Some((_, source)) => source,
                    None => retained.source.as_mut().ok_or(FileError::SourceFailed)?,
                };
                let digest = file_transfer::source_digest(source, status.size).await?;
                if retained.offer.sha256 != digest {
                    return Err(FileError::IntegrityMismatch);
                }
                if let Some((handle, source)) = opened {
                    retained.handle = handle;
                    retained.source = Some(source);
                }
                Ok(())
            };
            let checked = tokio::select! { biased;
                _ = cancel.cancelled() => Err(service.tasks.stop_reason(&task)),
                result = checked => result,
            };
            let result = match checked {
                Ok(()) => service.send_prepared(retained, dialer, budget, cancel, true).await,
                Err(reason) if !cancel.is_cancelled() || service.cancel.is_cancelled() => {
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
        let store = self.journal.borrow().clone();
        let journal = journal::Sending { journal: &store, handle: &retained.handle, durable: Cell::new(resume),
            commit_possible: Cell::new(retained.commit_possible) };
        let mut result = {
            let work = file_transfer::run_send(
                &self.tasks, &retained.offer, budget, resume,
                |deadline| self.open_file(dialer.clone(), retained.address.clone(), deadline, cancel.clone()),
                retained.source.as_mut().expect("checked upload source"),
                Some(&journal),
            );
            tokio::select! { biased;
                _ = cancel.cancelled() => Err(self.tasks.stop_reason(&id)),
                result = work => result,
            }
        };
        retained.commit_possible = journal.commit_possible.get();
        match self.tasks.after_send(&retained.offer, self.cancel.is_cancelled(), journal.durable.get(),
            retained.commit_possible, &mut result)?
        {
            file_transfer::AfterSend::Keep(checkpoint) => {
                if let Some(checkpoint) = checkpoint {
                    store.write(journal::Record::Send { checkpoint, source: () }, &retained.handle).await?;
                }
                self.paused_sends.borrow_mut().insert(id, retained);
            }
            file_transfer::AfterSend::Remove => store.remove(&id).await?,
            file_transfer::AfterSend::Untracked => {},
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

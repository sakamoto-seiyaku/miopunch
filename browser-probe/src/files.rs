//! Real Blob/OPFS file operations for the independently identified WASM node.
use super::member_services::{ServiceConnection as Connection, ServiceDialer};
use super::*;
use crate::{
    business_channel::ChannelContext,
    channel_stream::ChannelStream,
    data_stream::CHUNK_BYTES,
    file_transfer::{
        self, ACTIVE_TASKS, FileError, FileFuture, FileOffer, FileReceipt, FileRequest, FileScope,
        FileSink, FileSource, FileTaskStatus, FileTasks, FileUpload, MAX_BASENAME, NameUnits,
        PartialFile, ReceiptJournal, ReceiveCheckpoint, Reply, STORAGE_CHUNK_BYTES, SendCheckpoint,
        SendError, SendProgress, SendStream, TaskRecord,
        channel::{self, FileChannels, FileFlow, Purpose},
    },
    forwarding::ChannelOrigin,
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
    async fn file_slice(
        file: &JsValue,
        offset: f64,
        length: u32,
        limit: u32,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn files_enable(namespace: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_open(namespace: &str, id: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_reopen(
        namespace: &str,
        id: &str,
        handle: &JsValue,
        deleting: bool,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    async fn sink_claim(sink: &JsValue) -> Result<JsValue, JsValue>;
    fn sink_release_unpublished_name(sink: &JsValue);
    #[wasm_bindgen(catch)]
    async fn sink_occupied(sink: &JsValue) -> Result<JsValue, JsValue>;
    fn sink_revision() -> f64;
    fn sink_handle(sink: &JsValue) -> JsValue;
    #[wasm_bindgen(catch)]
    async fn sink_write(
        sink: &JsValue,
        offset: f64,
        bytes: &js_sys::Uint8Array,
        limit: u32,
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
            if length > STORAGE_CHUNK_BYTES {
                return Err(FileError::SourceFailed);
            }
            let bytes = file_slice(
                &self.0,
                offset as f64,
                length as u32,
                STORAGE_CHUNK_BYTES as u32,
            )
            .await
            .map_err(|_| FileError::SourceFailed)?;
            Ok(js_sys::Uint8Array::from(bytes).to_vec())
        })
    }
}

impl FileUpload for BrowserSource {
    fn transfer<'a>(
        &'a mut self,
        mut stream: file_transfer::FileStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError> {
        Box::pin(
            async move { file_transfer::transfer_file(&mut stream, offer, self, progress).await },
        )
    }
}

async fn staging_hash(
    sink: &JsValue,
    offset: u64,
    prefix: &str,
    allow_tail: bool,
) -> Result<Sha256, FileError> {
    let saved = sink_snapshot(sink)
        .await
        .map_err(|_| FileError::SaveFailed)?;
    if saved.is_null() {
        return Err(FileError::UnknownTask);
    }
    let metadata: Metadata =
        serde_json::from_str(&file_metadata(&saved).map_err(|_| FileError::SaveFailed)?)
            .map_err(|_| FileError::SaveFailed)?;
    if metadata.size < offset || !allow_tail && metadata.size != offset {
        return Err(FileError::UnknownTask);
    }
    let hash = file_transfer::source_hash(&mut BrowserSource(saved), offset)
        .await
        .map_err(|_| FileError::SaveFailed)?;
    if hex::encode(hash.clone().finalize()) != prefix {
        return Err(FileError::UnknownTask);
    }
    Ok(hash)
}

async fn verify_staging(sink: &JsValue, checkpoint: &ReceiveCheckpoint) -> Result<(), FileError> {
    staging_hash(sink, checkpoint.offset, &checkpoint.prefix, true)
        .await
        .map(|_| ())
        .map_err(|_| FileError::SaveFailed)
}

struct BrowserSink {
    handle: Option<JsValue>,
    basename: String,
    published: Option<PathBuf>,
    task: String,
    location: String,
    journal: journal::Journal,
    work: Rc<FileWork>,
    retained: bool,
}
impl BrowserSink {
    fn new(service: &NetworkFiles, offer: &FileOffer, handle: JsValue, retained: bool) -> Self {
        Self {
            handle: Some(handle),
            basename: offer.name.clone(),
            published: None,
            task: offer.id.clone(),
            location: service.partial_path(&offer.id),
            journal: service.journal.clone(),
            work: service.work.clone(),
            retained,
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

    async fn restore_hash(
        &self,
        offset: u64,
        prefix: &str,
        allow_tail: bool,
    ) -> Result<Sha256, FileError> {
        let sink = self.handle.as_ref().ok_or(FileError::UnknownTask)?;
        let hash = staging_hash(sink, offset, prefix, allow_tail).await?;
        sink_resume(sink, offset as f64)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        Ok(hash)
    }

    async fn publish(
        &mut self,
        checkpoint: Option<&ReceiveCheckpoint>,
    ) -> Result<String, FileError> {
        let sink = self.handle.as_ref().ok_or(FileError::SaveFailed)?;
        let basename = self.basename.clone();
        let mut occupied = BTreeSet::new();
        let mut revision = sink_revision();
        let mut names =
            file_transfer::saved_names_from(&basename, MAX_BASENAME, NameUnits::Bytes, 1);
        let mut probes = 0;
        loop {
            if revision != sink_revision() {
                revision = sink_revision();
                occupied.clear();
                probes = 0;
                names =
                    file_transfer::saved_names_from(&basename, MAX_BASENAME, NameUnits::Bytes, 1);
            }
            if probes == 8 {
                probes += 1;
                let entries = sink_occupied(sink)
                    .await
                    .map_err(|_| FileError::SaveFailed)?;
                occupied.extend(
                    js_sys::Array::from(&entries)
                        .iter()
                        .filter_map(|s| s.as_string()),
                );
                continue;
            }
            let Some(name) = names.next() else {
                return Err(FileError::SaveFailed);
            };
            if occupied.contains(&name) {
                continue;
            }
            probes += 1;
            if let Some(checkpoint) = checkpoint {
                if !sink_reserve(sink, &name)
                    .await
                    .map_err(|_| FileError::SaveFailed)?
                {
                    continue;
                }
                self.journal
                    .write(
                        journal::Record::Publishing {
                            checkpoint: checkpoint.clone(),
                            location: self.location.clone(),
                            receipt: checkpoint.receipt(name.clone()),
                            destination: name.clone(),
                        },
                        &sink_handle(sink),
                    )
                    .await?;
            }
            if sink_save(sink, &name)
                .await
                .map_err(|_| FileError::SaveFailed)?
            {
                self.finish_save(&name);
                return Ok(name);
            }
        }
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
            self.work.spawn(async move {
                if retained {
                    let _ = sink_release(&sink).await;
                } else {
                    let _ = sink_abort(&sink).await;
                }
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
                STORAGE_CHUNK_BYTES as u32,
            )
            .await
            .map_err(|_| FileError::SaveFailed)
        })
    }
    fn checkpoint(&mut self, offset: u64) -> FileFuture<'_, ()> {
        Box::pin(async move {
            sink_checkpoint(
                self.handle.as_ref().ok_or(FileError::SaveFailed)?,
                offset as f64,
            )
            .await
            .map_err(|_| FileError::SaveFailed)
        })
    }
    fn resume<'a>(&'a mut self, offset: u64, prefix: &'a str) -> FileFuture<'a, ()> {
        Box::pin(async move { self.restore_hash(offset, prefix, false).await.map(|_| ()) })
    }
    fn persist<'a>(&'a mut self, checkpoint: &'a ReceiveCheckpoint) -> FileFuture<'a, ()> {
        Box::pin(async move {
            let sink = self.handle.as_ref().ok_or(FileError::SaveFailed)?;
            sink_persist(sink, checkpoint.offset as f64)
                .await
                .map_err(|_| FileError::SaveFailed)?;
            // An IndexedDB transaction continues if this Rust future is
            // cancelled. Its task must be eligible for explicit cleanup.
            self.retained = true;
            self.journal
                .write(
                    journal::Record::Receive {
                        checkpoint: checkpoint.clone(),
                        location: self.location.clone(),
                    },
                    &sink_handle(sink),
                )
                .await?;
            Ok(())
        })
    }
    fn persist_receipt<'a>(
        &'a mut self,
        checkpoint: &'a ReceiveCheckpoint,
        receipt: &'a FileReceipt,
    ) -> FileFuture<'a, ()> {
        Box::pin(async move {
            self.journal
                .write(
                    journal::Record::Saved {
                        identity: checkpoint.identity.clone(),
                        receipt: receipt.clone(),
                        location: receipt.saved_name.clone(),
                    },
                    &JsValue::NULL,
                )
                .await
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(self.publish(None))
    }
    fn save_checkpoint<'a>(
        &'a mut self,
        checkpoint: &'a ReceiveCheckpoint,
    ) -> FileFuture<'a, String> {
        Box::pin(self.publish(Some(checkpoint)))
    }
    fn saved_during_close(&mut self) -> FileFuture<'_, Option<String>> {
        Box::pin(async move {
            let Some(sink) = &self.handle else {
                return Ok(None);
            };
            let saved = sink_saved_during_close(sink)
                .await
                .map_err(|_| FileError::SaveFailed)?
                .as_string();
            if let Some(name) = &saved {
                self.finish_save(name);
            }
            Ok(saved)
        })
    }
    fn publication_committed(&self) -> bool {
        self.published.is_some()
    }
    fn release_unpublished_name(&mut self) {
        if let Some(sink) = &self.handle {
            sink_release_unpublished_name(sink);
        }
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

/// Stable endpoint registration. Only dispatchers look up the current scope;
/// an operation keeps the same Rc through every await, including settlement.
pub(super) struct BrowserFiles {
    active: RefCell<Rc<NetworkFiles>>,
    cancel: tokio_util::sync::CancellationToken,
    work: Rc<FileWork>,
}

pub(super) struct PreparedSwitch<'a> {
    files: &'a BrowserFiles,
    next: Rc<NetworkFiles>,
}

impl PreparedSwitch<'_> {
    pub(super) fn publish(self) {
        let previous = self.files.active.replace(self.next);
        previous.retire();
    }
}

pub(super) struct NetworkFiles {
    enabled: Cell<bool>,
    gate: BrowserGate,
    namespace: String,
    partials: RefCell<BTreeMap<String, Partial>>,
    cleared: RefCell<BTreeMap<(String, String), file_transfer::TaskIdentity>>,
    paused_sends: RefCell<BTreeMap<String, RetainedSend>>,
    channel_budget: Arc<ChannelContext>,
    channels: Arc<FileChannels<Connection>>,
    tasks: FileTasks,
    unrestored: BTreeSet<String>,
    cancel: tokio_util::sync::CancellationToken,
    work: Rc<FileWork>,
    connections: RefCell<Vec<Connection>>,
    generation: Cell<u64>,
    journal: journal::Journal,
}

pub(super) struct FileOwner(pub Rc<BrowserFiles>);
impl Drop for FileOwner {
    fn drop(&mut self) {
        self.0.stop();
    }
}

// One lease-wide join barrier covers the dispatchers and all scopes still
// draining. It owns no task state and cannot route work to another network.
#[derive(Default)]
struct FileWork {
    running: Cell<usize>,
    joined: Notify,
}

struct Running(Rc<FileWork>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get() - 1);
        self.0.joined.notify_waiters();
    }
}

impl FileWork {
    fn track(self: &Rc<Self>) -> Running {
        self.running.set(self.running.get() + 1);
        Running(self.clone())
    }

    fn spawn(self: &Rc<Self>, work: impl Future<Output = ()> + 'static) {
        let owner = self.track();
        wasm_bindgen_futures::spawn_local(async move {
            work.await;
            drop(owner);
        });
    }
}

impl BrowserFiles {
    pub(super) fn current(&self) -> Rc<NetworkFiles> {
        self.active.borrow().clone()
    }

    pub(super) fn enforce_access(&self) {
        self.current().enforce_access();
    }

    pub(super) fn receive_member(
        &self,
        connection: Connection,
        stream: ChannelStream,
        origin: ChannelOrigin,
    ) {
        self.current().receive_member(connection, stream, origin);
    }

    pub(super) async fn prepare_switch(
        &self,
        network: Hash,
    ) -> Result<PreparedSwitch<'_>, JsValue> {
        let current = self.current();
        let next = NetworkFiles::new(
            current.gate.clone(),
            current.namespace.clone(),
            current.channel_budget.clone(),
            self.cancel.child_token(),
            self.work.clone(),
            current.journal.for_network(&current.namespace, network),
        )
        .open()
        .await?;
        Ok(PreparedSwitch { files: self, next })
    }

    fn stop(&self) {
        self.cancel.cancel();
        self.current().stop(FileError::Interrupted);
    }

    pub async fn close(&self) {
        self.stop();
        while self.work.running.get() != 0 {
            self.work.joined.notified().await;
        }
    }

    pub async fn start(
        endpoint: RestrictedEndpoint,
        gate: BrowserGate,
        incoming: Rc<incoming::IncomingDispatcher>,
        budget: Duration,
        channel_budget: Arc<ChannelContext>,
        lease: u32,
        network: Option<Hash>,
    ) -> Result<Rc<Self>, JsValue> {
        let namespace = endpoint.id().to_string();
        let cancel = incoming.service_stop_token();
        let work = Rc::new(FileWork::default());
        let journal = journal::Journal::new(lease, &namespace, network);
        let active = NetworkFiles::new(
            gate.clone(),
            namespace,
            channel_budget,
            cancel.child_token(),
            work.clone(),
            journal,
        )
        .open()
        .await?;
        let service = Rc::new(Self {
            active: RefCell::new(active),
            cancel,
            work,
        });
        for _ in 0..ACTIVE_TASKS {
            let files = service.clone();
            let endpoint = endpoint.clone();
            let gate = gate.clone();
            let incoming = incoming.clone();
            service.work.spawn(async move {
                loop {
                    let Ok((accepting, deadline)) = incoming
                        .receive_service(file_transfer::FILE_ALPN, budget, &files.cancel)
                        .await
                    else {
                        break;
                    };
                    let service = files.current();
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
                    let work = async {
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
                    let result = futures_util::select_biased! {
                        _ = stopped => continue,
                        result = work => result,
                    };
                    let Ok(connection) = result else { continue };
                    let _connection = RequestConnection(Some(connection.clone()));
                    service.connections.borrow_mut().push(connection.clone());
                    service.receive(connection.clone()).await;
                    service
                        .connections
                        .borrow_mut()
                        .retain(|item| !item.same_flow(&connection));
                }
            });
        }
        let files = service.clone();
        service.work.spawn(async move {
            while !files.cancel.is_cancelled() {
                let scope = files.current();
                let revision = scope.tasks.revision();
                let next = scope
                    .tasks
                    .interrupted_deadlines()
                    .into_iter()
                    .filter(|(id, _)| scope.partials.borrow().contains_key(id))
                    .min_by_key(|(_, at)| *at);
                let wait = async {
                    match next {
                        Some((id, at)) => {
                            n0_future::time::sleep(
                                at.saturating_duration_since(n0_future::time::Instant::now()),
                            )
                            .await;
                            id
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = files.cancel.cancelled() => break,
                    _ = scope.cancel.cancelled() => continue,
                    id = wait => scope.expire(&id).await,
                    _ = scope.tasks.changed_since(revision) => continue,
                }
            }
        });
        Ok(service)
    }

    pub(super) fn start_reconciling(self: &Rc<Self>, dialer: ServiceDialer, budget: Duration) {
        let files = self.clone();
        self.work.spawn(async move {
            use futures_util::{StreamExt, stream};
            use n0_future::time::{Instant, sleep};
            use std::ops::Bound::{Excluded, Unbounded};

            let mut changes = files.current().gate.subscribe();
            let mut delay = 10;
            let mut due = Instant::now() + Duration::from_secs(delay);
            loop {
                let service = files.current();
                let revision = service.tasks.revision();
                let paused = service.tasks.paused_receives();
                let empty = paused.is_empty() && service.cleared.borrow().is_empty();
                tokio::select! {
                    biased;
                    _ = files.cancel.cancelled() => break,
                    _ = service.cancel.cancelled() => {
                        delay = 10;
                        due = Instant::now() + Duration::from_secs(delay);
                        continue;
                    }
                    result = changes.changed() => {
                        if result.is_err() { break; }
                        delay = 10;
                        due = Instant::now();
                        continue;
                    }
                    _ = sleep(due.saturating_duration_since(Instant::now())), if !empty => (),
                    _ = service.tasks.changed_since(revision) => {
                        due = due.min(Instant::now() + Duration::from_secs(10));
                        continue;
                    }
                }
                // Clone at most one page of retained tombstones. Never hold
                // the index borrow over transport or journal operations.
                let mut after: Option<(String, String)> = None;
                let cleared = std::iter::from_fn(|| {
                    let entries = service.cleared.borrow();
                    let start = after.take().map_or(Unbounded, Excluded);
                    let (key, identity) = entries.range((start, Unbounded)).next()?;
                    after = Some(key.clone());
                    Some((identity.clone(), true))
                })
                .fuse();
                let tasks = paused.into_iter().map(|task| (task, false)).chain(cleared);
                let work =
                    stream::iter(tasks).for_each_concurrent(ACTIVE_TASKS, |(original, cleared)| {
                        let service = service.clone();
                        let dialer = dialer.clone();
                        async move {
                            if service.cancel.is_cancelled() {
                                return;
                            }
                            let Ok(target) = original.peer.parse() else {
                                return;
                            };
                            let Ok(saved) = service.gate.service_snapshot() else {
                                return;
                            };
                            let Ok(address) = saved.service_address_for(target) else {
                                return;
                            };
                            let released = file_transfer::sender_released(
                                &original,
                                budget.min(Duration::from_secs(8)),
                                |deadline| {
                                    service.open_file_for(
                                        dialer,
                                        address,
                                        deadline,
                                        service.cancel.clone(),
                                        Purpose::CheckSender,
                                        FileScope::Original(original.guest_grant),
                                    )
                                },
                            );
                            file_transfer::reconcile_retained_receive(
                                || service.retained_receive_access(target, original.guest_grant),
                                service
                                    .cancel
                                    .run_until_cancelled(released)
                                    .map(|reply| reply == Some(true)),
                                (!cleared).then_some(
                                    service.clear_receive(&original.offer.id, Some(&original)),
                                ),
                                service.forget_cleared(&original),
                            )
                            .await;
                        }
                    });
                work.await;
                delay = (delay * 2).min(300);
                due = Instant::now() + Duration::from_secs(delay);
            }
        });
    }
}

impl NetworkFiles {
    pub(super) fn enabled(&self) -> bool {
        self.enabled.get()
    }

    pub(super) fn retired(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn new(
        gate: BrowserGate,
        namespace: String,
        channel_budget: Arc<ChannelContext>,
        cancel: tokio_util::sync::CancellationToken,
        work: Rc<FileWork>,
        journal: journal::Journal,
    ) -> Self {
        Self {
            enabled: Cell::new(false),
            gate,
            namespace,
            partials: RefCell::default(),
            cleared: RefCell::default(),
            paused_sends: RefCell::default(),
            channel_budget,
            channels: Default::default(),
            tasks: FileTasks::default(),
            unrestored: BTreeSet::new(),
            cancel,
            work,
            connections: RefCell::default(),
            generation: Cell::new(0),
            journal,
        }
    }

    async fn open(mut self) -> Result<Rc<Self>, JsValue> {
        let (records, quarantined) = self.journal.records().await?;
        self.tasks = FileTasks::with_quarantined_sends(quarantined);
        self.restore(records).await;
        Ok(Rc::new(self))
    }

    async fn restore(&mut self, records: Vec<(journal::Record, JsValue)>) {
        let namespace = &self.namespace;
        let journal = &self.journal;
        let tasks = &self.tasks;
        let cleared = self.cleared.get_mut();
        let paused_sends = self.paused_sends.get_mut();
        for (record, handle) in records {
            let id = record.identity().offer.id.clone();
            let recovered = async {
                let record = match journal.reconcile(namespace, &record, &handle, false).await {
                    Ok(record) => record,
                    Err(reason) => {
                        // FileTasks has no Publishing state. Expose a retryable
                        // error without advertising a usable path or a receipt.
                        let pending = match record {
                            journal::Record::Publishing {
                                checkpoint,
                                location,
                                ..
                            } => journal::Record::Receive {
                                checkpoint,
                                location,
                            },
                            other => other,
                        };
                        tasks.restore(&pending, None, false).map_err(error)?;
                        tasks.update(&id, |status| status.error = Some(reason));
                        return Ok(());
                    }
                };
                match &record {
                    journal::Record::Sent(sent) => {
                        tasks.restore(&record, None, false).map_err(error)?;
                        let settlement = journal::Settlement {
                            journal,
                            handle: &handle,
                        };
                        if let Err(error) = settlement.prune(sent).await {
                            settlement.diagnostic(&id, "prune checkpoint", error);
                        }
                    }
                    journal::Record::Send { checkpoint, .. } => {
                        let identity = &checkpoint.identity;
                        let peer = identity.peer.parse().map_err(error)?;
                        tasks
                            .restore(&record, None, handle.is_null())
                            .map_err(error)?;
                        if checkpoint.restart_required {
                            return Ok(());
                        }
                        paused_sends.insert(
                            id.clone(),
                            RetainedSend {
                                address: EndpointAddr::new(peer),
                                offer: identity.offer.clone(),
                                source: None,
                                handle,
                                commit_possible: checkpoint.commit_possible,
                            },
                        );
                    }
                    journal::Record::Receive { location, .. } => {
                        tasks
                            .restore(&record, Some(PathBuf::from(location)), false)
                            .map_err(error)?;
                    }
                    journal::Record::Saved {
                        receipt, location, ..
                    } => {
                        if receipt.saved_name != *location {
                            return Err(error(FileError::SaveFailed));
                        }
                        tasks
                            .restore(&record, Some(PathBuf::from(location)), false)
                            .map_err(error)?;
                    }
                    journal::Record::Cleared {
                        identity,
                        staging: None,
                    } => {
                        cleared.insert((identity.peer.clone(), id.clone()), identity.clone());
                    }
                    journal::Record::Publishing { .. } | journal::Record::Cleared { .. } => {
                        return Err(error(FileError::SaveFailed));
                    }
                }
                Ok::<_, JsValue>(())
            }
            .await;
            if recovered.is_err() {
                self.unrestored.insert(id.clone());
                journal::log_quarantined(&id, "could not restore journal record or its local file");
            }
        }
    }

    fn retains_send(&self, id: &str, peer: &str, grant: Option<Hash>) -> Option<bool> {
        if self.unrestored.contains(id) {
            return None;
        }
        self.tasks.retains_send(id, peer, grant)
    }

    async fn abandon(self: &Rc<Self>, id: &str) -> Result<(), FileError> {
        let _running = self.work.track();
        let removal = self.tasks.begin_removal(id, None, false)?;
        self.journal.remove(id).await?;
        self.paused_sends.borrow_mut().remove(id);
        removal.finish();
        Ok(())
    }

    async fn clear_receive(
        self: &Rc<Self>,
        id: &str,
        original: Option<&file_transfer::TaskIdentity>,
    ) -> Result<(), FileError> {
        let _running = self.work.track();
        let removal = self.tasks.begin_receive_removal(id, original)?;
        match self.reconcile_paused(id, true).await? {
            journal::Record::Cleared {
                identity,
                staging: None,
            } => {
                self.cleared
                    .borrow_mut()
                    .insert((identity.peer.clone(), id.to_owned()), identity);
                self.partials.borrow_mut().remove(id);
                removal.finish();
                Ok(())
            }
            // A verified publication is complete, not a removable partial.
            _ => Err(FileError::UnknownTask),
        }
    }

    async fn reconcile_paused(&self, id: &str, clear: bool) -> Result<journal::Record, FileError> {
        let result = async {
            let (record, handle) = self
                .journal
                .record(id)
                .await?
                .ok_or(FileError::UnknownTask)?;
            self.journal
                .reconcile(&self.namespace, &record, &handle, clear)
                .await
        }
        .await;
        self.tasks.update(id, |status| match &result {
            Ok(journal::Record::Saved {
                receipt, location, ..
            }) => {
                status.state = file_transfer::FileState::Complete;
                status.bytes = receipt.size;
                status.receipt = Some(receipt.clone());
                status.local_path = Some(PathBuf::from(location));
                status.error = None;
            }
            Ok(journal::Record::Receive { location, .. }) => {
                status.local_path = Some(PathBuf::from(location));
                status.error = None;
            }
            Err(reason) => status.error = Some(*reason),
            _ => {}
        });
        result
    }

    async fn forget_cleared(&self, original: &file_transfer::TaskIdentity) {
        let id = &original.offer.id;
        let key = (original.peer.clone(), id.clone());
        if self.cleared.borrow().get(&key) != Some(original) {
            return;
        }
        if self.journal.forget_cleared(id).await.is_ok()
            && self.cleared.borrow().get(&key) == Some(original)
        {
            self.cleared.borrow_mut().remove(&key);
        }
    }

    fn partial_path(&self, id: &str) -> String {
        opfs_partial_path(&self.namespace, id)
    }

    async fn expire(&self, id: &str) {
        let partial = self.partials.borrow().get(id).cloned();
        if let Some(partial) = partial {
            let mut file = partial.lock().await;
            if self.tasks.expired(id)
                && self
                    .partials
                    .borrow()
                    .get(id)
                    .is_some_and(|p| Rc::ptr_eq(p, &partial))
            {
                file_transfer::discard_partial(&mut *file, &self.tasks, FileError::Interrupted)
                    .await;
                self.partials.borrow_mut().remove(id);
            }
        }
    }

    fn request_cancel(self: &Rc<Self>, id: &str) -> Result<bool, FileError> {
        self.stop_task(id, FileError::Cancelled)
    }

    fn stop_task(self: &Rc<Self>, id: &str, reason: FileError) -> Result<bool, FileError> {
        let action = self.tasks.stop_for_host(id, reason)?;
        if action == file_transfer::FileStop::DiscardPartial {
            let service = self.clone();
            let id = id.to_owned();
            self.work.spawn(async move {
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
        Ok(action != file_transfer::FileStop::Unchanged)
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
        self.expire(&offer.id).await;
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
            let Some((journal::Record::Receive { checkpoint, .. }, handle)) =
                self.journal.record(&offer.id).await?
            else {
                return Err(FileError::UnknownTask);
            };
            if checkpoint.identity.offer != *offer || checkpoint.identity.peer != peer {
                return Err(FileError::Rejected);
            }
            let handle = sink_reopen(&self.namespace, &offer.id, &handle, false)
                .await
                .map_err(|_| FileError::SaveFailed)?;
            if handle.is_null() {
                return Err(FileError::UnknownTask);
            }
            let sink = BrowserSink::new(self, offer, handle, true);
            let hash = sink
                .restore_hash(checkpoint.offset, &checkpoint.prefix, true)
                .await?;
            if cancel.is_cancelled() || generation != self.generation.get() {
                return Err(if cancel.is_cancelled() {
                    self.tasks.stop_reason(&offer.id)
                } else {
                    FileError::ServiceDisabled
                });
            }
            let partial = Rc::new(tokio::sync::Mutex::new(PartialFile::reopen(
                checkpoint,
                Vec::new(),
                sink,
                hash,
            )));
            self.partials
                .borrow_mut()
                .insert(offer.id.clone(), partial.clone());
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
                    if cancel.is_cancelled() {
                        self.tasks.stop_reason(&offer.id)
                    } else {
                        FileError::ServiceDisabled
                    },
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

    async fn receive(self: &Rc<Self>, connection: Connection) {
        let peer = connection.remote_id();
        let guest = self.gate.service_snapshot().is_ok_and(|saved| {
            saved.guest.is_some() || saved.guest_pair(peer, file_transfer::FILE_ALPN)
        });
        if !guest {
            connection.close(
                file_transfer::stop_code(FileError::Rejected).into(),
                b"member files require a paired channel",
            );
            return;
        }
        let _permit = match self.channels.admit_scoped() {
            Ok(permit) => permit,
            Err(reason) => return stop_receive_transport(&connection, reason),
        };
        if let Ok(mut stream) = connection.stream(false).await {
            match file_transfer::accept_guest_files(
                &mut stream,
                self.local_file_invitation(),
                |grant| self.permits_guest_files(peer, grant),
            )
            .await
            {
                Ok(grant) => {
                    self.receive_operation(
                        peer.to_string(),
                        FileFlow::Scoped(connection),
                        file_transfer::FileStream::from_data(stream),
                        Some(grant),
                    )
                    .await
                }
                Err(reason) => stop_receive_transport(&connection, reason),
            }
        }
    }

    fn receive_member(
        self: &Rc<Self>,
        connection: Connection,
        stream: ChannelStream,
        origin: ChannelOrigin,
    ) {
        // A registered storage owner may still need a replacement carrier.
        // FileChannels accounts for openings and new work after classification.
        self.connections.borrow_mut().push(connection.clone());
        let service = self.clone();
        self.work.spawn(async move {
            let peer = connection.remote_id();
            if !service.cancel.is_cancelled()
                && connection
                    .track(&service.gate, file_transfer::FILE_ALPN)
                    .is_ok()
            {
                service
                    .channels
                    .serve(
                        peer,
                        origin,
                        connection.clone(),
                        stream,
                        service.channel_budget.clone(),
                        |purpose, resume| service.authorize_file_request(peer, purpose, resume),
                        async |purpose, flow, stream| match purpose {
                            Purpose::Transfer => {
                                service
                                    .receive_operation(peer.to_string(), flow, stream, None)
                                    .await
                            }
                            Purpose::CheckSender => {
                                file_transfer::answer_sender(stream, |task, grant| {
                                    service.authorize_file_request(peer, purpose, false).ok()?;
                                    if grant.is_some() {
                                        return None;
                                    }
                                    service.retains_send(task, &peer.to_string(), None)
                                })
                                .await
                            }
                        },
                    )
                    .await;
            }
            service
                .connections
                .borrow_mut()
                .retain(|flow| !flow.same_flow(&connection));
        });
    }

    fn member_pair(&self, peer: iroh::EndpointId) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        self.gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
            .ok()
            .is_some_and(|access| {
                VerifyingKey::from_bytes(peer.as_bytes())
                    .is_ok_and(|peer| access.member(access.local) && access.member(peer))
            })
    }

    fn authorize_file_request(
        &self,
        peer: iroh::EndpointId,
        purpose: Purpose,
        resume: bool,
    ) -> Result<(), FileError> {
        match purpose {
            Purpose::Transfer if !self.enabled.get() && !resume => Err(FileError::ServiceDisabled),
            Purpose::Transfer if self.permits(peer, true) => Ok(()),
            Purpose::CheckSender if self.member_pair(peer) && self.permits(peer, false) => Ok(()),
            _ => Err(FileError::Rejected),
        }
    }

    fn permits(&self, peer: iroh::EndpointId, receive: bool) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        self.gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
            .ok()
            .is_some_and(|access| {
                VerifyingKey::from_bytes(peer.as_bytes())
                    .ok()
                    .is_some_and(|peer| {
                        if receive {
                            access.can_receive(peer)
                        } else {
                            access.can_send(peer)
                        }
                    })
            })
    }

    fn retained_receive_access(&self, peer: iroh::EndpointId, guest_grant: Option<Hash>) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        self.gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
            .ok()
            .is_some_and(|access| {
                VerifyingKey::from_bytes(peer.as_bytes()).is_ok_and(|peer| {
                    access.can_receive(peer)
                        && match guest_grant {
                            Some(grant) => access.permits_file_guest(peer, grant),
                            None => access.member(access.local) && access.member(peer),
                        }
                })
            })
    }

    fn local_file_invitation(&self) -> Option<Hash> {
        Some(self.gate.service_snapshot().ok()?.guest.as_ref()?.id())
    }

    fn permits_guest_files(&self, peer: iroh::EndpointId, grant: Hash) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        self.gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
            .is_ok_and(|access| {
                VerifyingKey::from_bytes(peer.as_bytes())
                    .is_ok_and(|peer| access.permits_file_guest(peer, grant))
            })
    }

    async fn follow_up_cleanup(
        &self,
        offer: &FileOffer,
        peer: &str,
        guest_grant: Option<Hash>,
    ) -> file_transfer::ReceiveCleanup {
        use file_transfer::ReceiveCleanup;
        let id = &offer.id;
        match self.journal.record(id).await {
            Ok(Some((record, _)))
                if record.identity().offer == *offer
                    && record.identity().peer == peer
                    && record.identity().guest_grant == guest_grant =>
            {
                match record {
                    journal::Record::Saved {
                        identity, receipt, ..
                    } => ReceiveCleanup::Saved { identity, receipt },
                    journal::Record::Cleared { staging: None, .. } => ReceiveCleanup::Cleared,
                    journal::Record::Cleared { .. } => ReceiveCleanup::Clearing,
                    journal::Record::Publishing { .. } | journal::Record::Receive { .. }
                        if self
                            .tasks
                            .status_for(id)
                            .is_some_and(|task| task.state == file_transfer::FileState::Paused) =>
                    {
                        // Reserve against user/automatic removal while repairing
                        // a prior publication. The sender must not resume or see
                        // a receipt until that transaction commits.
                        let Ok(_owner) = self
                            .tasks
                            .begin_receive_removal(id, Some(record.identity()))
                        else {
                            return ReceiveCleanup::Clearing;
                        };
                        match self.reconcile_paused(id, false).await {
                            Ok(journal::Record::Receive { .. }) => ReceiveCleanup::Untracked,
                            Ok(journal::Record::Saved {
                                identity, receipt, ..
                            }) => ReceiveCleanup::Saved { identity, receipt },
                            _ => ReceiveCleanup::Clearing,
                        }
                    }
                    journal::Record::Publishing { .. } => ReceiveCleanup::Publishing,
                    _ => ReceiveCleanup::Untracked,
                }
            }
            Err(_) => ReceiveCleanup::Clearing,
            _ => ReceiveCleanup::Untracked,
        }
    }

    async fn receive_operation(
        self: &Rc<Self>,
        peer: String,
        connection: FileFlow<Connection>,
        mut stream: file_transfer::FileStream,
        guest_grant: Option<Hash>,
    ) {
        let request = match stream.read_control::<FileRequest>().await {
            Ok(request) => request,
            Err(_) => return,
        };
        let Some(request) = request
            .transfer_or_check_sender(&mut stream, |task, grant| {
                if grant != guest_grant
                    || !grant.is_some_and(|grant| {
                        peer.parse().is_ok_and(|id| {
                            self.permits(id, false) && self.permits_guest_files(id, grant)
                        })
                    })
                {
                    return None;
                }
                self.retains_send(task, &peer, guest_grant)
            })
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let Some(request) = request
            .transfer_or_answer(
                &mut stream,
                &self.tasks,
                &peer,
                guest_grant,
                || {
                    if !self.enabled.get() {
                        Err(FileError::ServiceDisabled)
                    } else if peer
                        .parse()
                        .is_ok_and(|id| self.retained_receive_access(id, guest_grant))
                    {
                        Ok(())
                    } else {
                        Err(FileError::Rejected)
                    }
                },
                |offer| self.follow_up_cleanup(offer, &peer, guest_grant),
            )
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let offer = request.offer;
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
        let reservation = match request
            .begin_preparation(&self.tasks, &peer, needs_approval, &connection, |reason| {
                self.reject_receive(offer, &peer, reason)
            })
            .await
        {
            Ok(reservation) => reservation,
            Err(reply) => {
                let _ = stream.write_control(&reply).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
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
        let result = file_transfer::run_receive(
            &mut stream,
            &mut partial,
            &self.tasks,
            &connection,
            request.retained_only(),
        )
        .await;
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
        self.channels
            .stop_receivers(FileError::ServiceDisabled, |_, purpose| {
                purpose == Purpose::Transfer
            });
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
                && self
                    .tasks
                    .status_for(&id)
                    .is_some_and(|task| task.state == file_transfer::FileState::Paused)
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

    fn stop(&self, reason: FileError) {
        self.cancel.cancel();
        self.enabled.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.tasks.stop_all(false, reason);
        self.channels.stop_receivers(reason, |_, _| true);
        for connection in self.connections.borrow().iter() {
            stop_receive_transport(connection, reason);
        }
    }

    fn retire(self: &Rc<Self>) {
        self.stop(FileError::AccessRevoked);
        if self.partials.borrow().is_empty() {
            return;
        }
        let partials = std::mem::take(&mut *self.partials.borrow_mut());
        let files = self.clone();
        self.work.spawn(async move {
            for partial in partials.into_values() {
                file_transfer::discard_partial(
                    &mut *partial.lock().await,
                    &files.tasks,
                    FileError::AccessRevoked,
                )
                .await;
            }
        });
    }

    pub(super) fn enforce_access(self: &Rc<Self>) {
        if self.retired() {
            return;
        }
        let Ok(access) = self
            .gate
            .service_snapshot()
            .and_then(|saved| saved.service_access())
        else {
            return;
        };
        self.channels
            .stop_receivers(FileError::AccessRevoked, |peer, purpose| {
                !self.permits(peer, purpose == Purpose::Transfer)
            });
        for connection in self.connections.borrow().iter() {
            if !VerifyingKey::from_bytes(connection.remote_id().as_bytes())
                .ok()
                .is_some_and(|peer| access.can_receive(peer))
            {
                stop_receive_transport(connection, FileError::AccessRevoked);
            }
        }
        for (id, direction, peer, grant) in self.tasks.active_tasks() {
            if !peer.parse().ok().is_some_and(|peer| {
                let allowed = if direction == "receive" {
                    access.can_receive(peer)
                } else {
                    access.can_send(peer)
                };
                allowed && grant.is_none_or(|grant| access.permits_file_guest(peer, grant))
            }) {
                let _ = self.stop_task(&id, FileError::AccessRevoked);
            }
        }
    }
}

fn opfs_partial_path(namespace: &str, id: &str) -> String {
    format!("miocube-file-partials-{namespace}/.partial-{id}")
}

async fn verified_publication(namespace: &str, receipt: &FileReceipt) -> Result<bool, FileError> {
    let file = published_file(namespace, &receipt.saved_name)
        .await
        .map_err(|_| FileError::SaveFailed)?;
    if file.is_null() {
        return Ok(false);
    }
    let metadata: Metadata =
        serde_json::from_str(&file_metadata(&file).map_err(|_| FileError::SaveFailed)?)
            .map_err(|_| FileError::SaveFailed)?;
    Ok(metadata.size == receipt.size
        && file_transfer::source_digest(&mut BrowserSource(file), receipt.size)
            .await
            .map_err(|_| FileError::SaveFailed)?
            == receipt.sha256)
}

fn stop_receive_transport(connection: &Connection, reason: FileError) {
    let code = file_transfer::stop_code(reason);
    let code = if connection.is_member() {
        channel::member_stop_code(code)
    } else {
        code
    };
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
        let files = self.files.current();
        self.refresh_service_snapshot().await?;
        if !matches!(self.saved.stage(), "Complete" | "GuestActive") || files.enabled.get() {
            return Err(rejected());
        }
        let generation = files.generation.get();
        self.check_store().await?;
        files_enable(&files.namespace).await?;
        if files.cancel.is_cancelled()
            || files.enabled.get()
            || generation != files.generation.get()
        {
            return Err(rejected());
        }
        self.gate
            .update_saved(|saved| {
                if generation != files.generation.get() {
                    return Err(rejected());
                }
                *saved = saved.declare_files(true)?;
                Ok(())
            })
            .await?;
        files.generation.set(files.generation.get().wrapping_add(1));
        if files.cancel.is_cancelled() {
            return Err(rejected());
        }
        files.enabled.set(true);
        Ok(())
    }
    pub async fn disable_files(&mut self) -> Result<(), JsValue> {
        let files = self.files.current();
        files.disable().await;
        self.gate
            .update_saved(|saved| {
                if files.cancel.is_cancelled() {
                    return Err(rejected());
                }
                *saved = saved.declare_files(false)?;
                Ok(())
            })
            .await
    }
    pub fn file_revision(&self) -> u64 {
        self.files.current().tasks.revision()
    }

    pub fn observe_files(&self, after: u64) -> js_sys::Promise {
        let files = self.files.current();
        wasm_bindgen_futures::future_to_promise(async move {
            tokio::select! {
                _ = files.cancel.cancelled() => (),
                _ = files.tasks.changed_since(after) => (),
            }
            Ok(JsValue::UNDEFINED)
        })
    }

    pub fn file_status(&self) -> String {
        let files = self.files.current();
        let tasks: Vec<_> = files
            .tasks
            .status()
            .into_iter()
            .map(|task| {
                let mut row = serde_json::json!(task);
                row["retained_actions"] = serde_json::json!(files.tasks.retained_actions(&task.id));
                row
            })
            .collect();
        serde_json::json!({"enabled":files.enabled.get(), "tasks":tasks,
            "chunk_bytes":CHUNK_BYTES,"active_limit":ACTIVE_TASKS,"history_limit":file_transfer::TASK_HISTORY}).to_string()
    }
    pub async fn abandon_file(&self, task: String) -> Result<(), JsValue> {
        let files = self.files.current();
        self.check_store().await?;
        files.abandon(&task).await.map_err(error)
    }
    pub async fn clear_file_partial(&self, task: String) -> Result<(), JsValue> {
        let files = self.files.current();
        self.check_store().await?;
        files.clear_receive(&task, None).await.map_err(error)
    }
    pub fn cancel_file(&self, task: String) -> Result<bool, JsValue> {
        self.files.current().request_cancel(&task).map_err(error)
    }
    pub fn disconnect_file(&self, task: String) -> Result<(), JsValue> {
        self.files.current().tasks.disconnect(&task).map_err(error)
    }
    pub fn approve_file(&self, task: String) -> Result<bool, JsValue> {
        self.files
            .current()
            .tasks
            .decide_file(&task, true)
            .map_err(error)
    }
    pub fn reject_file(&self, task: String) -> Result<bool, JsValue> {
        self.files
            .current()
            .tasks
            .decide_file(&task, false)
            .map_err(error)
    }
    /// Returns a real saved File handle; the host may export it through platform
    /// save UI. This does not allocate or serialize its complete contents.
    pub async fn received_file(&self, name: String) -> Result<JsValue, JsValue> {
        let files = self.files.current();
        self.check_store().await?;
        if !file_transfer::is_basename(&name) || name.len() > MAX_BASENAME {
            return Err(error(FileError::InvalidFile));
        }
        received_file(&files.namespace, &name).await
    }

    pub async fn send_file(&self, target: String, file: JsValue) -> Result<String, JsValue> {
        let files = self.files.current();
        self.check_store().await?;
        let target: iroh_base::EndpointId = target.parse().map_err(error)?;
        let saved = self.gate.service_snapshot()?;
        if !matches!(saved.stage(), "Complete" | "GuestActive") || !files.permits(target, false) {
            return Err(rejected());
        }
        let address = saved.service_address_for(target)?;
        let handle = source_handle(&file);
        let file = source_file(&file).await?;
        if files.cancel.is_cancelled() {
            return Err(rejected());
        }
        let metadata: Metadata = serde_json::from_str(&file_metadata(&file)?).map_err(error)?;
        let id = hex::encode(rand::random::<[u8; 16]>());
        let cancel = files
            .tasks
            .begin(FileTaskStatus::new(
                id.clone(),
                "send",
                target.to_string(),
                metadata.name.clone(),
                metadata.size,
            ))
            .map_err(error)?;
        let dialer = self.service_dialer();
        let service = files.clone();
        let budget = self.caller_budget;
        let task = id.clone();
        files.work.spawn(async move {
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
                Ok::<_, FileError>(RetainedSend {
                    address,
                    offer,
                    source: Some(source),
                    handle,
                    commit_possible: false,
                })
            };
            let prepared = tokio::select! { biased;
                _ = cancel.cancelled() => Err(service.tasks.stop_reason(&task)),
                prepared = work => prepared,
            };
            let result = match prepared {
                Ok(prepared) => {
                    service
                        .send_prepared(prepared, dialer, budget, cancel, false)
                        .await
                }
                Err(reason) => Err(reason),
            };
            service.tasks.finish(&task, &result);
        });
        Ok(id)
    }

    /// Continue the same file task. A replacement Blob is accepted only when
    /// its content matches the original selection.
    pub async fn continue_file(
        &self,
        task: String,
        replacement: Option<JsValue>,
    ) -> Result<(), JsValue> {
        self.start_retained_file(task, replacement, false).await
    }

    /// Get the original saved result without re-reading or uploading the source.
    pub async fn check_file_result(&self, task: String) -> Result<(), JsValue> {
        self.start_retained_file(task, None, true).await
    }
}

impl BrowserNetwork {
    async fn start_retained_file(
        &self,
        task: String,
        replacement: Option<JsValue>,
        check_only: bool,
    ) -> Result<(), JsValue> {
        let files = self.files.current();
        self.check_store().await?;
        let status = files
            .tasks
            .status_for(&task)
            .ok_or_else(|| error(FileError::UnknownTask))?;
        if status.error == Some(FileError::RestartRequired) {
            return Err(error(FileError::RestartRequired));
        }
        let target: iroh::EndpointId = status.peer.parse().map_err(error)?;
        if !files.permits(target, false) {
            return Err(error(FileError::AccessRevoked));
        }
        let address = self.gate.service_snapshot()?.service_address_for(target)?;
        let (mut retained, cancel) = {
            let mut paused = files.paused_sends.borrow_mut();
            if !paused.contains_key(&task) {
                return Err(error(FileError::UnknownTask));
            }
            let cancel = files.tasks.begin_resume(&task).map_err(error)?;
            (paused.remove(&task).expect("owned paused Blob"), cancel)
        };
        let dialer = self.service_dialer();
        let service = files.clone();
        let budget = self.caller_budget;
        files.work.spawn(async move {
            retained.address = address;
            {
                let outcome = service
                    .tasks
                    .check_saved_before_resume(
                        &retained.offer,
                        budget,
                        retained.commit_possible,
                        check_only,
                        &cancel,
                        |deadline| {
                            service.open_file_for(
                                dialer.clone(),
                                retained.address.clone(),
                                deadline,
                                cancel.clone(),
                                Purpose::Transfer,
                                service.tasks.send_scope(&task),
                            )
                        },
                    )
                    .await;
                let keep = match outcome {
                    file_transfer::ContinueFrom::Finish(result) => {
                        let result = service.settle_send(retained, true, result).await;
                        service.tasks.finish(&task, &result);
                        return;
                    }
                    file_transfer::ContinueFrom::Unconfirmed => Some(FileError::ResultUnconfirmed),
                    file_transfer::ContinueFrom::RestartRequired => {
                        drop(replacement);
                        let result = service
                            .settle_send(retained, true, Err(FileError::Paused))
                            .await;
                        service.tasks.finish(&task, &result);
                        return;
                    }
                    file_transfer::ContinueFrom::Partial => {
                        retained.commit_possible = false;
                        service.tasks.update(&task, |status| {
                            status.can_check_saved = false;
                            if retained.source.is_none() && retained.handle.is_null() {
                                status.error = Some(FileError::SourceFailed);
                            }
                        });
                        Some(FileError::Paused)
                    }
                    file_transfer::ContinueFrom::Resume => {
                        retained.commit_possible = false;
                        service.tasks.update(&task, |status| {
                            status.can_check_saved = false;
                            status.state = file_transfer::FileState::Preparing;
                        });
                        None
                    }
                };
                if let Some(reason) = keep {
                    service
                        .paused_sends
                        .borrow_mut()
                        .insert(task.clone(), retained);
                    service.tasks.finish(&task, &Err(reason));
                    return;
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
                    let file = source_file(&selection)
                        .await
                        .map_err(|_| FileError::SourceFailed)?;
                    let metadata: Metadata = serde_json::from_str(
                        &file_metadata(&file).map_err(|_| FileError::SourceFailed)?,
                    )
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
                Ok(()) => {
                    service
                        .send_prepared(retained, dialer, budget, cancel, true)
                        .await
                }
                Err(reason) if !cancel.is_cancelled() || service.cancel.is_cancelled() => {
                    service
                        .paused_sends
                        .borrow_mut()
                        .insert(task.clone(), retained);
                    service
                        .tasks
                        .update(&task, |status| status.error = Some(reason));
                    Err(FileError::Paused)
                }
                Err(reason) => service.journal.remove(&task).await.and(Err(reason)),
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

impl NetworkFiles {
    async fn send_prepared(
        self: &Rc<Self>,
        mut retained: RetainedSend,
        dialer: ServiceDialer,
        budget: Duration,
        cancel: tokio_util::sync::CancellationToken,
        resume: bool,
    ) -> Result<FileReceipt, FileError> {
        let id = retained.offer.id.clone();
        let journal = journal::Sending {
            journal: &self.journal,
            handle: &retained.handle,
            durable: Cell::new(resume),
            pending: RefCell::default(),
            commit_possible: Cell::new(retained.commit_possible),
        };
        let result = {
            let work = file_transfer::run_send(
                &self.tasks,
                &retained.offer,
                budget,
                resume,
                |deadline| {
                    self.open_file_for(
                        dialer.clone(),
                        retained.address.clone(),
                        deadline,
                        cancel.clone(),
                        Purpose::Transfer,
                        self.tasks.send_scope(&id),
                    )
                },
                retained.source.as_mut().expect("checked upload source"),
                Some(&journal),
            );
            tokio::select! { biased;
                _ = cancel.cancelled() => None,
                result = work => Some(result),
            }
        };
        // A cancelled IndexedDB wait may still commit. Classify the stop only
        // after we know which checkpoint will actually be present on reopen.
        journal.flush().await?;
        retained.commit_possible = journal.commit_possible.get();
        let result = result
            .unwrap_or_else(|| Err(self.tasks.send_stop_reason(&id, retained.commit_possible)));
        let durable = journal.durable.get();
        drop(journal);
        self.settle_send(retained, durable, result).await
    }

    async fn settle_send(
        &self,
        retained: RetainedSend,
        durable: bool,
        mut result: Result<FileReceipt, FileError>,
    ) -> Result<FileReceipt, FileError> {
        let id = retained.offer.id.clone();
        let settlement = journal::Settlement {
            journal: &self.journal,
            handle: &retained.handle,
        };
        match self
            .tasks
            .after_send(
                &retained.offer,
                self.cancel.is_cancelled(),
                durable,
                retained.commit_possible,
                &mut result,
                &settlement,
            )
            .await?
        {
            file_transfer::AfterSend::Keep(checkpoint) => {
                if let Some(checkpoint) = checkpoint {
                    self.journal
                        .write(
                            journal::Record::Send {
                                checkpoint,
                                source: (),
                            },
                            &retained.handle,
                        )
                        .await?;
                }
                self.paused_sends.borrow_mut().insert(id, retained);
            }
            file_transfer::AfterSend::RestartRequired(checkpoint) => {
                drop(retained);
                if let Some(checkpoint) = checkpoint {
                    self.journal
                        .write(
                            journal::Record::Send {
                                checkpoint,
                                source: (),
                            },
                            &JsValue::NULL,
                        )
                        .await?;
                }
            }
            file_transfer::AfterSend::Remove => self.journal.remove(&id).await?,
            file_transfer::AfterSend::Done => {}
        }
        result
    }

    async fn open_file_for(
        &self,
        dialer: ServiceDialer,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        purpose: Purpose,
        scope: FileScope,
    ) -> Result<(SendStream<FileFlow<Connection>>, file_transfer::FileStream), FileError> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure};
        if !self.permits(address.id, purpose == Purpose::CheckSender) {
            return Err(FileError::AccessRevoked);
        }
        let (connection, pair) = dialer
            .file_channel(address.clone(), deadline, cancel.clone(), None)
            .await
            .map_err(|failure| match failure {
                ContactDialFailure::Terminal(ConnectError::IdentityOrAdmissionRejected) => {
                    FileError::Rejected
                }
                _ => FileError::Interrupted,
            })?;
        self.gate
            .qualified_snapshot(&connection)
            .await
            .map_err(|_| FileError::Rejected)?;
        let (flow, stream, guest_grant) = if let Some((stream, request)) = pair {
            scope.require(None)?;
            let (flow, stream) = channel::open(
                (connection, stream, request),
                self.channel_budget.clone(),
                deadline,
                purpose,
                move |at, previous| {
                    let address = address.clone();
                    let cancel = cancel.clone();
                    let dialer = dialer.clone();
                    async move {
                        dialer
                            .reconnect_file(&address, at, &cancel, &previous)
                            .await
                    }
                },
            )
            .await?;
            (flow, stream, None)
        } else {
            let mut stream = connection.stream(true).await.map_err(|error| {
                connection
                    .peer_error()
                    .unwrap_or_else(|| file_transfer::wire(error))
            })?;
            let grant = file_transfer::open_guest_files(
                &mut stream,
                self.local_file_invitation(),
                scope,
                |grant| self.permits_guest_files(address.id, grant),
            )
            .await?;
            (
                FileFlow::Scoped(connection),
                file_transfer::FileStream::from_data(stream),
                Some(grant),
            )
        };
        Ok((
            SendStream::new(flow, guest_grant, |flow| {
                if let FileFlow::Scoped(connection) = flow {
                    connection.close(0u32.into(), b"browser file send ended");
                }
            }),
            stream,
        ))
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn identity(byte: u8, name: &str) -> file_transfer::TaskIdentity {
        file_transfer::TaskIdentity {
            offer: FileOffer {
                selected_destination: false,
                tree_entries: None,
                id: hex::encode([byte; 16]),
                name: name.into(),
                size: 32,
                sha256: hex::encode([byte; 32]),
            },
            peer: iroh::SecretKey::from_bytes(&[7; 32]).public().to_string(),
            attempts: 1,
            guest_grant: None,
        }
    }

    fn receipt(offer: &FileOffer) -> FileReceipt {
        FileReceipt {
            id: offer.id.clone(),
            size: offer.size,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        }
    }

    #[test]
    fn aborted_switch_preserves_controls_and_late_completion_stays_in_source() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let work = Rc::new(FileWork::default());
        let gate = BrowserGate::default();
        let budget = ChannelContext::new(Default::default()).unwrap();
        let restore = |network, records| {
            let mut scope = NetworkFiles::new(
                gate.clone(),
                "node".into(),
                budget.clone(),
                cancel.child_token(),
                work.clone(),
                journal::Journal::new(1, "node", Some(Hash::from_bytes([network; 32]))),
            );
            scope.restore(records).now_or_never().unwrap();
            Rc::new(scope)
        };
        let paused = identity(1, "paused");
        let saved = identity(2, "saved");
        let source = restore(
            1,
            vec![
                (
                    journal::Record::Send {
                        checkpoint: SendCheckpoint {
                            identity: paused.clone(),
                            bytes: 16,
                            resumed: 0,
                            commit_possible: false,
                            restart_required: false,
                        },
                        source: (),
                    },
                    JsValue::NULL,
                ),
                (
                    journal::Record::Saved {
                        receipt: receipt(&saved.offer),
                        location: saved.offer.name.clone(),
                        identity: saved.clone(),
                    },
                    JsValue::NULL,
                ),
            ],
        );
        source.enabled.set(true);
        let files = BrowserFiles {
            active: RefCell::new(source.clone()),
            cancel: cancel.clone(),
            work: work.clone(),
        };
        // Reuse a task id across networks: an incorrectly routed finish would
        // overwrite B's receipt rather than be ignored as an unknown task.
        let history = identity(3, "target");
        let delayed = identity(3, "delayed");
        let id = &delayed.offer.id;
        let running = source
            .tasks
            .begin(FileTaskStatus::new(
                id.clone(),
                "send",
                delayed.peer.clone(),
                delayed.offer.name.clone(),
                delayed.offer.size,
            ))
            .unwrap();
        let prepare = || PreparedSwitch {
            files: &files,
            next: restore(
                2,
                vec![(
                    journal::Record::Sent(file_transfer::SettledSend {
                        identity: history.clone(),
                        receipt: receipt(&history.offer),
                        resumed: 0,
                    }),
                    JsValue::NULL,
                )],
            ),
        };

        let before = source.tasks.status();
        let aborted = prepare();
        assert!(Rc::ptr_eq(&files.current(), &source));
        drop(aborted);
        assert!(files.current().enabled());
        assert_eq!(files.current().tasks.status(), before);
        assert!(source.paused_sends.borrow().contains_key(&paused.offer.id));
        assert!(!running.is_cancelled());
        let removal = source
            .tasks
            .begin_removal(&paused.offer.id, None, false)
            .unwrap();
        let continuation = files.current();
        prepare().publish();
        assert!(running.is_cancelled());
        let target = files.current();
        assert!(!target.enabled());
        assert!(target.paused_sends.borrow().is_empty());
        assert!(target.tasks.status_for(&saved.offer.id).is_none());
        assert!(matches!(
            target.tasks.begin_resume(&paused.offer.id),
            Err(FileError::UnknownTask)
        ));
        let expected = target.tasks.status();
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].receipt, Some(receipt(&history.offer)));

        removal.finish();
        continuation.tasks.finish(id, &Ok(receipt(&delayed.offer)));
        assert_eq!(
            source.tasks.status_for(id).unwrap().receipt,
            Some(receipt(&delayed.offer))
        );
        assert_eq!(files.current().tasks.status(), expected);
        assert_eq!(prepare().next.tasks.status(), expected);
    }
}

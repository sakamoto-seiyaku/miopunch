//! The native relay's system boundary for delayed clipboard representations.
use crate::{
    clipboard::{
        self, ClipboardCapability, EntryRef, FileSelectionManifest, Format,
        HostRevision,
    },
    clipboard_files::{self, ScannedSelection, SelectionRoots},
    service_policy::{Service, ServiceAccess},
};
pub use crate::clipboard::ClipboardError;
use bytes::Bytes;
use p2panda_core::VerifyingKey;
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub revision: HostRevision,
    pub formats: Vec<Format>,
    pub owned: bool,
}

pub(crate) struct PeerPermit {
    pub peer: VerifyingKey,
    access: Mutex<Option<Arc<ServiceAccess>>>,
    companion_local: bool,
    pub cancel: CancellationToken,
    file_cancel: Mutex<CancellationToken>,
    source_cancel: Mutex<CancellationToken>,
    source_file_cancel: Mutex<CancellationToken>,
    pub refresh: CurrentQueries,
}

pub(crate) struct CurrentQueries {
    // The receive sequence reserved by the preceding Current query to this peer.
    active: tokio::sync::Mutex<Option<u64>>,
    waiting: tokio::sync::Semaphore,
}

impl Default for CurrentQueries {
    fn default() -> Self {
        Self {
            active: tokio::sync::Mutex::new(None),
            waiting: tokio::sync::Semaphore::new(1),
        }
    }
}

impl CurrentQueries {
    pub async fn acquire(&self) -> Option<tokio::sync::MutexGuard<'_, Option<u64>>> {
        // A reconnect can arrive while the previous connection is still timing out.
        // Keep one follow-up; further notifications share that pending query.
        let waiting = self.waiting.try_acquire().ok()?;
        let active = self.active.lock().await;
        drop(waiting);
        Some(active)
    }
}

impl PeerPermit {
    pub fn new(peer: VerifyingKey, access: Arc<ServiceAccess>) -> Self {
        let cancel = CancellationToken::new();
        let file_cancel = cancel.child_token();
        let source_cancel = cancel.child_token();
        let source_file_cancel = source_cancel.child_token();
        if !access.permits_service(Service::Files, peer) {
            file_cancel.cancel();
        }
        if !source_allows(&access, peer, Service::Clipboard) {
            source_cancel.cancel();
        }
        if !source_allows(&access, peer, Service::Files) {
            source_file_cancel.cancel();
        }
        Self {
            peer,
            access: Mutex::new(Some(access)),
            companion_local: false,
            cancel,
            file_cancel: Mutex::new(file_cancel),
            source_cancel: Mutex::new(source_cancel),
            source_file_cancel: Mutex::new(source_file_cancel),
            refresh: CurrentQueries::default(),
        }
    }

    /// Local-only permit used exclusively by the Session N User Companion when
    /// bridging Win32 `RelayHost` to Conn #3. All peer authorization is enforced
    /// in the Session 0 Service before any RPC reaches or leaves the Companion.
    pub fn companion_local() -> Self {
        let cancel = CancellationToken::new();
        let file_cancel = cancel.child_token();
        let source_cancel = cancel.child_token();
        let source_file_cancel = source_cancel.child_token();
        Self {
            peer: VerifyingKey::from_bytes(
                iroh::SecretKey::from_bytes(&[1u8; 32]).public().as_bytes(),
            )
            .expect("valid ed25519 verifying key"),
            access: Mutex::new(None),
            companion_local: true,
            cancel,
            file_cancel: Mutex::new(file_cancel),
            source_cancel: Mutex::new(source_cancel),
            source_file_cancel: Mutex::new(source_file_cancel),
            refresh: CurrentQueries::default(),
        }
    }

    pub fn update(&self, access: &Arc<ServiceAccess>) -> bool {
        let mut saved = self.access.lock().unwrap();
        if saved.is_some() && clipboard::permitted(access, self.peer) {
            *saved = Some(access.clone());
            update_token(
                &self.file_cancel,
                &self.cancel,
                access.permits_service(Service::Files, self.peer),
            );
            let source = update_token(
                &self.source_cancel,
                &self.cancel,
                source_allows(access, self.peer, Service::Clipboard),
            );
            update_token(
                &self.source_file_cancel,
                &source,
                source_allows(access, self.peer, Service::Files),
            );
            true
        } else {
            saved.take();
            self.cancel.cancel();
            self.file_cancel.lock().unwrap().cancel();
            false
        }
    }

    pub fn revoke(&self) {
        self.access.lock().unwrap().take();
        self.cancel.cancel();
        self.file_cancel.lock().unwrap().cancel();
    }

    pub fn file_cancel_token(&self) -> CancellationToken {
        self.file_cancel.lock().unwrap().clone()
    }

    pub fn apply_source<T>(
        &self,
        require_files: bool,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        if self.companion_local {
            if self.cancel.is_cancelled() {
                return Err(ClipboardError::Gone);
            }
            return effect();
        }
        let saved = self.access.lock().unwrap();
        let access = saved.as_ref().ok_or(ClipboardError::Denied)?;
        if !clipboard::permitted(access, self.peer)
            || !source_allows(access, self.peer, Service::Clipboard)
        {
            return Err(ClipboardError::Denied);
        }
        if require_files {
            if !source_permits(access, self.peer, Service::Files) {
                return Err(ClipboardError::FilesDenied);
            }
            if source_disabled(access, self.peer, Service::Files) {
                return Err(ClipboardError::FilesDisabled);
            }
        }
        effect()
    }

    pub fn apply<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        if self.companion_local {
            if self.cancel.is_cancelled() {
                return Err(ClipboardError::Gone);
            }
            return effect();
        }
        let access = self.access.lock().unwrap();
        if !access
            .as_ref()
            .is_some_and(|access| clipboard::permitted(access, self.peer))
        {
            return Err(ClipboardError::Denied);
        }
        effect()
    }

    pub fn apply_files<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        if self.companion_local {
            if self.cancel.is_cancelled() {
                return Err(ClipboardError::Gone);
            }
            return effect();
        }
        let access = self.access.lock().unwrap();
        let Some(access) = access.as_ref() else {
            return Err(ClipboardError::Denied);
        };
        if !clipboard::permitted(access, self.peer) {
            return Err(ClipboardError::Denied);
        }
        if !access.permits_service(Service::Files, self.peer) {
            return Err(ClipboardError::FilesDenied);
        }
        effect()
    }
}

pub(crate) fn source_allows(access: &ServiceAccess, source: VerifyingKey, service: Service) -> bool {
    !source_disabled(access, source, service) && source_permits(access, source, service)
}

fn source_disabled(access: &ServiceAccess, source: VerifyingKey, service: Service) -> bool {
    // Older peers, or peers whose declarations have not synced yet, can
    // still give the authoritative answer on the wire.
    access
        .ledger
        .declaration(source, service)
        .is_some_and(|declaration| !declaration.enabled)
}

fn source_permits(access: &ServiceAccess, source: VerifyingKey, service: Service) -> bool {
    access.ledger.allows(
        source,
        service,
        access.local,
        &access.auth,
        crate::service_policy::now(),
    )
}

fn update_token(
    saved: &Mutex<CancellationToken>,
    parent: &CancellationToken,
    allowed: bool,
) -> CancellationToken {
    let mut token = saved.lock().unwrap();
    if allowed && token.is_cancelled() {
        *token = parent.child_token();
    } else if !allowed {
        token.cancel();
    }
    token.clone()
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) struct SourceRead {
    pub revision: HostRevision,
    pub format: Format,
    pub permit: Arc<PeerPermit>,
    pub cancel: CancellationToken,
}

impl SourceRead {
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn authorize(&self) -> Result<(), ClipboardError> {
        self.permit.apply(|| {
            if self.cancel.is_cancelled() {
                Err(ClipboardError::Gone)
            } else {
                Ok(())
            }
        })
    }
}

#[derive(Clone)]
pub(crate) struct PasteLease {
    pub ended: CancellationToken,
    pub aborted: CancellationToken,
    paste_id: Arc<Mutex<Option<String>>>,
}

impl PasteLease {
    pub fn new() -> Self {
        let aborted = CancellationToken::new();
        Self {
            ended: aborted.child_token(),
            aborted,
            paste_id: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_id(&self, paste_id: String) {
        *self.paste_id.lock().unwrap() = Some(paste_id);
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn id(&self) -> Option<String> {
        self.paste_id.lock().unwrap().clone()
    }
}

pub(crate) struct DelayedEntry {
    pub key: EntryRef,
    permit: Arc<PeerPermit>,
    deadline: Mutex<Instant>,
    paste: Mutex<Option<PasteLease>>,
    source_cancel: CancellationToken,
    retired: CancellationToken,
    pub cancel: CancellationToken,
}

impl DelayedEntry {
    pub fn new(key: EntryRef, deadline: Instant, permit: Arc<PeerPermit>) -> Self {
        let source_cancel = permit.source_cancel.lock().unwrap().clone();
        let retired = source_cancel.child_token();
        let cancel = retired.child_token();
        Self {
            key,
            permit,
            source_cancel,
            deadline: Mutex::new(deadline),
            paste: Mutex::new(None),
            retired,
            cancel,
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn deadline(&self) -> Instant {
        *self.deadline.lock().unwrap()
    }

    pub fn shorten_deadline(&self, deadline: Instant) {
        let mut saved = self.deadline.lock().unwrap();
        *saved = (*saved).min(deadline);
    }

    /// Clipboard replacement stops new pastes, not a paste already underway.
    pub fn detach(&self) {
        let _effect = self.deadline.lock().unwrap();
        self.cancel.cancel();
    }

    pub fn retire(&self) {
        let _effect = self.deadline.lock().unwrap();
        self.retired.cancel();
        if let Some(paste) = self.paste.lock().unwrap().take() {
            paste.aborted.cancel();
        }
    }

    pub fn retired(&self) -> CancellationToken {
        self.retired.clone()
    }

    pub fn apply<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        self.permit.apply_source(false, || {
            let deadline = self.deadline.lock().unwrap();
            if self.cancel.is_cancelled() || Instant::now() >= *deadline {
                return Err(ClipboardError::Gone);
            }
            effect()
        })
    }

    pub fn apply_retained<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        self.with_live_selection(|deadline| {
            let paste = self.paste.lock().unwrap();
            let committed = paste
                .as_ref()
                .is_some_and(|lease| !lease.ended.is_cancelled());
            if !committed && (self.cancel.is_cancelled() || Instant::now() >= deadline) {
                return Err(ClipboardError::Gone);
            }
            effect()
        })
    }

    fn with_live_selection<T>(
        &self,
        effect: impl FnOnce(Instant) -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        self.permit.apply_source(false, || {
            let deadline = self.deadline.lock().unwrap();
            if self.source_cancel.is_cancelled() {
                return Err(ClipboardError::Denied);
            }
            if self.retired.is_cancelled() {
                return Err(ClipboardError::Gone);
            }
            effect(*deadline)
        })
    }

    pub fn set_paste(&self, lease: PasteLease) {
        let mut paste = self.paste.lock().unwrap();
        if self.retired.is_cancelled() || lease.ended.is_cancelled() {
            lease.aborted.cancel();
        } else if let Some(previous) = paste.replace(lease) {
            // A successful prior paste may still be sending its verified receipt.
            if !previous.ended.is_cancelled() {
                previous.aborted.cancel();
            }
        }
    }

    pub fn start_file(
        self: &Arc<Self>,
        paste: Option<&PasteLease>,
    ) -> Result<FileAccess, ClipboardError> {
        let file_cancel = self.permit.source_file_cancel.lock().unwrap().clone();
        let access = self.with_live_selection(|deadline| {
            match paste {
                Some(lease) if lease.ended.is_cancelled() => return Err(ClipboardError::Gone),
                None if self.cancel.is_cancelled() || Instant::now() >= deadline => {
                    return Err(ClipboardError::Gone);
                }
                _ => {}
            }
            Ok(FileAccess {
                entry: self.clone(),
                deadline: Instant::now() + clipboard::PASTE_TIMEOUT,
                file_cancel,
                paste: paste.map(|lease| lease.aborted.clone()),
                paste_id: paste.and_then(PasteLease::id),
                failure: Mutex::new(None),
                aborted: CancellationToken::new(),
            })
        })?;
        access.check()?;
        Ok(access)
    }

    pub fn permit_cancel(&self) -> CancellationToken {
        self.source_cancel.clone()
    }
}

pub(crate) struct FileAccess {
    pub entry: Arc<DelayedEntry>,
    pub deadline: Instant,
    file_cancel: CancellationToken,
    paste: Option<CancellationToken>,
    pub paste_id: Option<String>,
    failure: Mutex<Option<ClipboardError>>,
    aborted: CancellationToken,
}

impl FileAccess {
    pub fn check(&self) -> Result<(), ClipboardError> {
        self.apply(|| ())
    }

    pub async fn interrupted(&self) -> ClipboardError {
        tokio::select! {
            _ = self.entry.retired.cancelled() => {},
            _ = self.file_cancel.cancelled() => {},
            _ = async {
                match &self.paste {
                    Some(paste) => paste.cancelled().await,
                    None => std::future::pending().await,
                }
            } => {},
            _ = self.aborted.cancelled() => {},
        }
        self.check().expect_err("interrupted clipboard stream")
    }

    pub fn fail(&self, error: ClipboardError) {
        *self.failure.lock().unwrap() = Some(error);
        self.aborted.cancel();
    }

    pub fn apply<T>(&self, effect: impl FnOnce() -> T) -> Result<T, ClipboardError> {
        self.entry.permit.apply_source(true, || {
            let _retirement = self.entry.deadline.lock().unwrap();
            let failure = self.failure.lock().unwrap();
            if self.entry.source_cancel.is_cancelled() {
                Err(ClipboardError::Denied)
            } else if self.file_cancel.is_cancelled() {
                Err(ClipboardError::FilesDenied)
            } else if let Some(error) = *failure {
                Err(error)
            } else if self.entry.retired.is_cancelled()
                || self
                    .paste
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                || Instant::now() >= self.deadline
            {
                Err(ClipboardError::Gone)
            } else {
                Ok(effect())
            }
        })
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) enum FileChunk {
    Data(Vec<u8>),
    Eof,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) enum RenderRequest {
    Format {
        entry: Arc<DelayedEntry>,
        format: Format,
        retained: bool,
        deadline: Instant,
        reply: oneshot::Sender<Result<Vec<u8>, ClipboardError>>,
    },
    CheckSelection {
        entry: Arc<DelayedEntry>,
        reply: oneshot::Sender<Result<(), ClipboardError>>,
    },
    BeginPaste {
        entry: Arc<DelayedEntry>,
        lease: PasteLease,
        reply: oneshot::Sender<Result<(), ClipboardError>>,
    },
    FileStream {
        access: Arc<FileAccess>,
        index: u32,
        expected_size: u64,
        chunks: mpsc::Sender<FileChunk>,
        cancel: CancellationToken,
        verified: oneshot::Receiver<()>,
    },
}

#[cfg(target_os = "windows")]
#[path = "windows_clipboard.rs"]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use windows::{RelayHost, capability, current_capability};
#[cfg(target_os = "windows")]
pub use windows::copy_local_only_secret_text;

#[cfg(all(not(target_os = "windows"), not(test)))]
pub(crate) struct RelayHost;
#[cfg(all(not(target_os = "windows"), not(test)))]
impl RelayHost {
    pub fn start(
        _: mpsc::Sender<RenderRequest>,
        _: Arc<tokio::sync::Notify>,
        _: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
        Err(ClipboardError::Unsupported)
    }

    pub fn observed(&self) -> Snapshot {
        unreachable!("unsupported host cannot start")
    }

    pub fn still_current(&self, _: HostRevision) -> bool {
        false
    }

    pub async fn read_if_current(&self, _: SourceRead) -> Result<Vec<u8>, ClipboardError> {
        Err(ClipboardError::Unsupported)
    }

    pub async fn read_file_roots(&self, _: HostRevision) -> Result<Vec<PathBuf>, ClipboardError> {
        Err(ClipboardError::Unsupported)
    }

    pub async fn install_delayed(
        &self,
        _: Arc<DelayedEntry>,
        _: HostRevision,
        _: Vec<Format>,
    ) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unsupported)
    }

    pub fn formats(&self) -> Vec<Format> {
        Vec::new()
    }

    pub fn clear_retired(&self) {}

    pub async fn close(&self) {}
}

#[cfg(all(not(target_os = "windows"), test))]
pub(crate) use test_host::{RelayHost, TestClipboardController, with_test_host};

#[cfg(all(not(target_os = "windows"), test))]
mod test_host {
    use super::*;
    use std::collections::HashMap;

    struct Inner {
        snapshot: Snapshot,
        payloads: HashMap<Format, Vec<u8>>,
        file_roots: Vec<PathBuf>,
        installed: Option<(Arc<DelayedEntry>, Vec<Format>)>,
        fail_next_install: Option<ClipboardError>,
        requests: mpsc::Sender<RenderRequest>,
        changes: watch::Sender<Snapshot>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    }

    #[derive(Clone)]
    pub(crate) struct TestClipboardController {
        inner: Arc<Mutex<Inner>>,
    }

    impl TestClipboardController {
        pub fn fail_next_install(&self, error: ClipboardError) {
            self.inner.lock().unwrap().fail_next_install = Some(error);
        }

        pub fn set_local(&self, payloads: Vec<(Format, Vec<u8>)>) {
            let mut inner = self.inner.lock().unwrap();
            inner.installed = None;
            inner.file_roots.clear();
            inner.payloads.clear();
            let mut formats = Vec::with_capacity(payloads.len());
            for (format, data) in payloads {
                formats.push(format);
                inner.payloads.insert(format, data);
            }
            inner.snapshot = Snapshot {
                revision: HostRevision(inner.snapshot.revision.0 + 1),
                formats,
                owned: false,
            };
            let snapshot = inner.snapshot.clone();
            inner.changes.send_replace(snapshot);
        }

        pub fn set_local_files(&self, roots: Vec<PathBuf>) {
            let mut inner = self.inner.lock().unwrap();
            inner.installed = None;
            inner.payloads.clear();
            inner.file_roots = roots;
            inner.snapshot = Snapshot {
                revision: HostRevision(inner.snapshot.revision.0 + 1),
                formats: vec![Format::FileSelection],
                owned: false,
            };
            let snapshot = inner.snapshot.clone();
            inner.changes.send_replace(snapshot);
        }

        pub fn installed_entry(&self) -> Option<(Arc<DelayedEntry>, Vec<Format>)> {
            self.inner.lock().unwrap().installed.clone()
        }

        pub async fn render_format(
            &self,
            entry: Arc<DelayedEntry>,
            format: Format,
            retained: bool,
        ) -> Result<Vec<u8>, ClipboardError> {
            let (requests, rendered) = {
                let inner = self.inner.lock().unwrap();
                (inner.requests.clone(), inner.rendered.clone())
            };
            let (reply, rx) = oneshot::channel();
            requests
                .send(RenderRequest::Format {
                    entry,
                    format,
                    retained,
                    deadline: Instant::now() + clipboard::OPERATION_TIMEOUT,
                    reply,
                })
                .await
                .map_err(|_| ClipboardError::Stopped)?;
            let result = rx.await.map_err(|_| ClipboardError::Stopped)?;
            if format != Format::FileSelection {
                rendered(result.as_ref().map(|_| ()).map_err(|e| *e));
            }
            result
        }

        pub async fn check_selection(
            &self,
            entry: Arc<DelayedEntry>,
        ) -> Result<(), ClipboardError> {
            let requests = self.inner.lock().unwrap().requests.clone();
            let (reply, result) = oneshot::channel();
            requests
                .send(RenderRequest::CheckSelection { entry, reply })
                .await
                .map_err(|_| ClipboardError::Stopped)?;
            result.await.map_err(|_| ClipboardError::Stopped)?
        }

        pub async fn start_paste(
            &self,
            entry: Arc<DelayedEntry>,
        ) -> Result<(PasteLease, tokio_util::sync::DropGuard), ClipboardError> {
            let requests = self.inner.lock().unwrap().requests.clone();
            let lease = PasteLease::new();
            let guard = lease.aborted.clone().drop_guard();
            let (reply, result) = oneshot::channel();
            requests
                .send(RenderRequest::BeginPaste {
                    entry,
                    lease: lease.clone(),
                    reply,
                })
                .await
                .map_err(|_| ClipboardError::Stopped)?;
            result.await.map_err(|_| ClipboardError::Stopped)??;
            Ok((lease, guard))
        }

        pub async fn open_file_stream(
            &self,
            entry: Arc<DelayedEntry>,
            index: u32,
            expected_size: u64,
        ) -> Result<
            (
                mpsc::Receiver<FileChunk>,
                oneshot::Sender<()>,
                tokio_util::sync::DropGuard,
                Arc<FileAccess>,
            ),
            ClipboardError,
        > {
            let (requests, rendered) = {
                let inner = self.inner.lock().unwrap();
                (inner.requests.clone(), inner.rendered.clone())
            };
            let (chunks, rx) = mpsc::channel(16);
            let (ack, verified) = oneshot::channel();
            let cancel = CancellationToken::new();
            let guard = cancel.clone().drop_guard();
            let paste = entry
                .paste
                .lock()
                .unwrap()
                .as_ref()
                .filter(|lease| !lease.ended.is_cancelled())
                .cloned();
            let access = Arc::new(
                entry
                    .start_file(paste.as_ref())
                    .inspect_err(|error| rendered(Err(*error)))?,
            );
            requests
                .send(RenderRequest::FileStream {
                    access: access.clone(),
                    index,
                    expected_size,
                    chunks,
                    cancel,
                    verified,
                })
                .await
                .map_err(|_| ClipboardError::Stopped)?;
            Ok((rx, ack, guard, access))
        }
    }

    static NEXT_TEST_HOST: Mutex<Vec<oneshot::Sender<TestClipboardController>>> =
        Mutex::new(Vec::new());

    pub(crate) fn with_test_host() -> oneshot::Receiver<TestClipboardController> {
        let (tx, rx) = oneshot::channel();
        NEXT_TEST_HOST.lock().unwrap().push(tx);
        rx
    }

    pub(crate) struct RelayHost {
        inner: Arc<Mutex<Inner>>,
    }

    impl RelayHost {
        pub fn start(
            requests: mpsc::Sender<RenderRequest>,
            _wake: Arc<tokio::sync::Notify>,
            rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
        ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
            let waiter = {
                let mut queue = NEXT_TEST_HOST.lock().unwrap();
                if queue.is_empty() {
                    return Err(ClipboardError::Unsupported);
                }
                queue.remove(0)
            };
            let snapshot = Snapshot {
                revision: HostRevision(0),
                formats: Vec::new(),
                owned: false,
            };
            let (changes, observer) = watch::channel(snapshot.clone());
            let inner = Arc::new(Mutex::new(Inner {
                snapshot,
                payloads: HashMap::new(),
                file_roots: Vec::new(),
                installed: None,
                fail_next_install: None,
                requests,
                changes,
                rendered,
            }));
            let _ = waiter.send(TestClipboardController {
                inner: inner.clone(),
            });
            Ok((Arc::new(Self { inner }), observer))
        }

        pub fn observed(&self) -> Snapshot {
            self.inner.lock().unwrap().snapshot.clone()
        }

        pub fn still_current(&self, revision: HostRevision) -> bool {
            self.inner.lock().unwrap().snapshot.revision == revision
        }

        pub async fn read_if_current(
            &self,
            request: SourceRead,
        ) -> Result<Vec<u8>, ClipboardError> {
            request.permit.apply(|| {
                if request.cancel.is_cancelled() {
                    return Err(ClipboardError::Gone);
                }
                let inner = self.inner.lock().unwrap();
                if inner.snapshot.revision != request.revision || inner.snapshot.owned {
                    return Err(ClipboardError::SnapshotChanged);
                }
                inner
                    .payloads
                    .get(&request.format)
                    .cloned()
                    .ok_or(ClipboardError::Gone)
            })
        }

        pub async fn read_file_roots(
            &self,
            revision: HostRevision,
        ) -> Result<Vec<PathBuf>, ClipboardError> {
            let inner = self.inner.lock().unwrap();
            if inner.snapshot.revision != revision || inner.snapshot.owned {
                return Err(ClipboardError::SnapshotChanged);
            }
            if inner.file_roots.is_empty() {
                return Err(ClipboardError::Gone);
            }
            Ok(inner.file_roots.clone())
        }

        pub async fn install_delayed(
            &self,
            entry: Arc<DelayedEntry>,
            expected: HostRevision,
            formats: Vec<Format>,
        ) -> Result<(), ClipboardError> {
            entry.apply(|| Ok(()))?;
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = inner.fail_next_install.take() {
                return Err(error);
            }
            if inner.snapshot.revision != expected {
                return Err(ClipboardError::SnapshotChanged);
            }
            inner.snapshot.owned = true;
            inner.snapshot.formats = formats.clone();
            inner.installed = Some((entry, formats));
            Ok(())
        }

        pub fn formats(&self) -> Vec<Format> {
            vec![
                Format::PlainUtf8,
                Format::HtmlFragment,
                Format::ImagePng,
                Format::FileSelection,
            ]
        }

        pub fn clear_retired(&self) {
            let candidate = self.inner.lock().unwrap().installed.clone();
            if let Some((entry, _)) = candidate
                && entry.apply(|| Ok(())).is_err()
            {
                let mut inner = self.inner.lock().unwrap();
                if inner
                    .installed
                    .as_ref()
                    .is_some_and(|(current, _)| Arc::ptr_eq(current, &entry))
                {
                    inner.installed = None;
                }
            }
        }

        pub async fn close(&self) {
            let mut inner = self.inner.lock().unwrap();
            if let Some((entry, _)) = inner.installed.take() {
                entry.retire();
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn capability() -> ClipboardCapability {
    ClipboardCapability::unavailable(std::env::consts::OS, "delayed_clipboard_unavailable")
}

#[cfg(not(target_os = "windows"))]
pub(crate) async fn current_capability() -> ClipboardCapability {
    std::future::ready(capability()).await
}

/// Chunk size used when streaming local pinned clipboard files to remote peers.
pub(crate) const LOCAL_CLIPBOARD_FILE_CHUNK_BYTES: usize = 256 * 1024;

pub(crate) type ClipboardFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ClipboardError>> + Send + 'a>>;

/// Sequential chunked reader over one pinned clipboard file opened at an offset.
pub(crate) trait ClipboardLocalFileStream: Send {
    fn size(&self) -> u64;
    fn next_chunk(&mut self) -> ClipboardFuture<'_, Option<Bytes>>;
}

/// Pinned local or remote (User Companion) file selection captured from a clipboard revision.
pub(crate) trait PinnedFileSelection: Send + Sync {
    fn manifest(&self) -> ClipboardFuture<'_, FileSelectionManifest>;
    fn open_stream(
        &self,
        index: u32,
        offset: u64,
    ) -> ClipboardFuture<'_, Box<dyn ClipboardLocalFileStream>>;
}

/// System boundary abstraction for [`crate::native_clipboard::NativeClipboard`].
///
/// Standalone / test builds use [`LocalClipboardHost`] wrapping [`RelayHost`];
/// Windows Service mode (Session 0) uses `ServiceClipboardHost` proxying every
/// clipboard & user-disk file operation to the active Session N User Companion
/// over Conn #3 (`PipeRole::UserCollab`).
pub(crate) trait ClipboardHost: Send + Sync {
    fn is_available(&self) -> bool {
        true
    }
    fn unavailable_reason(&self) -> Option<&'static str> {
        None
    }
    fn capability(&self) -> ClipboardCapability {
        capability()
    }
    fn observed(&self) -> Snapshot;
    fn still_current(&self, revision: HostRevision) -> bool;
    fn formats(&self) -> Vec<Format>;
    fn read_if_current(&self, request: SourceRead) -> ClipboardFuture<'_, Vec<u8>>;
    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>>;
    fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> ClipboardFuture<'_, ()>;
    fn clear_retired(&self);
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

struct LocalPinnedFileSelection {
    roots: Arc<SelectionRoots>,
    scanned: OnceLock<Result<Arc<ScannedSelection>, ClipboardError>>,
}

impl LocalPinnedFileSelection {
    fn new(roots: SelectionRoots) -> Self {
        Self {
            roots: Arc::new(roots),
            scanned: OnceLock::new(),
        }
    }

    async fn scanned(&self) -> Result<Arc<ScannedSelection>, ClipboardError> {
        if let Some(cached) = self.scanned.get() {
            return cached.clone();
        }
        let roots = self.roots.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            clipboard_files::scan_selection(&roots).map(Arc::new)
        })
        .await
        .map_err(|_| ClipboardError::SourceUnavailable)?;
        self.scanned.get_or_init(|| scanned).clone()
    }
}

struct LocalClipboardFileStream {
    size: u64,
    chunk_rx: mpsc::Receiver<Result<Option<Bytes>, ClipboardError>>,
    _stop_guard: tokio_util::sync::DropGuard,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    finished: bool,
}

impl LocalClipboardFileStream {
    fn start(file: crate::clipboard_files::PinnedFile, offset: u64) -> Result<Self, ClipboardError> {
        let size = file.size();
        if offset > size {
            return Err(ClipboardError::Protocol);
        }
        let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Option<Bytes>, ClipboardError>>(8);
        let reader_stop = CancellationToken::new();
        let stop_guard = reader_stop.clone().drop_guard();
        let reader_cancel = reader_stop;
        let reader_task = tokio::task::spawn_blocking(move || {
            let mut pos = offset;
            let mut buf = vec![0u8; LOCAL_CLIPBOARD_FILE_CHUNK_BYTES];
            while pos < size {
                if reader_cancel.is_cancelled() {
                    return;
                }
                let want = (size - pos).min(buf.len() as u64) as usize;
                match file.read_at(pos, &mut buf[..want]) {
                    Ok(0) => {
                        let _ = chunk_tx.blocking_send(Err(ClipboardError::SourceUnavailable));
                        return;
                    }
                    Ok(read) => {
                        pos += read as u64;
                        let chunk = Bytes::copy_from_slice(&buf[..read]);
                        if chunk_tx.blocking_send(Ok(Some(chunk))).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = chunk_tx.blocking_send(Err(error));
                        return;
                    }
                }
            }
            if reader_cancel.is_cancelled() {
                return;
            }
            match file.validate_version() {
                Ok(()) => {
                    let _ = chunk_tx.blocking_send(Ok(None));
                }
                Err(error) => {
                    let _ = chunk_tx.blocking_send(Err(error));
                }
            }
        });
        Ok(Self {
            size,
            chunk_rx,
            _stop_guard: stop_guard,
            reader_task: Some(reader_task),
            finished: false,
        })
    }
}

impl ClipboardLocalFileStream for LocalClipboardFileStream {
    fn size(&self) -> u64 {
        self.size
    }

    fn next_chunk(&mut self) -> ClipboardFuture<'_, Option<Bytes>> {
        Box::pin(async move {
            if self.finished {
                return Ok(None);
            }
            match self.chunk_rx.recv().await {
                Some(Ok(Some(chunk))) => Ok(Some(chunk)),
                Some(Ok(None)) => {
                    self.finished = true;
                    if let Some(task) = self.reader_task.take() {
                        let _ = task.await;
                    }
                    Ok(None)
                }
                Some(Err(err)) => {
                    self.finished = true;
                    Err(err)
                }
                None => {
                    self.finished = true;
                    Err(ClipboardError::SourceUnavailable)
                }
            }
        })
    }
}

impl PinnedFileSelection for LocalPinnedFileSelection {
    fn manifest(&self) -> ClipboardFuture<'_, FileSelectionManifest> {
        Box::pin(async move { Ok(self.scanned().await?.manifest().clone()) })
    }

    fn open_stream(
        &self,
        index: u32,
        offset: u64,
    ) -> ClipboardFuture<'_, Box<dyn ClipboardLocalFileStream>> {
        Box::pin(async move {
            let scanned = self.scanned().await?;
            let file = tokio::task::spawn_blocking(move || scanned.file(index)?.open_stream())
                .await
                .map_err(|_| ClipboardError::SourceUnavailable)??;
            let stream = LocalClipboardFileStream::start(file, offset)?;
            Ok(Box::new(stream) as Box<dyn ClipboardLocalFileStream>)
        })
    }
}

/// Default local [`ClipboardHost`] backed directly by the process's [`RelayHost`].
pub(crate) struct LocalClipboardHost {
    inner: Arc<RelayHost>,
}

impl LocalClipboardHost {
    pub(crate) fn new(inner: Arc<RelayHost>) -> Arc<Self> {
        Arc::new(Self { inner })
    }

    pub(crate) fn start(
        requests: mpsc::Sender<RenderRequest>,
        wake: Arc<tokio::sync::Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<dyn ClipboardHost>, watch::Receiver<Snapshot>), ClipboardError> {
        let (host, changes) = RelayHost::start(requests, wake, rendered)?;
        Ok((Self::new(host), changes))
    }
}

impl ClipboardHost for LocalClipboardHost {
    fn observed(&self) -> Snapshot {
        self.inner.observed()
    }

    fn still_current(&self, revision: HostRevision) -> bool {
        self.inner.still_current(revision)
    }

    fn formats(&self) -> Vec<Format> {
        self.inner.formats()
    }

    fn read_if_current(&self, request: SourceRead) -> ClipboardFuture<'_, Vec<u8>> {
        Box::pin(async move { self.inner.read_if_current(request).await })
    }

    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>> {
        Box::pin(async move {
            let roots = self.inner.read_file_roots(revision).await?;
            let pinned = tokio::task::spawn_blocking(move || SelectionRoots::pin(roots))
                .await
                .map_err(|_| ClipboardError::SourceUnavailable)??;
            Ok(Arc::new(LocalPinnedFileSelection::new(pinned)) as Arc<dyn PinnedFileSelection>)
        })
    }

    fn install_delayed(
        &self,
        entry: Arc<DelayedEntry>,
        expected: HostRevision,
        formats: Vec<Format>,
    ) -> ClipboardFuture<'_, ()> {
        Box::pin(async move { self.inner.install_delayed(entry, expected, formats).await })
    }

    fn clear_retired(&self) {
        self.inner.clear_retired();
    }

    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.inner.close().await;
        })
    }
}

#[cfg(test)]
mod current_query_tests {
    use super::CurrentQueries;
    use std::pin::pin;

    #[tokio::test]
    async fn reconnect_during_a_current_query_keeps_one_followup_per_peer() {
        let peer = CurrentQueries::default();
        let other = CurrentQueries::default();
        let active = peer.acquire().await.unwrap();
        let mut reconnect = pin!(peer.acquire());
        assert!(
            futures_util::poll!(&mut reconnect).is_pending(),
            "reconnect was dropped"
        );
        assert!(
            peer.acquire().await.is_none(),
            "duplicate refresh was queued"
        );
        assert!(other.acquire().await.is_some(), "one peer blocked another");
        drop(active);
        assert!(
            reconnect.await.is_some(),
            "reconnect never acquired its turn"
        );
    }
}

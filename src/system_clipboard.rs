//! The native relay's system boundary for delayed clipboard representations.
pub use crate::clipboard::ClipboardError;
use crate::{
    clipboard::{self, ClipboardCapability, EntryRef, FileSelectionManifest, Format, HostRevision},
    clipboard_files::{self, ScannedSelection, SelectionRoots},
    service_policy::{Service, ServiceAccess},
};
use bytes::Bytes;
use p2panda_core::VerifyingKey;
#[cfg(all(not(target_os = "windows"), any(test, not(target_os = "linux"))))]
use std::path::PathBuf;
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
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

pub(crate) fn source_allows(
    access: &ServiceAccess,
    source: VerifyingKey,
    service: Service,
) -> bool {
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

/// One clock per committed paste, shared by every stream (including reopens).
/// The TTL is confirmed by short RPCs; only checked body events move idle_until.
pub(crate) struct PasteActivity(Mutex<PasteClocks>);

struct PasteClocks {
    failure: Option<ClipboardError>,
    idle_until: tokio::time::Instant,
    lease_until: Option<tokio::time::Instant>,
    files: HashMap<u32, FileProgress>,
}

#[derive(Default)]
struct FileProgress {
    high_water: u64,
    complete: bool,
}

impl PasteClocks {
    fn deadline(&self) -> tokio::time::Instant {
        self.lease_until
            .map_or(self.idle_until, |ttl| ttl.min(self.idle_until))
    }

    fn check(&self, now: tokio::time::Instant) -> Result<(), ClipboardError> {
        if let Some(error) = self.failure {
            Err(error)
        } else if now >= self.deadline() {
            Err(ClipboardError::Gone)
        } else {
            Ok(())
        }
    }
}

impl PasteActivity {
    pub fn new(ttl: Option<Duration>) -> Self {
        let now = tokio::time::Instant::now();
        Self(Mutex::new(PasteClocks {
            failure: None,
            idle_until: now + clipboard::PASTE_IDLE_TIMEOUT,
            lease_until: ttl.map(|ttl| now + ttl),
            files: HashMap::new(),
        }))
    }

    pub fn deadline(&self) -> tokio::time::Instant {
        self.0.lock().unwrap().deadline()
    }

    fn check(&self) -> Result<(), ClipboardError> {
        self.0.lock().unwrap().check(tokio::time::Instant::now())
    }

    pub fn live(&self) -> bool {
        self.check().is_ok()
    }

    pub async fn expired(&self) {
        loop {
            let at = self.deadline();
            if tokio::time::Instant::now() >= at {
                // A concurrent stream or renewal may have extended the old deadline.
                if !self.live() {
                    return;
                }
            } else {
                tokio::time::sleep_until(at).await;
            }
        }
    }

    pub fn renew(&self, ttl: Duration) -> Result<(), ClipboardError> {
        let mut clocks = self.0.lock().unwrap();
        let now = tokio::time::Instant::now();
        clocks.check(now)?;
        clocks.lease_until = Some(now + ttl);
        Ok(())
    }

    /// Call after validating a nonempty chunk, or after verifying size and end.
    pub fn record(&self, index: u32, end: u64, complete: bool) -> Result<(), ClipboardError> {
        let mut clocks = self.0.lock().unwrap();
        let now = tokio::time::Instant::now();
        clocks.check(now)?;
        let file = clocks.files.entry(index).or_default();
        if end > file.high_water || (complete && !file.complete) {
            file.high_water = file.high_water.max(end);
            file.complete |= complete;
            clocks.idle_until = now + clipboard::PASTE_IDLE_TIMEOUT;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct PasteLease {
    pub ended: CancellationToken,
    pub aborted: CancellationToken,
    commit: Arc<OnceLock<(String, Arc<PasteActivity>)>>,
}

impl PasteLease {
    pub fn new() -> Self {
        let aborted = CancellationToken::new();
        Self {
            ended: aborted.child_token(),
            aborted,
            commit: Arc::new(OnceLock::new()),
        }
    }

    pub fn commit(&self, paste_id: String, ttl: Option<Duration>) {
        assert!(
            self.commit
                .set((paste_id, Arc::new(PasteActivity::new(ttl))))
                .is_ok(),
            "a paste lease can only be committed once"
        );
    }

    pub fn fail(&self, error: ClipboardError) {
        self.activity()
            .0
            .lock()
            .unwrap()
            .failure
            .get_or_insert(error);
        self.aborted.cancel();
    }

    pub fn activity(&self) -> &Arc<PasteActivity> {
        &self.commit.get().expect("committed paste lease").1
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub fn id(&self) -> Option<String> {
        self.commit.get().map(|(id, _)| id.clone())
    }
}

type VisibilityCheck = tokio::sync::OnceCell<Result<(), ClipboardError>>;

#[cfg(any(target_os = "android", test))]
type InstallReply = oneshot::Sender<Result<(), ClipboardError>>;

pub(crate) struct DelayedEntry {
    installation: Mutex<Option<oneshot::Receiver<Result<(), ClipboardError>>>>,
    visibility: Mutex<std::sync::Weak<VisibilityCheck>>,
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
            installation: Mutex::default(),
            visibility: Mutex::default(),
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

    // A host that queues a conditional write must bind its receipt before
    // publishing the work. The receiver survives even an immediate reply.
    #[cfg(any(target_os = "android", test))]
    fn defer_install(&self) -> InstallReply {
        let (reply, receipt) = oneshot::channel();
        *self.installation.lock().unwrap() = Some(receipt);
        reply
    }

    pub(crate) fn take_install_receipt(
        &self,
    ) -> Option<oneshot::Receiver<Result<(), ClipboardError>>> {
        self.installation.lock().unwrap().take()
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
                .is_some_and(|lease| !lease.ended.is_cancelled() && lease.activity().live());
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

    // Only overlap shares proof: a remote revoke need not have reached the
    // local ledger yet. Never reuse a completed answer, even during a paste.
    pub(crate) async fn check_visibility(
        &self,
        check: impl Future<Output = Result<(), ClipboardError>>,
    ) -> Result<(), ClipboardError> {
        self.apply_retained(|| Ok(()))?;
        let flight = {
            let mut slot = self.visibility.lock().unwrap();
            match slot.upgrade() {
                Some(active) if active.get().is_none() => active,
                _ => {
                    let active = Arc::new(VisibilityCheck::new());
                    *slot = Arc::downgrade(&active);
                    active
                }
            }
        };
        let result = *flight.get_or_init(|| check).await;
        self.apply_retained(|| result)
    }

    pub fn set_paste(&self, lease: PasteLease) {
        *self.visibility.lock().unwrap() = std::sync::Weak::new();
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
        let file_cancel = self.files_cancel();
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
                activity: match paste {
                    Some(lease) => lease.activity().clone(),
                    None => Arc::new(PasteActivity::new(Some(clipboard::PASTE_TIMEOUT))),
                },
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

    pub fn files_cancel(&self) -> CancellationToken {
        self.permit.source_file_cancel.lock().unwrap().clone()
    }

    pub fn permit_cancel(&self) -> CancellationToken {
        self.source_cancel.clone()
    }
}

pub(crate) struct FileAccess {
    pub entry: Arc<DelayedEntry>,
    pub activity: Arc<PasteActivity>,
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
            _ = self.activity.expired() => {},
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
            } else if let Err(error) = self.activity.check() {
                Err(error)
            } else if self.entry.retired.is_cancelled()
                || self
                    .paste
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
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
pub use windows::copy_local_only_secret_text;
#[cfg(target_os = "windows")]
pub(crate) use windows::{RelayHost, capability, current_capability};

#[cfg(all(target_os = "linux", not(test)))]
pub(crate) use crate::linux_clipboard::RelayHost;

#[cfg(all(not(any(target_os = "windows", target_os = "linux")), not(test)))]
pub(crate) struct RelayHost;
#[cfg(all(not(any(target_os = "windows", target_os = "linux")), not(test)))]
impl RelayHost {
    #[cfg(not(target_os = "android"))]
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
        defer_next: Option<oneshot::Sender<InstallReply>>,
        requests: mpsc::Sender<RenderRequest>,
        changes: watch::Sender<Snapshot>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    }

    #[derive(Clone)]
    pub(crate) struct TestClipboardController {
        inner: Arc<Mutex<Inner>>,
    }

    impl TestClipboardController {
        pub(crate) fn defer_next_install(&self) -> oneshot::Receiver<InstallReply> {
            let (send, receive) = oneshot::channel();
            self.inner.lock().unwrap().defer_next = Some(send);
            receive
        }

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
                defer_next: None,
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
            if let Some(send) = inner.defer_next.take() {
                return send
                    .send(entry.defer_install())
                    .map_err(|_| ClipboardError::Stopped);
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

#[cfg(any(target_os = "android", test))]
mod android {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    #[cfg(target_os = "android")]
    use crate::native_client::android_clipboard::{
        self as bridge, ClipboardSnapshot, ClipboardWriteResult,
    };

    // B1 exposes its JNI DTOs only on Android. Host tests use the same state
    // machine and a typed in-memory backend without linking the Android module.
    #[cfg(all(test, not(target_os = "android")))]
    use tests::{ClipboardSnapshot, ClipboardWriteResult};

    trait Backend: Send + Sync + 'static {
        fn allocate(&self) -> Option<u64>;
        fn started(&self, generation: u64);
        fn stopped(&self, generation: u64);
        fn is_current(&self, generation: u64) -> bool;
        fn subscribe(&self) -> watch::Receiver<Option<u64>>;
        fn read(&self, generation: u64) -> ClipboardSnapshot;
        fn write(
            &self,
            generation: u64,
            text: &str,
            expected: Option<&str>,
        ) -> ClipboardWriteResult;
    }

    #[cfg(target_os = "android")]
    struct Platform;

    #[cfg(target_os = "android")]
    impl Backend for Platform {
        fn allocate(&self) -> Option<u64> {
            bridge::allocate_clipboard_session_generation()
        }

        fn started(&self, generation: u64) {
            bridge::notify_clipboard_session_started(generation);
        }

        fn stopped(&self, generation: u64) {
            bridge::notify_clipboard_session_stopped(generation);
        }

        fn is_current(&self, generation: u64) -> bool {
            bridge::is_current(generation)
        }

        fn subscribe(&self) -> watch::Receiver<Option<u64>> {
            bridge::subscribe_changes()
        }

        fn read(&self, generation: u64) -> ClipboardSnapshot {
            bridge::read_clipboard_snapshot(generation)
        }

        fn write(
            &self,
            generation: u64,
            text: &str,
            expected: Option<&str>,
        ) -> ClipboardWriteResult {
            bridge::write_remote_clipboard(generation, text, expected)
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    enum Baseline {
        #[default]
        Unknown,
        KnownEmpty,
        KnownItem(String),
    }

    impl Baseline {
        fn expected_item_id(&self) -> Option<&str> {
            match self {
                Self::KnownItem(id) => Some(id),
                // Unknown cannot authorize replacement of an existing item.
                // Kotlin accepts None only against a readable empty clipboard.
                Self::Unknown | Self::KnownEmpty => None,
            }
        }
    }

    struct PendingWrite {
        reply: InstallReply,
        entry: Arc<DelayedEntry>,
        generation: u64,
        baseline: Baseline,
        text: String,
    }

    enum WriteEffect {
        Replaced,
        Deferred,
        Complete {
            reply: InstallReply,
            displaced: Option<Arc<DelayedEntry>>,
            result: Result<(), ClipboardError>,
        },
    }

    struct State {
        snapshot: Snapshot,
        baseline: Baseline,
        local_text: Option<String>,
        installed: Option<Arc<DelayedEntry>>,
        pending: Option<PendingWrite>,
    }

    impl State {
        fn new() -> Self {
            Self {
                snapshot: Snapshot {
                    revision: HostRevision(0),
                    formats: vec![],
                    owned: false,
                },
                baseline: Baseline::Unknown,
                local_text: None,
                installed: None,
                pending: None,
            }
        }

        fn publish(
            &mut self,
            snapshots: &watch::Sender<Snapshot>,
            formats: Vec<Format>,
            owned: bool,
        ) {
            self.snapshot = Snapshot {
                revision: HostRevision(self.snapshot.revision.0 + 1),
                formats,
                owned,
            };
            snapshots.send_replace(self.snapshot.clone());
        }

        // The caller retires the displaced entry after releasing the host state
        // lock (entry authorization takes its own lock before entering host state).
        fn observe(
            &mut self,
            current: ClipboardSnapshot,
            snapshots: &watch::Sender<Snapshot>,
        ) -> Option<Arc<DelayedEntry>> {
            let (baseline, text, owned) = match current {
                ClipboardSnapshot::RelayableText { item_id, text } => {
                    let text = clipboard::validate_text(&text).is_ok().then_some(text);
                    (Baseline::KnownItem(item_id), text, false)
                }
                ClipboardSnapshot::ChangedNonRelayable { item_id, reason } => {
                    tracing::debug!(?reason, "Android clipboard item withheld");
                    (Baseline::KnownItem(item_id), None, false)
                }
                ClipboardSnapshot::MioCubeOwned { item_id } => {
                    (Baseline::KnownItem(item_id), None, true)
                }
                ClipboardSnapshot::Empty => (Baseline::KnownEmpty, None, false),
                ClipboardSnapshot::Unreadable { reason } => {
                    tracing::debug!(%reason, "Android clipboard unreadable");
                    return None;
                }
            };
            if self.baseline == baseline {
                return None;
            }
            if self.baseline == Baseline::Unknown && baseline == Baseline::KnownEmpty {
                // Both baselines allow a write only into a confirmed empty clip.
                self.baseline = baseline;
                return None;
            }
            self.baseline = baseline;
            let formats = if text.is_some() || owned {
                vec![Format::PlainUtf8]
            } else {
                vec![]
            };
            self.local_text = text;
            self.pending = None;
            self.publish(snapshots, formats, owned);
            self.installed.take()
        }

        fn is_installed(&self, entry: &Arc<DelayedEntry>) -> bool {
            self.installed
                .as_ref()
                .is_some_and(|installed| Arc::ptr_eq(installed, entry))
        }

        fn install_text(
            &mut self,
            entry: Arc<DelayedEntry>,
            expected: HostRevision,
            generation: u64,
            text: String,
        ) -> Result<(), ClipboardError> {
            if expected != self.snapshot.revision {
                return Err(ClipboardError::SnapshotChanged);
            }
            self.pending = Some(PendingWrite {
                reply: entry.defer_install(),
                entry,
                generation,
                baseline: self.baseline.clone(),
                text,
            });
            Ok(())
        }

        fn forget_installation(&mut self) -> Option<Arc<DelayedEntry>> {
            self.pending = None;
            self.installed.take()
        }
    }

    struct Session<B: Backend> {
        backend: B,
        generation: u64,
        started: AtomicBool,
        stop: CancellationToken,
    }

    impl<B: Backend> Session<B> {
        fn prepare(backend: B) -> Result<Self, ClipboardError> {
            let generation = backend.allocate().ok_or(ClipboardError::Unavailable)?;
            Ok(Self {
                backend,
                generation,
                started: AtomicBool::new(false),
                stop: CancellationToken::new(),
            })
        }

        fn activate(&self) {
            self.started.store(true, Ordering::Release);
            self.backend.started(self.generation);
        }

        fn stop(&self) {
            self.stop.cancel();
            if self.started.swap(false, Ordering::AcqRel) {
                self.backend.stopped(self.generation);
            }
        }

        fn is_current(&self) -> bool {
            !self.stop.is_cancelled() && self.backend.is_current(self.generation)
        }

        fn on_change(
            &self,
            generation: Option<u64>,
            state: &Mutex<State>,
            snapshots: &watch::Sender<Snapshot>,
            rendered: &dyn Fn(Result<(), ClipboardError>),
        ) -> bool {
            match generation {
                None => false,
                Some(_) if !self.is_current() => false,
                Some(generation) if generation != self.generation => true,
                Some(_) => self.refresh(state, snapshots, rendered),
            }
        }

        fn refresh(
            &self,
            state: &Mutex<State>,
            snapshots: &watch::Sender<Snapshot>,
            rendered: &dyn Fn(Result<(), ClipboardError>),
        ) -> bool {
            if !self.is_current() {
                return false;
            }
            let candidate = state
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .map(|p| p.entry.clone());
            if let Some(entry) = candidate {
                let attempt = entry.apply(|| {
                    let mut state = state.lock().unwrap();
                    let Some(pending) = state.pending.as_ref().filter(|p| Arc::ptr_eq(&p.entry, &entry)) else {
                        // A newer remote installation replaced this candidate.
                        return Ok(WriteEffect::Replaced);
                    };
                    if pending.generation != self.generation || !self.is_current() {
                        return Err(ClipboardError::Stopped);
                    }
                    // Keep the entry permit live through the main-thread compare and write.
                    // Installations cannot change the pending baseline during this call.
                    let result = self.backend.write(
                        pending.generation,
                        &pending.text,
                        pending.baseline.expected_item_id(),
                    );
                    match result {
                        ClipboardWriteResult::Written { item_id } => {
                            let pending = state.pending.take().unwrap();
                            let displaced = state.installed.replace(pending.entry);
                            state.baseline = Baseline::KnownItem(item_id);
                            state.local_text = None;
                            state.publish(snapshots, vec![Format::PlainUtf8], true);
                            Ok(WriteEffect::Complete {
                                reply: pending.reply,
                                displaced,
                                result: Ok(()),
                            })
                        }
                        ClipboardWriteResult::DeferredUnfocused => {
                            tracing::debug!("Android remote clipboard write deferred: unfocused");
                            Ok(WriteEffect::Deferred)
                        }
                        ClipboardWriteResult::SkippedLocalChanged {
                            current: ClipboardSnapshot::Unreadable { reason },
                        } => {
                            tracing::debug!(%reason, "Android remote clipboard write deferred: unreadable");
                            Ok(WriteEffect::Deferred)
                        }
                        ClipboardWriteResult::SkippedLocalChanged { current } => {
                            let pending = state.pending.take().unwrap();
                            let displaced = state.observe(current, snapshots);
                            Ok(WriteEffect::Complete {
                                reply: pending.reply,
                                displaced,
                                result: Err(ClipboardError::SnapshotChanged),
                            })
                        }
                        ClipboardWriteResult::Failed { reason } => {
                            tracing::warn!(%reason, "Android remote clipboard write failed");
                            Ok(WriteEffect::Complete {
                                reply: state.pending.take().unwrap().reply,
                                displaced: None,
                                result: Err(ClipboardError::Unavailable),
                            })
                        }
                    }
                });
                match attempt {
                    Ok(WriteEffect::Complete {
                        reply,
                        displaced,
                        result,
                    }) => {
                        if let Some(previous) = displaced {
                            previous.detach();
                        }
                        if self.is_current() {
                            let _ = reply.send(result);
                            if result.is_ok() {
                                rendered(Ok(()));
                            }
                        }
                        return self.is_current();
                    }
                    Ok(WriteEffect::Replaced) => {}
                    Ok(WriteEffect::Deferred) => return self.is_current(),
                    Err(error) => {
                        let mut state = state.lock().unwrap();
                        if let Some(pending) =
                            state.pending.take_if(|p| Arc::ptr_eq(&p.entry, &entry))
                        {
                            let _ = pending.reply.send(Err(error));
                        }
                    }
                }
            }
            if !self.is_current() {
                return false;
            }
            let current = self.backend.read(self.generation);
            if !self.is_current() {
                return false;
            }
            let displaced = state.lock().unwrap().observe(current, snapshots);
            if let Some(entry) = displaced {
                entry.retire();
            }
            true
        }
    }

    impl<B: Backend> Drop for Session<B> {
        fn drop(&mut self) {
            self.stop();
        }
    }

    // Both the host and the worker can initiate shutdown. The worker's guard
    // also unregisters the listener on task cancellation or an unwinding exit.
    struct WorkerSession<B: Backend>(Arc<Session<B>>);

    impl<B: Backend> Drop for WorkerSession<B> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }

    struct AndroidHost<B: Backend> {
        session: Arc<Session<B>>,
        state: Arc<Mutex<State>>,
        observations: Mutex<Option<watch::Sender<Snapshot>>>,
        requests: mpsc::Sender<RenderRequest>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
        write_ready: Arc<Notify>,
    }

    impl<B: Backend> AndroidHost<B> {
        fn prepare(
            backend: B,
            requests: mpsc::Sender<RenderRequest>,
            rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
        ) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), ClipboardError> {
            let session = Arc::new(Session::prepare(backend)?);
            let state = State::new();
            let (snapshots, observer) = watch::channel(state.snapshot.clone());
            let host = Arc::new(Self {
                session,
                state: Arc::new(Mutex::new(state)),
                observations: Mutex::new(Some(snapshots)),
                requests,
                rendered,
                write_ready: Arc::new(Notify::new()),
            });
            Ok((host, observer))
        }
    }

    impl<B: Backend> Drop for AndroidHost<B> {
        fn drop(&mut self) {
            self.session.stop();
        }
    }

    impl<B: Backend> ClipboardHost for AndroidHost<B> {
        fn start_session(&self) {
            let snapshots = self
                .observations
                .lock()
                .unwrap()
                .take()
                .expect("start clipboard host once");
            self.session.activate();
            let worker = WorkerSession(self.session.clone());
            let mut changes = worker.0.backend.subscribe();
            let write_ready = self.write_ready.clone();
            let state = self.state.clone();
            let rendered = self.rendered.clone();
            tokio::spawn(async move {
                let worker = worker;
                let session = &worker.0;
                let mut generation = Some(session.generation);
                loop {
                    let session = Arc::clone(session);
                    let (state, snapshots, rendered) =
                        (state.clone(), snapshots.clone(), rendered.clone());
                    let result = tokio::task::spawn_blocking(move || {
                        session.on_change(generation, &state, &snapshots, &*rendered)
                    })
                    .await;
                    if !matches!(result, Ok(true)) {
                        break;
                    }
                    generation = tokio::select! {
                        biased;
                        _ = worker.0.stop.cancelled() => break,
                        result = changes.changed() => {
                            if result.is_err() { break; }
                            *changes.borrow_and_update()
                        }
                        _ = write_ready.notified() => Some(worker.0.generation),
                    };
                }
                worker.0.stop();
                let installed = state.lock().unwrap().forget_installation();
                if let Some(entry) = installed {
                    entry.retire();
                }
            });
        }

        fn stop_session(&self) {
            self.session.stop();
        }

        fn is_available(&self) -> bool {
            // Before activation the host has not attempted to acquire the session yet.
            !self.session.stop.is_cancelled()
                && (!self.session.started.load(Ordering::Acquire) || self.session.is_current())
        }

        fn observed(&self) -> Snapshot {
            self.state.lock().unwrap().snapshot.clone()
        }

        fn still_current(&self, revision: HostRevision) -> bool {
            self.session.is_current() && self.observed().revision == revision
        }

        fn formats(&self) -> Vec<Format> {
            vec![Format::PlainUtf8]
        }

        fn read_if_current(&self, request: SourceRead) -> ClipboardFuture<'_, Vec<u8>> {
            Box::pin(async move {
                request.permit.apply(|| {
                    if request.cancel.is_cancelled() || !self.session.is_current() {
                        return Err(ClipboardError::Gone);
                    }
                    let state = self.state.lock().unwrap();
                    if state.snapshot.owned || state.snapshot.revision != request.revision {
                        return Err(ClipboardError::SnapshotChanged);
                    }
                    if request.format != Format::PlainUtf8 {
                        return Err(ClipboardError::Unsupported);
                    }
                    state
                        .local_text
                        .as_ref()
                        .map(|s| s.as_bytes().to_vec())
                        .ok_or(ClipboardError::Gone)
                })
            })
        }

        fn pin_file_selection(
            &self,
            _: HostRevision,
        ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>> {
            Box::pin(async { Err(ClipboardError::Unsupported) })
        }

        fn install_delayed(
            &self,
            entry: Arc<DelayedEntry>,
            expected: HostRevision,
            formats: Vec<Format>,
        ) -> ClipboardFuture<'_, ()> {
            Box::pin(async move {
                entry.apply(|| {
                    let state = self.state.lock().unwrap();
                    if !self.session.is_current() {
                        return Err(ClipboardError::Stopped);
                    }
                    if !formats.contains(&Format::PlainUtf8) {
                        return Err(ClipboardError::Unsupported);
                    }
                    if state.snapshot.revision != expected {
                        return Err(ClipboardError::SnapshotChanged);
                    }
                    Ok(())
                })?;
                // Until the body is usable, the candidate belongs only to this
                // future. Cancellation cannot erase another pending write.
                let fetch = async {
                    let (reply, result) = oneshot::channel();
                    self.requests
                        .send(RenderRequest::Format {
                            entry: entry.clone(),
                            format: Format::PlainUtf8,
                            retained: false,
                            deadline: entry
                                .deadline()
                                .min(Instant::now() + clipboard::OPERATION_TIMEOUT),
                            reply,
                        })
                        .await
                        .map_err(|_| ClipboardError::Stopped)?;
                    result.await.map_err(|_| ClipboardError::Stopped)?
                };
                let bytes = tokio::select! {
                    biased;
                    _ = self.session.stop.cancelled() => return Err(ClipboardError::Stopped),
                    _ = entry.cancel.cancelled() => return Err(ClipboardError::Gone),
                    result = fetch => result?,
                };
                let text = String::from_utf8(bytes).map_err(|_| ClipboardError::Protocol)?;
                clipboard::validate_text(&text)?;
                entry.apply(|| {
                    let mut state = self.state.lock().unwrap();
                    if !self.session.is_current() {
                        return Err(ClipboardError::Stopped);
                    }
                    state.install_text(entry.clone(), expected, self.session.generation, text)
                })?;
                self.write_ready.notify_one();
                Ok(())
            })
        }

        fn clear_retired(&self) {
            let (installed, pending) = {
                let state = self.state.lock().unwrap();
                (
                    state.installed.clone(),
                    state.pending.as_ref().map(|p| p.entry.clone()),
                )
            };
            if let Some(entry) = installed
                && entry.apply(|| Ok(())).is_err()
            {
                let mut state = self.state.lock().unwrap();
                if state.is_installed(&entry) {
                    state.installed = None;
                }
            }
            if let Some(entry) = pending
                && entry.apply(|| Ok(())).is_err()
            {
                self.state
                    .lock()
                    .unwrap()
                    .pending
                    .take_if(|p| Arc::ptr_eq(&p.entry, &entry));
            }
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.session.stop();
                let installed = self.state.lock().unwrap().forget_installation();
                if let Some(entry) = installed {
                    entry.retire();
                }
            })
        }
    }

    #[cfg(target_os = "android")]
    pub(super) fn prepare_host(
        requests: mpsc::Sender<RenderRequest>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<dyn ClipboardHost>, watch::Receiver<Snapshot>), ClipboardError> {
        let (host, changes) = AndroidHost::prepare(Platform, requests, rendered)?;
        Ok((host, changes))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor};
        use crate::service_policy::{ServiceAction, ServiceLedger, ServiceRule};
        use p2panda_auth::{
            Access, GroupsExtensionArgs,
            group::{GroupAction, GroupMember},
        };
        use p2panda_core::{Header, SigningKey};

        #[cfg(target_os = "android")]
        use bridge::ClipboardNonRelayableReason;

        #[cfg(not(target_os = "android"))]
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub(super) enum ClipboardSnapshot {
            RelayableText {
                item_id: String,
                text: String,
            },
            ChangedNonRelayable {
                item_id: String,
                reason: ClipboardNonRelayableReason,
            },
            MioCubeOwned {
                item_id: String,
            },
            Empty,
            Unreadable {
                reason: String,
            },
        }

        #[cfg(not(target_os = "android"))]
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(super) enum ClipboardNonRelayableReason {
            Sensitive,
            LocalSecret,
            NonPlainText,
        }

        #[cfg(not(target_os = "android"))]
        pub(super) enum ClipboardWriteResult {
            Written { item_id: String },
            SkippedLocalChanged { current: ClipboardSnapshot },
            DeferredUnfocused,
            Failed { reason: String },
        }

        #[derive(Clone)]
        struct Fake(Arc<Mutex<FakeState>>);

        struct FakeState {
            next: u64,
            active: Option<u64>,
            changes: watch::Sender<Option<u64>>,
            stopped: Vec<u64>,
            focused: bool,
            clip: ClipboardSnapshot,
            reads: usize,
            attempts: Vec<(u64, String, Option<String>)>,
            writes: usize,
            fail_write: bool,
        }

        impl Fake {
            fn new() -> Self {
                Self(Arc::new(Mutex::new(FakeState {
                    next: 1,
                    active: None,
                    changes: watch::channel(None).0,
                    stopped: vec![],
                    focused: true,
                    clip: ClipboardSnapshot::Empty,
                    reads: 0,
                    attempts: vec![],
                    writes: 0,
                    fail_write: false,
                })))
            }

            fn set_clip(&self, clip: ClipboardSnapshot) {
                self.0.lock().unwrap().clip = clip;
            }

            fn focus(&self, focused: bool) {
                self.0.lock().unwrap().focused = focused;
            }
        }

        impl Backend for Fake {
            fn allocate(&self) -> Option<u64> {
                let mut fake = self.0.lock().unwrap();
                let generation = fake.next;
                fake.next += 1;
                Some(generation)
            }

            fn started(&self, generation: u64) {
                let mut fake = self.0.lock().unwrap();
                fake.active = Some(generation);
                fake.changes.send_replace(Some(generation));
            }

            fn stopped(&self, generation: u64) {
                let mut fake = self.0.lock().unwrap();
                fake.stopped.push(generation);
                if fake.active == Some(generation) {
                    fake.active = None;
                    fake.changes.send_replace(None);
                }
            }

            fn is_current(&self, generation: u64) -> bool {
                self.0.lock().unwrap().active == Some(generation)
            }

            fn subscribe(&self) -> watch::Receiver<Option<u64>> {
                self.0.lock().unwrap().changes.subscribe()
            }

            fn read(&self, generation: u64) -> ClipboardSnapshot {
                let mut fake = self.0.lock().unwrap();
                assert_eq!(fake.active, Some(generation));
                fake.reads += 1;
                if fake.focused {
                    fake.clip.clone()
                } else {
                    unreadable()
                }
            }

            fn write(
                &self,
                generation: u64,
                text: &str,
                expected: Option<&str>,
            ) -> ClipboardWriteResult {
                let mut fake = self.0.lock().unwrap();
                if fake.active != Some(generation) {
                    return ClipboardWriteResult::Failed {
                        reason: "inactive".into(),
                    };
                }
                fake.attempts
                    .push((generation, text.into(), expected.map(str::to_owned)));
                if !fake.focused {
                    return ClipboardWriteResult::DeferredUnfocused;
                }
                let matches = match &fake.clip {
                    ClipboardSnapshot::RelayableText { item_id, .. }
                    | ClipboardSnapshot::ChangedNonRelayable { item_id, .. }
                    | ClipboardSnapshot::MioCubeOwned { item_id } => {
                        expected == Some(item_id.as_str())
                    }
                    ClipboardSnapshot::Empty => expected.is_none(),
                    ClipboardSnapshot::Unreadable { .. } => false,
                };
                if !matches {
                    return ClipboardWriteResult::SkippedLocalChanged {
                        current: fake.clip.clone(),
                    };
                }
                if std::mem::take(&mut fake.fail_write) {
                    return ClipboardWriteResult::Failed {
                        reason: "system write".into(),
                    };
                }
                fake.writes += 1;
                let item_id = format!("mio-{}", fake.writes);
                fake.clip = ClipboardSnapshot::MioCubeOwned {
                    item_id: item_id.clone(),
                };
                ClipboardWriteResult::Written { item_id }
            }
        }

        fn copied(item_id: &str, text: &str) -> ClipboardSnapshot {
            ClipboardSnapshot::RelayableText {
                item_id: item_id.into(),
                text: text.into(),
            }
        }

        fn unreadable() -> ClipboardSnapshot {
            ClipboardSnapshot::Unreadable {
                reason: "no read access".into(),
            }
        }

        struct Fixture {
            worker: WorkerSession<Fake>,
            state: Mutex<State>,
            snapshots: watch::Sender<Snapshot>,
            observer: watch::Receiver<Snapshot>,
            renders: Mutex<Vec<Result<(), ClipboardError>>>,
            fake: Fake,
        }

        impl Fixture {
            fn new(fake: Fake) -> Self {
                let session = Arc::new(Session::prepare(fake.clone()).unwrap());
                session.activate();
                let state = State::new();
                let (snapshots, observer) = watch::channel(state.snapshot.clone());
                Self {
                    worker: WorkerSession(session),
                    state: Mutex::new(state),
                    snapshots,
                    observer,
                    renders: Mutex::new(vec![]),
                    fake,
                }
            }

            fn wake(&self, generation: Option<u64>) -> bool {
                self.worker
                    .0
                    .on_change(generation, &self.state, &self.snapshots, &|result| {
                        self.renders.lock().unwrap().push(result);
                    })
            }

            fn refresh(&self) {
                assert!(self.wake(Some(self.worker.0.generation)));
            }

            fn queue(&self, text: &str) -> oneshot::Receiver<Result<(), ClipboardError>> {
                let permit = Arc::new(PeerPermit::companion_local());
                let entry = Arc::new(DelayedEntry::new(
                    EntryRef {
                        source: permit.peer,
                        version: clipboard::EntryVersion {
                            instance: 1,
                            generation: 1,
                        },
                    },
                    Instant::now() + clipboard::ENTRY_TTL,
                    permit,
                ));
                let mut state = self.state.lock().unwrap();
                let expected = state.snapshot.revision;
                state
                    .install_text(
                        entry.clone(),
                        expected,
                        self.worker.0.generation,
                        text.into(),
                    )
                    .unwrap();
                entry.take_install_receipt().unwrap()
            }
        }

        #[tokio::test]
        async fn fetch_failure_and_cancellation_never_install_a_candidate() {
            let fake = Fake::new();
            fake.set_clip(copied("original", "local"));
            let (requests, mut renders) = mpsc::channel(1);
            let (host, _) = AndroidHost::prepare(fake, requests, Arc::new(|_| panic!())).unwrap();
            host.session.activate();
            host.session.refresh(
                &host.state,
                host.observations.lock().unwrap().as_ref().unwrap(),
                &|_| panic!(),
            );
            let revision = host.observed().revision;
            let permit = Arc::new(PeerPermit::companion_local());
            let entry = Arc::new(DelayedEntry::new(
                EntryRef {
                    source: permit.peer,
                    version: clipboard::EntryVersion {
                        instance: 1,
                        generation: 1,
                    },
                },
                Instant::now() + clipboard::ENTRY_TTL,
                permit,
            ));
            let install = || host.install_delayed(entry.clone(), revision, vec![Format::PlainUtf8]);
            let mut first = install();
            assert!(futures_util::poll!(&mut first).is_pending());
            let RenderRequest::Format { reply, .. } = renders.recv().await.unwrap() else {
                panic!()
            };
            reply.send(Err(ClipboardError::Transport)).unwrap();
            assert_eq!(first.await, Err(ClipboardError::Transport));
            assert!(host.state.lock().unwrap().installed.is_none());
            assert_eq!(
                host.state.lock().unwrap().local_text.as_deref(),
                Some("local")
            );
            let mut invalid = install();
            assert!(futures_util::poll!(&mut invalid).is_pending());
            let RenderRequest::Format { reply, .. } = renders.recv().await.unwrap() else {
                panic!()
            };
            reply.send(Ok(vec![0xff])).unwrap();
            assert_eq!(invalid.await, Err(ClipboardError::Protocol));
            assert!(host.state.lock().unwrap().pending.is_none());
            let mut retry = install();
            assert!(futures_util::poll!(&mut retry).is_pending());
            let RenderRequest::Format { reply, .. } = renders.recv().await.unwrap() else {
                panic!()
            };
            reply.send(Ok(b"remote".to_vec())).unwrap();
            retry.await.unwrap();
            let mut stopped = install();
            assert!(futures_util::poll!(&mut stopped).is_pending());
            host.stop_session();
            assert_eq!(stopped.await, Err(ClipboardError::Stopped));
            let state = host.state.lock().unwrap();
            let pending = state.pending.as_ref().unwrap();
            assert_eq!(pending.text, "remote");
            assert_eq!(pending.baseline, Baseline::KnownItem("original".into()));
        }

        #[test]
        fn failed_write_preserves_the_local_source_and_retries_the_same_baseline() {
            let f = Fixture::new(Fake::new());
            f.fake.set_clip(copied("original", "local"));
            f.refresh();
            f.fake.0.lock().unwrap().fail_write = true;
            let mut failed = f.queue("remote");
            assert!(f.state.lock().unwrap().installed.is_none());
            f.refresh();
            assert_eq!(failed.try_recv().unwrap(), Err(ClipboardError::Unavailable));
            {
                let state = f.state.lock().unwrap();
                assert_eq!(state.local_text.as_deref(), Some("local"));
                assert!(state.installed.is_none() && state.pending.is_none());
            }
            let mut retry = f.queue("remote");
            f.refresh();
            assert_eq!(retry.try_recv().unwrap(), Ok(()));
            assert_eq!(f.fake.0.lock().unwrap().writes, 1);
            assert!(f.state.lock().unwrap().installed.is_some());
        }

        #[test]
        fn stream_paste_advances_the_baseline_but_user_copy_of_same_text_is_new() {
            let f = Fixture::new(Fake::new());
            f.fake.set_clip(copied("prior", "local"));
            f.refresh();
            // The input bridge marks temporary clips as local-only, not relay-owned.
            f.fake.set_clip(ClipboardSnapshot::ChangedNonRelayable {
                item_id: "input".into(),
                reason: ClipboardNonRelayableReason::LocalSecret,
            });
            f.refresh();
            {
                let state = f.state.lock().unwrap();
                assert_eq!(state.snapshot.revision, HostRevision(2));
                assert!(!state.snapshot.owned && state.snapshot.formats.is_empty());
                assert!(state.local_text.is_none() && state.installed.is_none());
            }
            f.fake.set_clip(copied("user", "abc"));
            f.refresh();
            let state = f.state.lock().unwrap();
            assert_eq!(state.snapshot.revision, HostRevision(3));
            assert_eq!(state.local_text.as_deref(), Some("abc"));
            assert_eq!(state.snapshot.formats, vec![Format::PlainUtf8]);
        }

        #[test]
        fn equal_text_is_published_for_each_distinct_item() {
            let mut f = Fixture::new(Fake::new());
            for (item_id, revision) in [("i1", 1), ("i2", 2)] {
                f.fake.set_clip(copied(item_id, "hello"));
                f.refresh();
                assert!(f.observer.has_changed().unwrap());
                assert_eq!(
                    f.observer.borrow_and_update().revision,
                    HostRevision(revision)
                );
                assert_eq!(f.state.lock().unwrap().local_text.as_deref(), Some("hello"));
                f.refresh();
                assert!(!f.observer.has_changed().unwrap());
            }
        }

        #[test]
        fn a_new_non_relayable_item_wins_over_the_deferred_write() {
            for reason in [
                ClipboardNonRelayableReason::Sensitive,
                ClipboardNonRelayableReason::LocalSecret,
                ClipboardNonRelayableReason::NonPlainText,
            ] {
                let f = Fixture::new(Fake::new());
                f.fake.set_clip(copied("i1", "local"));
                f.refresh();
                f.fake.focus(false);
                let mut receipt = f.queue("remote-1");
                f.refresh();
                assert!(f.state.lock().unwrap().pending.is_some());
                let private = ClipboardSnapshot::ChangedNonRelayable {
                    item_id: "i2".into(),
                    reason,
                };
                f.fake.set_clip(private.clone());
                f.fake.focus(true);
                f.refresh();

                let fake = f.fake.0.lock().unwrap();
                assert_eq!(fake.attempts.len(), 2);
                assert_eq!(fake.attempts[1].2.as_deref(), Some("i1"));
                assert_eq!(fake.writes, 0);
                assert_eq!(fake.clip, private);
                let state = f.state.lock().unwrap();
                assert_eq!(state.baseline, Baseline::KnownItem("i2".into()));
                assert!(state.pending.is_none());
                assert!(state.local_text.is_none());
                assert!(state.snapshot.formats.is_empty());
                assert_eq!(
                    receipt.try_recv().unwrap(),
                    Err(ClipboardError::SnapshotChanged)
                );
            }
        }

        #[test]
        fn unchanged_baseline_accepts_latest_deferred_write_without_echo() {
            let mut f = Fixture::new(Fake::new());
            f.fake.set_clip(copied("i1", "local"));
            f.refresh();
            f.fake.focus(false);
            f.queue("remote-1");
            f.refresh();
            let mut receipt = f.queue("remote-2");
            f.refresh();
            assert!(receipt.try_recv().is_err());
            f.fake.focus(true);
            f.refresh();
            assert!(f.observer.borrow_and_update().owned);
            assert_eq!(receipt.try_recv().unwrap(), Ok(()));
            f.refresh();
            assert!(!f.observer.has_changed().unwrap());
            let state = f.state.lock().unwrap();
            assert!(state.local_text.is_none());
            assert!(state.pending.is_none());
            assert_eq!(state.baseline, Baseline::KnownItem("mio-1".into()));
            let fake = f.fake.0.lock().unwrap();
            assert_eq!(fake.writes, 1);
            assert_eq!(fake.attempts[2], (1, "remote-2".into(), Some("i1".into())));
            assert_eq!(*f.renders.lock().unwrap(), [Ok(())]);
        }

        #[test]
        fn unreadable_clip_never_becomes_an_empty_baseline() {
            let f = Fixture::new(Fake::new());
            f.fake.set_clip(unreadable());
            f.refresh();
            assert_eq!(f.state.lock().unwrap().baseline, Baseline::Unknown);
            f.fake.set_clip(copied("i1", "local"));
            f.refresh();
            f.queue("remote-1");
            f.fake.set_clip(unreadable());
            f.refresh();
            {
                let state = f.state.lock().unwrap();
                assert_eq!(state.baseline, Baseline::KnownItem("i1".into()));
                assert!(state.pending.is_some());
                assert_eq!(f.fake.0.lock().unwrap().writes, 0);
            }
            f.fake.set_clip(ClipboardSnapshot::Empty);
            f.refresh();
            let state = f.state.lock().unwrap();
            assert_eq!(state.baseline, Baseline::KnownEmpty);
            assert!(state.pending.is_none());
            assert_eq!(f.fake.0.lock().unwrap().writes, 0);
        }

        #[test]
        fn unknown_baseline_only_matches_a_readable_empty_clip() {
            let f = Fixture::new(Fake::new());
            f.fake.focus(false);
            f.refresh();
            f.queue("remote-1");
            f.refresh();
            f.fake.focus(true);
            f.fake.set_clip(copied("i1", "copied while unfocused"));
            f.refresh();
            {
                let state = f.state.lock().unwrap();
                assert!(state.pending.is_none());
                assert_eq!(state.local_text.as_deref(), Some("copied while unfocused"));
                assert_eq!(state.baseline, Baseline::KnownItem("i1".into()));
            }
            assert_eq!(f.fake.0.lock().unwrap().attempts[1].2, None);
            assert_eq!(f.fake.0.lock().unwrap().writes, 0);

            let empty = Fixture::new(Fake::new());
            empty.queue("remote-1");
            empty.refresh();
            assert_eq!(empty.fake.0.lock().unwrap().attempts[0].2, None);
            assert_eq!(empty.fake.0.lock().unwrap().writes, 1);
        }

        #[test]
        fn stale_generations_do_not_access_clipboard_and_stop_is_idempotent() {
            let fake = Fake::new();
            let first = Fixture::new(fake.clone());
            let gen1 = first.worker.0.generation;
            assert!(first.wake(Some(gen1 + 1)));
            assert!(!first.observer.has_changed().unwrap());
            assert_eq!(fake.0.lock().unwrap().reads, 0);
            first.refresh();
            first.queue("must not reach clipboard after stop");
            first.worker.0.stop();
            assert_eq!(fake.0.lock().unwrap().stopped, [gen1]);
            assert!(!first.wake(Some(gen1)));
            assert_eq!(fake.0.lock().unwrap().reads, 1);
            assert!(fake.0.lock().unwrap().attempts.is_empty());

            let second = Fixture::new(fake.clone());
            let gen2 = second.worker.0.generation;
            assert!(gen2 > gen1);
            assert!(second.wake(Some(gen1)));
            assert!(!second.observer.has_changed().unwrap());
            assert_eq!(fake.0.lock().unwrap().reads, 1);
            drop(first);
            assert!(fake.is_current(gen2));
            assert!(!second.wake(None));
            drop(second); // worker exit also delivers stop
            assert_eq!(fake.0.lock().unwrap().stopped, [gen1, gen2]);
            assert_eq!(fake.0.lock().unwrap().reads, 1);
        }

        fn two_peers() -> (Arc<ServiceAccess>, Arc<ServiceAccess>, [VerifyingKey; 2]) {
            let root_key = SigningKey::from_bytes(&[4; 32]);
            let local = SigningKey::from_bytes(&[1; 32]);
            let a = SigningKey::from_bytes(&[2; 32]).verifying_key();
            let b = SigningKey::from_bytes(&[3; 32]).verifying_key();
            let root = root_key.verifying_key();
            let provider = local.verifying_key();
            let genesis = Header::builder().build(
                &root_key,
                ManagementExtension {
                    version: 1,
                    log_id: [0; 16],
                    group: GroupsExtensionArgs {
                        group_id: root,
                        dependencies: vec![],
                        action: GroupAction::Create {
                            initial_members: vec![
                                (GroupMember::Individual(root), Access::manage()),
                                (GroupMember::Individual(provider), Access::manage()),
                            ],
                        },
                    },
                },
            );
            let anchor = NetworkAnchor {
                root,
                genesis: genesis.hash(),
            };
            let mut auth = ManagementAuth::new(anchor);
            auth.accept(&genesis.encode()).unwrap();
            for (index, peer) in [a, b].into_iter().enumerate() {
                let add = Header::builder().build(
                    &local,
                    ManagementExtension {
                        version: 1,
                        log_id: [index as u8; 16],
                        group: GroupsExtensionArgs {
                            group_id: root,
                            dependencies: auth.tips(),
                            action: GroupAction::Add {
                                member: GroupMember::Individual(peer),
                                access: Access::read(),
                            },
                        },
                    },
                );
                auth.accept(&add.encode()).unwrap();
            }
            let mut ledger = ServiceLedger::replay(anchor, &auth, &[]).unwrap();
            let mut rule = ServiceRule {
                allowed: [a, b].into(),
                ..Default::default()
            };
            let grant = ledger
                .author(
                    anchor,
                    &auth,
                    &local,
                    ServiceAction::SetRule {
                        provider,
                        service: Service::Clipboard,
                        previous: None,
                        rule: rule.clone(),
                    },
                )
                .unwrap();
            ledger = ledger.merge(anchor, &auth, &[grant]).unwrap();
            let before = Arc::new(ServiceAccess {
                local: provider,
                auth: auth.clone(),
                ledger: ledger.clone(),
            });

            rule.set_peer_allowed(a, false);
            let revoke = ledger
                .author(
                    anchor,
                    &auth,
                    &local,
                    ServiceAction::SetRule {
                        provider,
                        service: Service::Clipboard,
                        previous: ledger.rule(provider, Service::Clipboard).revision,
                        rule,
                    },
                )
                .unwrap();
            let ledger = ledger.merge(anchor, &auth, &[revoke]).unwrap();
            (
                before,
                Arc::new(ServiceAccess {
                    local: provider,
                    auth,
                    ledger,
                }),
                [a, b],
            )
        }

        #[tokio::test]
        async fn revoking_one_peer_keeps_the_other_peer_and_the_listener_live() {
            let (before, after, [a, b]) = two_peers();
            let a = Arc::new(PeerPermit::new(a, before.clone()));
            let b = Arc::new(PeerPermit::new(b, before));
            let fake = Fake::new();
            fake.set_clip(copied("i1", "first"));
            let (requests, _renders) = mpsc::channel(1);
            let (host, mut snapshots) =
                AndroidHost::prepare(fake.clone(), requests, Arc::new(|_| {})).unwrap();
            host.start_session();
            snapshots.changed().await.unwrap();
            let first = snapshots.borrow_and_update().revision;
            let read = |permit, revision| SourceRead {
                revision,
                format: Format::PlainUtf8,
                permit,
                cancel: CancellationToken::new(),
            };
            for permit in [&a, &b] {
                assert_eq!(
                    host.read_if_current(read(permit.clone(), first))
                        .await
                        .unwrap(),
                    b"first"
                );
            }

            // Same permit update used by NativeClipboard::enforce_access.
            assert!(!a.update(&after));
            assert!(b.update(&after));
            let generation = host.session.generation;
            fake.set_clip(copied("i2", "second"));
            fake.0
                .lock()
                .unwrap()
                .changes
                .send_replace(Some(generation));
            snapshots.changed().await.unwrap();
            let second = snapshots.borrow_and_update().revision;
            assert!(second.0 > first.0);
            assert_eq!(
                host.read_if_current(read(a, second)).await,
                Err(ClipboardError::Denied)
            );
            assert_eq!(
                host.read_if_current(read(b, second)).await.unwrap(),
                b"second"
            );
            assert!(fake.is_current(generation));
            assert!(fake.0.lock().unwrap().stopped.is_empty());
            host.stop_session();
            assert_eq!(fake.0.lock().unwrap().stopped, [generation]);
            assert!(!fake.is_current(generation));
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn capability() -> ClipboardCapability {
    #[cfg(target_os = "android")]
    {
        ClipboardCapability {
            formats: vec!["plain_utf8".into()],
            ..ClipboardCapability::available("android")
        }
    }
    #[cfg(all(target_os = "linux", not(test)))]
    {
        crate::linux_clipboard::capability()
    }
    #[cfg(not(any(target_os = "android", all(target_os = "linux", not(test)))))]
    ClipboardCapability::unavailable(std::env::consts::OS, "delayed_clipboard_unavailable")
}

#[cfg(not(target_os = "windows"))]
pub(crate) async fn current_capability() -> ClipboardCapability {
    #[cfg(all(target_os = "linux", not(test)))]
    {
        tokio::task::spawn_blocking(capability)
            .await
            .unwrap_or_else(|_| ClipboardCapability::unavailable("linux", "probe_failed"))
    }
    #[cfg(not(all(target_os = "linux", not(test))))]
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
    #[cfg(any(target_os = "android", test))]
    fn start_session(&self) {}
    #[cfg(any(target_os = "android", test))]
    fn stop_session(&self) {}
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
    /// Ok means the host accepted the entry. A deferred host binds a receipt
    /// with DelayedEntry::defer_install before returning; only that receipt
    /// settles the reservation. Synchronous hosts return the OS outcome here.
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
    fn start(
        file: crate::clipboard_files::PinnedFile,
        offset: u64,
    ) -> Result<Self, ClipboardError> {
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
            while pos < size {
                if reader_cancel.is_cancelled() {
                    return;
                }
                let want = (size - pos).min(LOCAL_CLIPBOARD_FILE_CHUNK_BYTES as u64);
                let mut buf = vec![0u8; want as usize];
                match file.read_at(pos, &mut buf) {
                    Ok(0) => {
                        let _ = chunk_tx.blocking_send(Err(ClipboardError::SourceUnavailable));
                        return;
                    }
                    Ok(read) => {
                        pos += read as u64;
                        buf.truncate(read);
                        if reader_cancel.is_cancelled()
                            || chunk_tx.blocking_send(Ok(Some(Bytes::from(buf)))).is_err()
                        {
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
    pub(crate) async fn start_async(
        requests: mpsc::Sender<RenderRequest>,
        wake: Arc<tokio::sync::Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<dyn ClipboardHost>, watch::Receiver<Snapshot>), ClipboardError> {
        #[cfg(all(target_os = "linux", not(test)))]
        {
            let _ = wake;
            let (host, changes) =
                RelayHost::start_async(requests, rendered)
                    .await
                    .map_err(|error| match error {
                        ClipboardError::Unavailable => ClipboardError::Unsupported,
                        other => other,
                    })?;
            Ok((Self::new(host), changes))
        }
        #[cfg(windows)]
        {
            // A stuck desktop handshake must neither occupy an executor nor
            // hold runtime shutdown open. Limit abandoned starts to one.
            static START: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
            let permit = START.try_acquire().map_err(|_| ClipboardError::Busy)?;
            let runtime = tokio::runtime::Handle::current();
            let (ready, startup) = oneshot::channel();
            std::thread::Builder::new()
                .name("clipboard-start".into())
                .spawn(move || {
                    let _entered = runtime.enter();
                    let host = Self::start(requests, wake, rendered);
                    drop(permit);
                    // Cancellation/timeout drops the receiver. A late host
                    // then drops here, posting WM_CLOSE to its STA.
                    let _ = ready.send(host);
                })
                .map_err(|_| ClipboardError::Unavailable)?;
            tokio::time::timeout(Duration::from_secs(3), startup)
                .await
                .map_err(|_| ClipboardError::Unavailable)?
                .map_err(|_| ClipboardError::Unavailable)?
        }
        #[cfg(not(any(windows, all(target_os = "linux", not(test)))))]
        Self::start(requests, wake, rendered)
    }

    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn new(inner: Arc<RelayHost>) -> Arc<Self> {
        Arc::new(Self { inner })
    }

    pub(crate) fn start(
        requests: mpsc::Sender<RenderRequest>,
        wake: Arc<tokio::sync::Notify>,
        rendered: Arc<dyn Fn(Result<(), ClipboardError>) + Send + Sync>,
    ) -> Result<(Arc<dyn ClipboardHost>, watch::Receiver<Snapshot>), ClipboardError> {
        #[cfg(target_os = "android")]
        {
            #[cfg(test)]
            if let Ok((host, changes)) =
                RelayHost::start(requests.clone(), wake.clone(), rendered.clone())
            {
                return Ok((Self::new(host), changes));
            }
            let _ = wake;
            android::prepare_host(requests, rendered)
        }
        #[cfg(not(target_os = "android"))]
        {
            let started = RelayHost::start(requests, wake, rendered);
            // A missing session cannot offer any delayed format. Keep the
            // detailed probe reason in current_capability(), not the API code.
            #[cfg(all(target_os = "linux", not(test)))]
            let started = started.map_err(|error| match error {
                ClipboardError::Unavailable => ClipboardError::Unsupported,
                other => other,
            });
            let (host, changes) = started?;
            Ok((Self::new(host), changes))
        }
    }
}

impl ClipboardHost for LocalClipboardHost {
    #[cfg(all(target_os = "linux", not(test)))]
    fn is_available(&self) -> bool {
        self.inner.unavailable_reason().is_none()
    }

    #[cfg(all(target_os = "linux", not(test)))]
    fn unavailable_reason(&self) -> Option<&'static str> {
        self.inner.unavailable_reason()
    }

    #[cfg(all(target_os = "linux", not(test)))]
    fn capability(&self) -> ClipboardCapability {
        self.inner.capability()
    }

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

#[cfg(test)]
mod paste_clock_tests {
    use super::*;
    use clipboard::{ENTRY_TTL, EntryVersion, PASTE_LEASE_TTL};

    fn committed(id: &str) -> (Arc<DelayedEntry>, PasteLease) {
        let permit = Arc::new(PeerPermit::companion_local());
        let entry = Arc::new(DelayedEntry::new(
            EntryRef {
                source: permit.peer,
                version: EntryVersion {
                    instance: 1,
                    generation: 1,
                },
            },
            Instant::now() + ENTRY_TTL,
            permit,
        ));
        let lease = PasteLease::new();
        lease.commit(id.into(), Some(PASTE_LEASE_TTL));
        entry.set_paste(lease.clone());
        (entry, lease)
    }

    #[tokio::test]
    async fn only_overlapping_checks_share_visibility_proof() {
        let (entry, _) = committed("selection");
        let (tx, rx) = oneshot::channel();
        let mut first = std::pin::pin!(entry.check_visibility(async { rx.await.unwrap() }));
        let mut second = std::pin::pin!(entry.check_visibility(async { panic!("duplicate RPC") }));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        tx.send(Ok(())).unwrap();
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(
            entry
                .check_visibility(async { Err(ClipboardError::Denied) })
                .await,
            Err(ClipboardError::Denied)
        );
        entry.retire();
        assert!(
            entry
                .check_visibility(async { panic!("retired") })
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn revoked_grant_blocks_an_already_buffered_file_read() {
        for error in [ClipboardError::FilesDenied, ClipboardError::Denied] {
            let (entry, lease) = committed("reading");
            let access = entry.start_file(Some(&lease)).unwrap();
            access.activity.record(0, 8, false).unwrap();
            entry.detach();
            let mut interrupted = std::pin::pin!(access.interrupted());
            assert!(futures_util::poll!(&mut interrupted).is_pending());
            match error {
                ClipboardError::FilesDenied => entry.files_cancel().cancel(),
                _ => entry.permit_cancel().cancel(),
            }
            assert_eq!(interrupted.await, error);
            assert_eq!(
                access.apply(|| panic!("revoked bytes reached Explorer")),
                Err::<(), _>(error)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_new_ranges_and_first_verified_ends_extend_a_committed_paste() {
        let (entry, lease) = committed("ongoing");
        let (other, idle) = committed("idle");
        let stream = entry.start_file(Some(&lease)).unwrap();
        let repeat = other.start_file(Some(&idle)).unwrap();
        entry.detach();
        other.detach();
        assert!(matches!(entry.start_file(None), Err(ClipboardError::Gone)));
        repeat.activity.record(0, 8, true).unwrap();

        // Start observers before any progress: a waiter must follow moving deadlines.
        let mut stopped = std::pin::pin!(stream.interrupted());
        let mut idle_stop = std::pin::pin!(repeat.interrupted());
        for minute in 1..=61 {
            assert!(futures_util::poll!(&mut stopped).is_pending());
            tokio::time::advance(Duration::from_secs(60)).await;
            lease.activity().renew(PASTE_LEASE_TTL).unwrap();
            if minute <= 29 {
                idle.activity().renew(PASTE_LEASE_TTL).unwrap();
                other.apply_retained(|| Ok(())).unwrap(); // descriptor enumeration
                let reopened = other.start_file(Some(&idle)).unwrap();
                reopened.activity.record(0, 4, false).unwrap(); // rewind
                reopened.activity.record(0, 8, true).unwrap(); // same end
                reopened.activity.record(1, 0, false).unwrap(); // no bytes
                assert!(futures_util::poll!(&mut idle_stop).is_pending());
            } else if minute == 30 {
                assert_eq!((&mut idle_stop).await, ClipboardError::Gone);
                assert_eq!(
                    idle.activity().renew(PASTE_LEASE_TTL),
                    Err(ClipboardError::Gone)
                );
                assert_eq!(
                    repeat.activity.record(0, 9, false),
                    Err(ClipboardError::Gone)
                );
            }
            match minute {
                // Both body advances and the first verified end of an empty sibling
                // must count, or this paste expires before the final file is read.
                1 | 29 => stream.activity.record(0, minute, false).unwrap(),
                32 => entry
                    .start_file(Some(&lease))
                    .unwrap()
                    .activity
                    .record(1, 0, true)
                    .unwrap(),
                61 => stream.activity.record(0, 32, true).unwrap(),
                _ => {}
            }
        }
        assert!(stream.check().is_ok());
    }
}

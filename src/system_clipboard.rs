//! The native relay's system boundary for delayed clipboard representations.
use crate::{
    clipboard::{self, ClipboardCapability, ClipboardError, EntryRef, Format, HostRevision},
    service_policy::ServiceAccess,
};
use p2panda_core::VerifyingKey;
use std::{
    sync::{Arc, Mutex},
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
    pub cancel: CancellationToken,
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
        Self {
            peer,
            access: Mutex::new(Some(access)),
            cancel: CancellationToken::new(),
            refresh: CurrentQueries::default(),
        }
    }

    pub fn update(&self, access: &Arc<ServiceAccess>) -> bool {
        let mut saved = self.access.lock().unwrap();
        if saved.is_some() && clipboard::permitted(access, self.peer) {
            *saved = Some(access.clone());
            true
        } else {
            saved.take();
            self.cancel.cancel();
            false
        }
    }

    pub fn revoke(&self) {
        self.access.lock().unwrap().take();
        self.cancel.cancel();
    }

    pub fn apply<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        let access = self.access.lock().unwrap();
        if !access
            .as_ref()
            .is_some_and(|access| clipboard::permitted(access, self.peer))
        {
            return Err(ClipboardError::Denied);
        }
        effect()
    }
}

pub(crate) struct SourceRead {
    pub revision: HostRevision,
    pub format: Format,
    pub permit: Arc<PeerPermit>,
    pub cancel: CancellationToken,
}

impl SourceRead {
    #[cfg(target_os = "windows")]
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

pub(crate) struct DelayedEntry {
    pub key: EntryRef,
    permit: Arc<PeerPermit>,
    deadline: Mutex<Instant>,
    pub cancel: CancellationToken,
}

impl DelayedEntry {
    pub fn new(key: EntryRef, deadline: Instant, permit: Arc<PeerPermit>) -> Self {
        let cancel = permit.cancel.child_token();
        Self {
            key,
            permit,
            deadline: Mutex::new(deadline),
            cancel,
        }
    }

    pub fn deadline(&self) -> Instant {
        *self.deadline.lock().unwrap()
    }

    pub fn shorten_deadline(&self, deadline: Instant) {
        let mut saved = self.deadline.lock().unwrap();
        *saved = (*saved).min(deadline);
    }

    pub fn retire(&self) {
        let _effect = self.deadline.lock().unwrap();
        self.cancel.cancel();
    }

    pub fn apply<T>(
        &self,
        effect: impl FnOnce() -> Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        self.permit.apply(|| {
            let deadline = self.deadline.lock().unwrap();
            if self.cancel.is_cancelled() || Instant::now() >= *deadline {
                return Err(ClipboardError::Gone);
            }
            effect()
        })
    }
}

pub(crate) struct RenderRequest {
    pub entry: Arc<DelayedEntry>,
    pub format: Format,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Result<Vec<u8>, ClipboardError>>,
}

#[cfg(target_os = "windows")]
#[path = "windows_clipboard.rs"]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use windows::{RelayHost, capability, current_capability};

#[cfg(not(target_os = "windows"))]
pub(crate) struct RelayHost;
#[cfg(not(target_os = "windows"))]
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

    pub async fn close(&self) {}
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn capability() -> ClipboardCapability {
    ClipboardCapability::unavailable(std::env::consts::OS, "delayed_clipboard_unavailable")
}

#[cfg(not(target_os = "windows"))]
pub(crate) async fn current_capability() -> ClipboardCapability {
    std::future::ready(capability()).await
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

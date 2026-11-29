//! The native relay's system boundary. Windows owns a delayed Unicode selection.
use crate::{
    clipboard::{self, ClipboardCapability, ClipboardError, EntryRef, HostRevision},
    service_policy::ServiceAccess,
};
use p2panda_core::VerifyingKey;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub revision: HostRevision,
    pub text: bool,
    pub owned: bool,
}

pub(crate) struct PeerPermit {
    pub peer: VerifyingKey,
    access: Mutex<Option<Arc<ServiceAccess>>>,
    pub cancel: CancellationToken,
    pub refresh: tokio::sync::Mutex<()>,
}

impl PeerPermit {
    pub fn new(peer: VerifyingKey, access: Arc<ServiceAccess>) -> Self {
        Self {
            peer,
            access: Mutex::new(Some(access)),
            cancel: CancellationToken::new(),
            refresh: tokio::sync::Mutex::new(()),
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
    pub deadline: Instant,
    pub reply: oneshot::Sender<Result<String, ClipboardError>>,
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

    pub async fn read_if_current(&self, _: SourceRead) -> Result<String, ClipboardError> {
        Err(ClipboardError::Unsupported)
    }

    pub async fn install_delayed(
        &self,
        _: Arc<DelayedEntry>,
        _: HostRevision,
    ) -> Result<(), ClipboardError> {
        Err(ClipboardError::Unsupported)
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

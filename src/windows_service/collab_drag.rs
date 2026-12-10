//! Conn #3 cross-screen FileDrag bridge (`CompanionDesktopDragHost` & `CompanionDragRunner`).
//!
//! Security & lifecycle boundary (ADR 0028, MIOPUNCH-293 T5-A):
//! - Session 0 Service NEVER creates OLE windows or calls `DoDragDrop`.
//! - `CompanionDesktopDragHost` implements [`DesktopDragHost`] on the Service
//!   and proxies `arm_drag_edge`, `clear_drag_edge`, and `prepare_drop` /
//!   `RemoteIncomingDrag` (`activate`, `release`, `cancel`, `claim`, `save`,
//!   `discard`) over Conn #3 to the active Session N User Companion.
//! - On `CollabDetach`, `CompanionDesktopDragHost` immediately clears
//!   `desktop_input.set_drag_host(None)`, cancels all in-flight drags, and
//!   invokes `callbacks.discard()` on every unclaimed drop. Normal keyboard /
//!   mouse crossing via `DesktopHost` remains completely unaffected while
//!   inbound `EnterSelection` declines explicitly with
//!   `"target user session unavailable for file drag-and-drop"`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    desktop_input::Point,
    native_client::ClientError,
    native_desktop_input::{
        Capture, CaptureQueue, DesktopDragHost, DropCallbacks, FileDragSource, FocusStop,
        IncomingDrag, NativeDesktopInput, PrepareDrop, SaveDrop,
    },
    native_file_transfer::DragSelection,
    windows_service::{
        collab_bridge::{CollabAttachment, CollabConn, CollabHub, CollabSubsystemHandler},
        collab_proto::{CAP_FILE_DRAG_V1, CollabControl, CollabDragSelection},
    },
};

pub const FILE_DRAG_UNAVAILABLE_ERROR: &str =
    "target user session unavailable for file drag-and-drop";
pub const SERVICE_DRAG_FILE_IO_UNAVAILABLE: &str =
    "Session 0 service refuses direct file drag I/O; file transfer must run in the User Companion process";
const DRAG_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const DRAG_SAVE_RPC_TIMEOUT: Duration = Duration::from_secs(30 * 60);

const PRIVILEGED_OS_ROOTS: &[&str] = &[
    "windows",
    "programdata",
    "program files",
    "program files (x86)",
    "system volume information",
    "$recycle.bin",
    "etc",
    "usr",
    "root",
    "bin",
    "sbin",
    "sys",
    "proc",
    "boot",
    "dev",
];

fn validate_drag_path_hygiene(raw: &str, expect_directory: bool) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("drag path must not be empty or have surrounding whitespace".to_owned());
    }
    if raw.bytes().any(|b| b < 0x20) {
        return Err("drag path contains NUL or control characters".to_owned());
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err("UNC and Win32 device drag paths are rejected".to_owned());
    }

    let bytes = raw.as_bytes();
    let is_windows_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let is_posix_abs = bytes.first() == Some(&b'/');
    if !is_windows_abs && !is_posix_abs {
        return Err("drag path must be an absolute local path".to_owned());
    }

    let remainder = if is_windows_abs { &raw[3..] } else { &raw[1..] };
    if remainder.contains(':') {
        return Err("NTFS alternate data stream syntax is rejected".to_owned());
    }

    let mut first_segment: Option<&str> = None;
    for segment in remainder.split(['/', '\\']) {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return Err("relative traversal segments are rejected in drag paths".to_owned());
        }
        if first_segment.is_none() {
            first_segment = Some(segment);
        }
    }

    let Some(root_segment) = first_segment else {
        return Err("drag path cannot target filesystem root directly".to_owned());
    };
    let root_lower = root_segment.to_ascii_lowercase();
    if PRIVILEGED_OS_ROOTS.contains(&root_lower.as_str()) {
        return Err(format!(
            "drag path targeting privileged system directory '{root_segment}' is rejected"
        ));
    }

    let path = PathBuf::from(raw);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err("symlink and reparse-point drag paths are rejected".to_owned());
        }
        if expect_directory && !meta.is_dir() {
            return Err("drag save target exists and is not a directory".to_owned());
        }
    }
    // Also reject symlinks on existing parent directory when saving into a new subdir.
    if expect_directory
        && let Some(parent) = path.parent()
        && parent != Path::new("")
        && let Ok(meta) = std::fs::symlink_metadata(parent)
        && meta.file_type().is_symlink()
    {
        return Err("drag save parent directory is a symlink or reparse point".to_owned());
    }

    Ok(path)
}

pub(crate) fn validate_drag_local_path(raw: &str) -> Result<PathBuf, String> {
    validate_drag_path_hygiene(raw, false)
}

pub(crate) fn validate_drag_save_dir(raw: &str) -> Result<PathBuf, String> {
    validate_drag_path_hygiene(raw, true)
}

// ============================================================================
// Service-side: CompanionDesktopDragHost & RemoteIncomingDrag
// ============================================================================

struct ActiveServiceDrop {
    bridge_id: u64,
    save: Option<SaveDrop>,
    #[cfg(windows)]
    claim: Option<Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>>,
    #[cfg(windows)]
    _claim_guard: Option<tokio_util::sync::DropGuard>,
    discard: Option<Box<dyn FnOnce() + Send>>,
    cancel: CancellationToken,
    release_pending: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl ActiveServiceDrop {
    fn finish(mut self, accepted: bool) {
        self.release_pending.store(false, Ordering::Release);
        self.finished.store(true, Ordering::Release);
        self.cancel.cancel();
        let _ = self.save.take();
        #[cfg(windows)]
        {
            let _ = self.claim.take();
            let _ = self._claim_guard.take();
        }
        if !accepted {
            if let Some(discard) = self.discard.take() {
                discard();
            }
        } else {
            let _ = self.discard.take();
        }
    }
}

struct ServiceDragState {
    attached_bridge_id: Option<u64>,
    next_drop_id: u64,
    active_drops: HashMap<u64, ActiveServiceDrop>,
    outgoing_drags: HashMap<u64, CancellationToken>,
    desktop_input: Option<Arc<NativeDesktopInput>>,
    outgoing_capture: Option<Arc<CaptureQueue>>,
    /// Session 0 `LocalSystem` must NEVER open untrusted companion file paths
    /// or write to arbitrary directories in production (ADR 0028 confused-deputy
    /// boundary). Only enabled for mock in-memory test harnesses (`cfg!(test)`).
    allow_in_process_file_io: bool,
}

impl ServiceDragState {
    fn new(allow_in_process_file_io: bool) -> Self {
        Self {
            attached_bridge_id: None,
            next_drop_id: 1,
            active_drops: HashMap::new(),
            outgoing_drags: HashMap::new(),
            desktop_input: None,
            outgoing_capture: None,
            allow_in_process_file_io,
        }
    }
}

fn finish_service_drop(state: &Arc<Mutex<ServiceDragState>>, drop_id: u64, accepted: bool) {
    let removed = state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active_drops
        .remove(&drop_id);
    if let Some(active) = removed {
        active.finish(accepted);
    }
}

fn finish_service_drop_for_bridge(
    state: &Arc<Mutex<ServiceDragState>>,
    bridge_id: u64,
    drop_id: u64,
    accepted: bool,
) {
    let removed = {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.attached_bridge_id != Some(bridge_id) {
            None
        } else if state
            .active_drops
            .get(&drop_id)
            .is_some_and(|active| active.bridge_id == bridge_id)
        {
            state.active_drops.remove(&drop_id)
        } else {
            None
        }
    };
    if let Some(active) = removed {
        active.finish(accepted);
    }
}

/// Service-side [`DesktopDragHost`] delegating OLE edge-drag and incoming
/// `DoDragDrop` sessions to the active Session N User Companion over Conn #3.
pub(crate) struct CompanionDesktopDragHost {
    hub: Arc<CollabHub>,
    state: Arc<Mutex<ServiceDragState>>,
}

impl CompanionDesktopDragHost {
    pub(crate) fn new(hub: Arc<CollabHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            state: Arc::new(Mutex::new(ServiceDragState::new(cfg!(test)))),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_fail_closed(hub: Arc<CollabHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            state: Arc::new(Mutex::new(ServiceDragState::new(false))),
        })
    }

    pub(crate) fn bind_desktop_input(self: &Arc<Self>, desktop_input: Arc<NativeDesktopInput>) {
        let mut state = self.state.lock().unwrap();
        let attached = state.attached_bridge_id.is_some() && self.hub.active().is_some();
        state.desktop_input = Some(desktop_input.clone());
        drop(state);
        if attached {
            desktop_input.set_drag_host(Some(self.clone()));
        } else {
            desktop_input.set_drag_host(None);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_outgoing_capture(&self, capture: Arc<CaptureQueue>) {
        self.state.lock().unwrap().outgoing_capture = Some(capture);
    }

    fn active_conn(&self) -> Option<(u64, Arc<CollabConn>)> {
        let attachment = self.hub.active()?;
        let conn = attachment.conn;
        let attached = self.state.lock().unwrap().attached_bridge_id;
        if attached == Some(conn.bridge_id()) && conn.is_open() {
            Some((conn.bridge_id(), conn))
        } else {
            None
        }
    }
}

/// Service-side [`IncomingDrag`] handle representing an active OLE `DoDragDrop`
/// session running inside the Session N User Companion.
pub(crate) struct RemoteIncomingDrag {
    state: Arc<Mutex<ServiceDragState>>,
    conn: Arc<CollabConn>,
    drop_id: u64,
    release_pending: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl IncomingDrag for RemoteIncomingDrag {
    fn activate(&mut self) -> Result<(), ClientError> {
        if self.finished.load(Ordering::Acquire) || !self.conn.is_open() {
            finish_service_drop(&self.state, self.drop_id, false);
            return Err(FILE_DRAG_UNAVAILABLE_ERROR.into());
        }
        self.conn
            .try_send_control(CollabControl::DragActivateDrop {
                drop_id: self.drop_id,
            })
            .map_err(|_| {
                finish_service_drop(&self.state, self.drop_id, false);
                ClientError::from(FILE_DRAG_UNAVAILABLE_ERROR)
            })
    }

    fn release(&self, point: Point, focus: &FocusStop) {
        let sent = focus.while_active(|| {
            if self.finished.load(Ordering::Acquire) || !self.conn.is_open() {
                return false;
            }
            self.release_pending.store(true, Ordering::Release);
            if self
                .conn
                .try_send_control(CollabControl::DragRelease {
                    drop_id: self.drop_id,
                    point,
                })
                .is_err()
            {
                self.release_pending.store(false, Ordering::Release);
                return false;
            }
            true
        });
        if sent != Some(true) {
            finish_service_drop(&self.state, self.drop_id, false);
        }
    }

    fn release_pending(&self) -> bool {
        self.release_pending.load(Ordering::Acquire)
    }
}

impl Drop for RemoteIncomingDrag {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire) && !self.release_pending.load(Ordering::Acquire) {
            let _ = self
                .conn
                .send_control_reliable(CollabControl::DragCancelDrop {
                    drop_id: self.drop_id,
                });
            finish_service_drop(&self.state, self.drop_id, false);
        }
    }
}

impl DesktopDragHost for CompanionDesktopDragHost {
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        let Some((bridge_id, conn)) = self.active_conn() else {
            (callbacks.discard)();
            return Box::pin(async move { Err(FILE_DRAG_UNAVAILABLE_ERROR.into()) });
        };

        let release_pending = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let drop_cancel = focus.child_token();
        let drop_id = {
            let mut state = self.state.lock().unwrap();
            if state.attached_bridge_id != Some(bridge_id) {
                drop(state);
                (callbacks.discard)();
                return Box::pin(async move { Err(FILE_DRAG_UNAVAILABLE_ERROR.into()) });
            }
            let id = state.next_drop_id;
            state.next_drop_id = state.next_drop_id.wrapping_add(1).max(1);
            let DropCallbacks {
                save,
                #[cfg(windows)]
                claim,
                discard,
            } = callbacks;
            state.active_drops.insert(
                id,
                ActiveServiceDrop {
                    bridge_id,
                    save: Some(save),
                    #[cfg(windows)]
                    claim: Some(claim),
                    #[cfg(windows)]
                    _claim_guard: None,
                    discard: Some(discard),
                    cancel: drop_cancel.clone(),
                    release_pending: release_pending.clone(),
                    finished: finished.clone(),
                },
            );
            id
        };

        let state = self.state.clone();
        let wire_selection = CollabDragSelection::from(&selection);
        Box::pin(async move {
            let call_fut = conn.call(
                move |req_id| CollabControl::DragPrepareDrop {
                    req_id,
                    drop_id,
                    selection: wire_selection,
                },
                DRAG_RPC_TIMEOUT,
            );
            let reply = tokio::select! {
                biased;
                _ = focus.cancelled() => {
                    let _ = conn.send_control_reliable(CollabControl::DragCancelDrop { drop_id });
                    finish_service_drop(&state, drop_id, false);
                    return Err("file drag cancelled before preparation completed".into());
                }
                res = call_fut => res,
            };
            match reply {
                Ok(CollabControl::DragPrepareDropReply { result: Ok(()), .. }) => {
                    // Watch `focus` cancellation; if focus ends while not releasing,
                    // cancel the Companion OLE drag and clean up unclaimed drop callbacks.
                    let watch_state = state.clone();
                    let watch_conn = conn.clone();
                    let watch_release = release_pending.clone();
                    let watch_finished = finished.clone();
                    let watch_cancel = drop_cancel.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = watch_cancel.cancelled() => {
                                if !watch_finished.load(Ordering::Acquire)
                                    && !watch_release.load(Ordering::Acquire)
                                {
                                    let _ = watch_conn.send_control_reliable(
                                        CollabControl::DragCancelDrop { drop_id },
                                    );
                                    finish_service_drop(&watch_state, drop_id, false);
                                }
                            }
                            _ = watch_conn.cancel_token().cancelled() => {
                                finish_service_drop(&watch_state, drop_id, false);
                            }
                        }
                    });
                    Ok(Box::new(RemoteIncomingDrag {
                        state,
                        conn,
                        drop_id,
                        release_pending,
                        finished,
                    }) as Box<dyn IncomingDrag>)
                }
                Ok(CollabControl::DragPrepareDropReply {
                    result: Err(reason),
                    ..
                }) => {
                    finish_service_drop(&state, drop_id, false);
                    Err(reason.into())
                }
                Ok(_) => {
                    finish_service_drop(&state, drop_id, false);
                    Err("unexpected protocol reply to DragPrepareDrop".into())
                }
                Err(_) => {
                    finish_service_drop(&state, drop_id, false);
                    Err(FILE_DRAG_UNAVAILABLE_ERROR.into())
                }
            }
        })
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        if let Some((_bridge_id, conn)) = self.active_conn() {
            let _ = conn.try_send_control(CollabControl::DragArmEdge { cursor, delta });
        }
    }

    fn clear_drag_edge(&self) {
        if let Some((_bridge_id, conn)) = self.active_conn() {
            let _ = conn.try_send_control(CollabControl::DragClearEdge);
        }
    }
}

impl CollabSubsystemHandler for CompanionDesktopDragHost {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_FILE_DRAG_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        let mut state = self.state.lock().unwrap();
        state.attached_bridge_id = Some(attachment.bridge_id);
        drop(state);
    }

    fn on_detach(&self, bridge_id: u64, _reason: &str) {
        let (desktop_input, outgoing, drops) = {
            let mut state = self.state.lock().unwrap();
            if state.attached_bridge_id != Some(bridge_id) {
                return;
            }
            state.attached_bridge_id = None;
            let desktop_input = state.desktop_input.clone();
            let outgoing: Vec<CancellationToken> = state
                .outgoing_drags
                .drain()
                .map(|(_, token)| token)
                .collect();
            let drops: Vec<ActiveServiceDrop> =
                state.active_drops.drain().map(|(_, drop)| drop).collect();
            (desktop_input, outgoing, drops)
        };

        // Immediately clear drag_host so subsequent EnterSelection declines cleanly
        // while leaving DesktopHost keyboard/mouse crossing unaffected.
        if let Some(desktop_input) = desktop_input {
            desktop_input.set_drag_host(None);
        }
        for token in outgoing {
            token.cancel();
        }
        for active in drops {
            active.finish(false);
        }
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        match message {
            CollabControl::DragEdgeEntered {
                drag_selection_id,
                cursor,
                delta,
                paths,
            } => {
                // Check bridge ownership and fail-closed Session 0 policy BEFORE
                // calling `validate_drag_local_path` (which invokes `std::fs::symlink_metadata`),
                // so Session 0 LocalSystem performs zero filesystem syscalls when
                // detached or when in-process file I/O is disabled.
                {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        return true;
                    }
                    if !state.allow_in_process_file_io {
                        warn!(
                            bridge_id,
                            drag_selection_id,
                            "refusing Session 0 LocalSystem LocalPaths file drag open; source file I/O must run in User Companion"
                        );
                        return true;
                    }
                }
                if paths.is_empty() {
                    warn!(
                        bridge_id,
                        drag_selection_id,
                        "rejecting DragEdgeEntered with empty path list"
                    );
                    return true;
                }
                let mut path_bufs = Vec::with_capacity(paths.len());
                for raw in paths {
                    match validate_drag_local_path(raw) {
                        Ok(valid) => path_bufs.push(valid),
                        Err(reason) => {
                            warn!(
                                bridge_id,
                                drag_selection_id,
                                %reason,
                                "rejecting unsafe DragEdgeEntered path from User Companion"
                            );
                            return true;
                        }
                    }
                }
                let live = CancellationToken::new();
                let outgoing_capture = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id)
                        || !state.allow_in_process_file_io
                    {
                        return true;
                    }
                    if let Some(prev) = state
                        .outgoing_drags
                        .insert(*drag_selection_id, live.clone())
                    {
                        prev.cancel();
                    }
                    state.outgoing_capture.clone()
                };
                // Never forward untrusted LocalPaths into `desktop_input.push_file_drag`
                // inside Session 0 LocalSystem (confused-deputy file open boundary).
                // Only test-injected in-memory `outgoing_capture` spies receive validated events.
                if let Some(capture) = outgoing_capture {
                    let _ = capture.push(Capture::FileDrag {
                        cursor: *cursor,
                        delta: *delta,
                        source: FileDragSource::LocalPaths(path_bufs),
                        live,
                    });
                }
                true
            }
            CollabControl::DragEdgeCancelled { drag_selection_id } => {
                let token = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else {
                        state.outgoing_drags.remove(drag_selection_id)
                    }
                };
                if let Some(token) = token {
                    token.cancel();
                }
                true
            }
            CollabControl::DragDropClaim { req_id, drop_id } => {
                let req_id = *req_id;
                let drop_id = *drop_id;
                let result = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        Err(FILE_DRAG_UNAVAILABLE_ERROR.to_string())
                    } else if let Some(active) = state
                        .active_drops
                        .get_mut(&drop_id)
                        .filter(|active| active.bridge_id == bridge_id)
                    {
                        #[cfg(windows)]
                        if let Some(claim) = active.claim.take() {
                            active._claim_guard = Some(claim());
                        }
                        let _ = active;
                        Ok(())
                    } else {
                        Err("unknown or already ended drop_id".to_string())
                    }
                };
                let _ =
                    conn.send_control_reliable(CollabControl::DragDropClaimReply { req_id, result });
                true
            }
            CollabControl::DragDropSave {
                req_id,
                drop_id,
                directory,
            } => {
                let req_id = *req_id;
                let drop_id = *drop_id;
                let conn = Arc::clone(conn);
                // 1. Check bridge ownership and fail-closed Session 0 policy BEFORE
                //    calling `validate_drag_save_dir` (which runs `std::fs::symlink_metadata`),
                //    so Session 0 LocalSystem performs zero filesystem probing and a
                //    detached bridge can never abort a newer bridge's active drop.
                let precheck_fail = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        Some((FILE_DRAG_UNAVAILABLE_ERROR.to_owned(), None))
                    } else if !state.allow_in_process_file_io {
                        warn!(
                            bridge_id,
                            drop_id,
                            "refusing Session 0 LocalSystem DragDropSave; drop file write must run in User Companion"
                        );
                        let removed = if state
                            .active_drops
                            .get(&drop_id)
                            .is_some_and(|active| active.bridge_id == bridge_id)
                        {
                            state.active_drops.remove(&drop_id)
                        } else {
                            None
                        };
                        Some((SERVICE_DRAG_FILE_IO_UNAVAILABLE.to_owned(), removed))
                    } else {
                        None
                    }
                };
                if let Some((reason, removed)) = precheck_fail {
                    if let Some(active) = removed {
                        active.finish(false);
                    }
                    let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                        req_id,
                        result: Err(reason),
                    });
                    return true;
                }
                // 2. Only validate filesystem path hygiene when attached and in-process file I/O is enabled.
                let validated_dir = match validate_drag_save_dir(directory) {
                    Ok(dir) => dir,
                    Err(reason) => {
                        warn!(
                            bridge_id,
                            drop_id,
                            %reason,
                            "rejecting unsafe DragDropSave target directory from User Companion"
                        );
                        finish_service_drop_for_bridge(&self.state, bridge_id, drop_id, false);
                        let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                            req_id,
                            result: Err(reason),
                        });
                        return true;
                    }
                };
                // 3. Re-check ownership & policy under lock before taking the save callback.
                enum SaveLookup {
                    Detached,
                    FailClosed,
                    Ready(SaveDrop),
                    Unavailable,
                }
                let save_lookup = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.attached_bridge_id != Some(bridge_id) {
                        SaveLookup::Detached
                    } else if !state.allow_in_process_file_io {
                        SaveLookup::FailClosed
                    } else if let Some(active) = state
                        .active_drops
                        .get_mut(&drop_id)
                        .filter(|active| active.bridge_id == bridge_id)
                    {
                        // Drop has been accepted by target directory; clear discard callback.
                        let _ = active.discard.take();
                        match active.save.take() {
                            Some(save_fn) => SaveLookup::Ready(save_fn),
                            None => SaveLookup::Unavailable,
                        }
                    } else {
                        SaveLookup::Unavailable
                    }
                };
                let save_fn = match save_lookup {
                    SaveLookup::Ready(save_fn) => save_fn,
                    SaveLookup::Detached => {
                        let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                            req_id,
                            result: Err(FILE_DRAG_UNAVAILABLE_ERROR.to_owned()),
                        });
                        return true;
                    }
                    SaveLookup::FailClosed => {
                        finish_service_drop_for_bridge(&self.state, bridge_id, drop_id, false);
                        let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                            req_id,
                            result: Err(SERVICE_DRAG_FILE_IO_UNAVAILABLE.to_owned()),
                        });
                        return true;
                    }
                    SaveLookup::Unavailable => {
                        finish_service_drop_for_bridge(&self.state, bridge_id, drop_id, false);
                        let _ = conn.send_control_reliable(CollabControl::DragDropSaveReply {
                            req_id,
                            result: Err("drop save callback unavailable".to_owned()),
                        });
                        return true;
                    }
                };
                let state = self.state.clone();
                tokio::spawn(async move {
                    let result = match save_fn(validated_dir) {
                        Ok(rx) => tokio::select! {
                            biased;
                            _ = conn.cancel_token().cancelled() => Err(FILE_DRAG_UNAVAILABLE_ERROR.into()),
                            res = rx => res.unwrap_or_else(|_| Err("drop save cancelled".into())),
                        },
                        Err(err) => Err(err.to_string()),
                    };
                    let ok = result.is_ok();
                    finish_service_drop_for_bridge(&state, bridge_id, drop_id, ok);
                    let _ = conn
                        .send_control(CollabControl::DragDropSaveReply { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::DragDropDiscard { drop_id } => {
                finish_service_drop_for_bridge(&self.state, bridge_id, *drop_id, false);
                true
            }
            CollabControl::DragDropEnded { drop_id, accepted } => {
                finish_service_drop_for_bridge(&self.state, bridge_id, *drop_id, *accepted);
                true
            }
            _ => false,
        }
    }
}

/// Helper to bind [`CompanionDesktopDragHost`] to [`CollabHub`] AND
/// automatically re-attach `desktop_input.set_drag_host(Some(host))` on every
/// Conn #3 attach (and clear it immediately on detach).
pub(crate) struct DragHostAttachAdapter {
    host: Arc<CompanionDesktopDragHost>,
    desktop_input: Arc<NativeDesktopInput>,
}

impl DragHostAttachAdapter {
    pub(crate) fn new(
        host: Arc<CompanionDesktopDragHost>,
        desktop_input: Arc<NativeDesktopInput>,
    ) -> Arc<Self> {
        host.bind_desktop_input(desktop_input.clone());
        Arc::new(Self {
            host,
            desktop_input,
        })
    }
}

impl CollabSubsystemHandler for DragHostAttachAdapter {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_FILE_DRAG_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        self.host.on_attach(attachment);
        self.desktop_input.set_drag_host(Some(self.host.clone()));
    }

    fn on_detach(&self, bridge_id: u64, reason: &str) {
        self.host.on_detach(bridge_id, reason);
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        self.host.clone().handle_message(bridge_id, conn, message)
    }
}

// ============================================================================
// Companion-side: CompanionDragBackend & CompanionDragRunner
// ============================================================================

/// Platform or test OLE drag backend owned by the Session N User Companion.
pub(crate) trait CompanionDragBackend: Send + Sync {
    fn arm_drag_edge(&self, cursor: Point, delta: Point);
    fn clear_drag_edge(&self);
    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop;
}

/// Real Windows Session N Companion drag backend bridging to `crate::windows_file_drag`.
#[cfg(windows)]
pub(crate) struct WindowsCompanionDragBackend {
    edge_thread: crate::windows_file_drag::EdgeTargetThread,
    events: Arc<CaptureQueue>,
}

#[cfg(windows)]
impl WindowsCompanionDragBackend {
    pub(crate) fn start() -> std::io::Result<Arc<Self>> {
        let events = Arc::new(CaptureQueue::default());
        let edge_thread = crate::windows_file_drag::EdgeTargetThread::start(events.clone())?;
        Ok(Arc::new(Self {
            edge_thread,
            events,
        }))
    }

    pub(crate) fn events(&self) -> Arc<CaptureQueue> {
        self.events.clone()
    }
}

#[cfg(windows)]
impl CompanionDragBackend for WindowsCompanionDragBackend {
    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        self.edge_thread.arm(cursor, delta);
    }

    fn clear_drag_edge(&self) {
        self.edge_thread.clear();
    }

    fn prepare_drop(
        &self,
        selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        Box::pin(async move {
            let incoming = crate::windows_file_drag::Incoming::prepare(
                selection,
                focus,
                callbacks,
                Duration::from_secs(5),
            )
            .await?;
            Ok(Box::new(incoming) as Box<dyn IncomingDrag>)
        })
    }
}

enum CompanionDropEntry {
    Preparing {
        focus: FocusStop,
        focus_token: CancellationToken,
    },
    Active {
        focus: FocusStop,
        incoming: Box<dyn IncomingDrag>,
    },
}

impl CompanionDropEntry {
    fn cancel(self) {
        match self {
            Self::Preparing { focus, focus_token } => {
                focus_token.cancel();
                focus.end(crate::desktop_input::DesktopInputEndReason::Disconnected);
            }
            Self::Active { focus, incoming } => {
                drop(incoming);
                focus.end(crate::desktop_input::DesktopInputEndReason::Disconnected);
            }
        }
    }
}

fn remove_companion_drop(drops: &Mutex<HashMap<u64, CompanionDropEntry>>, drop_id: u64) {
    if let Some(entry) = drops
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&drop_id)
    {
        entry.cancel();
    }
}

/// Companion-side drag runner bridging local OLE edge drag & incoming
/// `DoDragDrop` to the Session 0 Service over Conn #3.
pub(crate) struct CompanionDragRunner {
    conn: Arc<CollabConn>,
    backend: Arc<dyn CompanionDragBackend>,
    drops: Arc<Mutex<HashMap<u64, CompanionDropEntry>>>,
    next_selection_id: AtomicU64,
}

impl CompanionDragRunner {
    pub(crate) fn new(conn: Arc<CollabConn>, backend: Arc<dyn CompanionDragBackend>) -> Arc<Self> {
        Arc::new(Self {
            conn,
            backend,
            drops: Arc::new(Mutex::new(HashMap::new())),
            next_selection_id: AtomicU64::new(1),
        })
    }

    #[cfg(test)]
    pub(crate) fn active_drop_count(&self) -> usize {
        self.drops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Forward an outgoing Explorer edge-drag event from Companion -> Service.
    pub(crate) async fn emit_edge_entered(
        &self,
        cursor: Point,
        delta: Point,
        paths: Vec<PathBuf>,
        live: CancellationToken,
    ) -> Result<u64, ClientError> {
        let drag_selection_id = self.next_selection_id.fetch_add(1, Ordering::Relaxed);
        let wire_paths: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.conn
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id,
                cursor,
                delta,
                paths: wire_paths,
            })
            .await
            .map_err(|e| ClientError::from(e.to_string()))?;

        let conn = self.conn.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = conn.cancel_token().cancelled() => {}
                _ = live.cancelled() => {
                    let _ = conn.send_control_reliable(CollabControl::DragEdgeCancelled {
                        drag_selection_id,
                    });
                }
            }
        });
        Ok(drag_selection_id)
    }

    /// Spawns a forwarder task draining `Capture::FileDrag` events from a local
    /// `CaptureQueue` (e.g. `WindowsCompanionDragBackend::events()`).
    pub(crate) fn spawn_capture_forwarder(
        self: &Arc<Self>,
        capture: Arc<CaptureQueue>,
    ) -> tokio::task::JoinHandle<()> {
        let runner = self.clone();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    _ = runner.conn.cancel_token().cancelled() => break,
                    event = capture.recv() => event,
                };
                if let Capture::FileDrag {
                    cursor,
                    delta,
                    source: FileDragSource::LocalPaths(paths),
                    live,
                } = event
                {
                    let _ = runner.emit_edge_entered(cursor, delta, paths, live).await;
                }
            }
        })
    }

    /// Handles one inbound Service -> Companion FileDrag control message.
    /// Returns `true` if handled, `false` if it belongs to another subsystem.
    pub(crate) async fn handle_control(self: &Arc<Self>, control: CollabControl) -> bool {
        match control {
            CollabControl::DragArmEdge { cursor, delta } => {
                self.backend.arm_drag_edge(cursor, delta);
                true
            }
            CollabControl::DragClearEdge => {
                self.backend.clear_drag_edge();
                true
            }
            CollabControl::DragPrepareDrop {
                req_id,
                drop_id,
                selection,
            } => {
                let this = self.clone();
                let focus_stop = FocusStop::new_for_agent();
                let focus_token = CancellationToken::new();
                // Insert `Preparing` BEFORE awaiting `backend.prepare_drop` so any
                // `DragCancelDrop` or `cancel_all` arriving during preparation cancels
                // the token and prevents stale insertion after `prepare_drop` resolves.
                {
                    let mut drops = this.drops.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(prev) = drops.insert(
                        drop_id,
                        CompanionDropEntry::Preparing {
                            focus: focus_stop.clone(),
                            focus_token: focus_token.clone(),
                        },
                    ) {
                        prev.cancel();
                    }
                }
                tokio::spawn(async move {
                    let child_token = focus_token.clone();
                    let stop_mirror = focus_stop.clone();
                    let conn_cancel = this.conn.cancel_token().clone();
                    let mirror_drops = this.drops.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = stop_mirror.cancelled() => child_token.cancel(),
                            _ = conn_cancel.cancelled() => {
                                stop_mirror.end(crate::desktop_input::DesktopInputEndReason::Disconnected);
                                child_token.cancel();
                                remove_companion_drop(&mirror_drops, drop_id);
                            }
                        }
                    });

                    let save_conn = this.conn.clone();
                    let save_drops = this.drops.clone();
                    let save_handle = tokio::runtime::Handle::current();
                    let save: SaveDrop = Box::new(move |directory: PathBuf| {
                        let (tx, rx) = oneshot::channel();
                        let dir = directory.to_string_lossy().into_owned();
                        let conn = save_conn.clone();
                        let drops = save_drops.clone();
                        save_handle.spawn(async move {
                            let outcome = match conn
                                .call(
                                    move |save_req_id| CollabControl::DragDropSave {
                                        req_id: save_req_id,
                                        drop_id,
                                        directory: dir,
                                    },
                                    DRAG_SAVE_RPC_TIMEOUT,
                                )
                                .await
                            {
                                Ok(CollabControl::DragDropSaveReply { result, .. }) => result,
                                Ok(_) => Err("unexpected protocol reply to DragDropSave".into()),
                                Err(err) => Err(err.to_string()),
                            };
                            remove_companion_drop(&drops, drop_id);
                            let _ = tx.send(outcome);
                        });
                        Ok(rx)
                    });

                    #[cfg(windows)]
                    let claim = {
                        let claim_conn = this.conn.clone();
                        let claim_drops = this.drops.clone();
                        let claim_handle = tokio::runtime::Handle::current();
                        Box::new(move || {
                            let guard_token = CancellationToken::new();
                            let watch = guard_token.clone();
                            claim_handle.spawn(async move {
                                let _ = claim_conn
                                    .call(
                                        move |claim_req_id| CollabControl::DragDropClaim {
                                            req_id: claim_req_id,
                                            drop_id,
                                        },
                                        DRAG_RPC_TIMEOUT,
                                    )
                                    .await;
                                watch.cancelled().await;
                                remove_companion_drop(&claim_drops, drop_id);
                                let _ = claim_conn.send_control_reliable(
                                    CollabControl::DragDropEnded {
                                        drop_id,
                                        accepted: true,
                                    },
                                );
                            });
                            guard_token.drop_guard()
                        })
                            as Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>
                    };

                    let discard_conn = this.conn.clone();
                    let discard_drops = this.drops.clone();
                    let discard = Box::new(move || {
                        remove_companion_drop(&discard_drops, drop_id);
                        let _ = discard_conn
                            .send_control_reliable(CollabControl::DragDropDiscard { drop_id });
                    });

                    let callbacks = DropCallbacks {
                        save,
                        #[cfg(windows)]
                        claim,
                        discard,
                    };

                    let prepared = this
                        .backend
                        .prepare_drop(DragSelection::from(selection), focus_token.clone(), callbacks)
                        .await;
                    let result = match prepared {
                        Ok(incoming) => {
                            let mut drops = this.drops.lock().unwrap_or_else(|e| e.into_inner());
                            let still_preparing = matches!(
                                drops.get(&drop_id),
                                Some(CompanionDropEntry::Preparing { .. })
                            ) && !focus_token.is_cancelled()
                                && !this.conn.cancel_token().is_cancelled();
                            if still_preparing {
                                drops.insert(
                                    drop_id,
                                    CompanionDropEntry::Active {
                                        focus: focus_stop,
                                        incoming,
                                    },
                                );
                                Ok(())
                            } else {
                                drops.remove(&drop_id);
                                drop(drops);
                                drop(incoming);
                                focus_stop.end(
                                    crate::desktop_input::DesktopInputEndReason::Disconnected,
                                );
                                Err("file drag cancelled during preparation".to_owned())
                            }
                        }
                        Err(err) => {
                            remove_companion_drop(&this.drops, drop_id);
                            Err(err.to_string())
                        }
                    };
                    let _ = this
                        .conn
                        .send_control(CollabControl::DragPrepareDropReply { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::DragActivateDrop { drop_id } => {
                let mut drops = self.drops.lock().unwrap_or_else(|e| e.into_inner());
                let activate_failed = match drops.get_mut(&drop_id) {
                    Some(CompanionDropEntry::Active { incoming, .. }) => {
                        incoming.activate().is_err()
                    }
                    _ => false,
                };
                if activate_failed {
                    if let Some(removed) = drops.remove(&drop_id) {
                        removed.cancel();
                    }
                    drop(drops);
                    let _ = self.conn.send_control_reliable(CollabControl::DragDropEnded {
                        drop_id,
                        accepted: false,
                    });
                }
                true
            }
            CollabControl::DragRelease { drop_id, point } => {
                let drops = self.drops.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(CompanionDropEntry::Active { focus, incoming }) = drops.get(&drop_id) {
                    incoming.release(point, focus);
                }
                true
            }
            CollabControl::DragCancelDrop { drop_id } => {
                remove_companion_drop(&self.drops, drop_id);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn cancel_all(&self) {
        self.backend.clear_drag_edge();
        let drops: Vec<CompanionDropEntry> = self
            .drops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for entry in drops {
            entry.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        native_file_transfer::DragFile,
        windows_service::{
            collab_bridge::CollabClient,
            ipc::{
                ControlMessage, FrameReader, IPC_VERSION, IpcFrame, PipeRole, ValidatedPipeClient,
                write_control_with_timeout,
            },
        },
    };
    use tokio::sync::{Notify, mpsc};

    fn sample_drag_selection() -> DragSelection {
        DragSelection {
            items: vec![DragFile {
                id: "item-1".into(),
                name: "a.txt".into(),
                size: 12,
                tree_entries: None,
                preview: None,
            }],
        }
    }

    async fn connect_test_collab(
        hub: &Arc<CollabHub>,
        cancel: CancellationToken,
    ) -> (
        CollabClient,
        mpsc::Receiver<CollabControl>,
        tokio::task::JoinHandle<()>,
    ) {
        let (mut server_io, client_io) = tokio::io::duplex(64 * 1024);
        let hub_clone = hub.clone();
        let server_cancel = cancel.clone();
        let server_task = tokio::spawn(async move {
            let mut reader = FrameReader::new();
            let hello = match reader.read_frame(&mut server_io).await.expect("hello") {
                IpcFrame::Control(ctrl) => ctrl,
                other => panic!("expected control Hello, got {other:?}"),
            };
            let (session_id, pid) = match hello {
                ControlMessage::Hello {
                    role: PipeRole::UserCollab,
                    session_id,
                    pid,
                    ..
                } => (session_id, pid),
                other => panic!("expected UserCollab Hello, got {other:?}"),
            };
            write_control_with_timeout(
                &mut server_io,
                &ControlMessage::Welcome {
                    service_name: "MioCubeDragTest".into(),
                    service_pid: std::process::id(),
                    active_console_session: Some(session_id),
                    protocol_version: IPC_VERSION,
                },
                Duration::from_secs(2),
            )
            .await
            .expect("welcome");
            let _ = hub_clone
                .serve_connection(
                    server_io,
                    reader,
                    ValidatedPipeClient { pid, session_id },
                    1,
                    server_cancel.clone(),
                    server_cancel.clone(),
                    server_cancel,
                )
                .await;
        });
        let (client, inbox) = CollabClient::connect_stream(
            client_io,
            1001,
            1,
            vec![CAP_FILE_DRAG_V1.to_owned()],
            cancel,
        )
        .await
        .expect("connect collab");
        while hub.active().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        (client, inbox, server_task)
    }

    #[test]
    fn drag_path_validator_blocks_confused_deputy_paths() {
        assert!(validate_drag_local_path("").is_err());
        assert!(validate_drag_local_path("relative/file.txt").is_err());
        assert!(validate_drag_local_path(r"C:\Users\alice\..\Windows\win.ini").is_err());
        assert!(validate_drag_local_path("/home/alice/../etc/passwd").is_err());
        assert!(validate_drag_local_path(r"\\attacker\share\payload.exe").is_err());
        assert!(validate_drag_local_path(r"\\?\C:\Users\alice\doc.txt").is_err());
        assert!(validate_drag_local_path(r"\\.\PhysicalDrive0").is_err());
        assert!(validate_drag_local_path(r"C:\Users\alice\doc.txt:evil_ads").is_err());
        assert!(validate_drag_local_path(r"C:\Windows\System32\cmd.exe").is_err());
        assert!(validate_drag_local_path(r"C:\ProgramData\MioCube\node.key").is_err());
        assert!(validate_drag_local_path("/etc/shadow").is_err());
        assert!(validate_drag_local_path("/home/alice/bad\0name").is_err());

        assert!(validate_drag_local_path(r"C:\Users\alice\Desktop\report.pdf").is_ok());
        assert!(validate_drag_save_dir(r"C:\Users\alice\Desktop\Dropped").is_ok());
        let tmp_dir = std::env::temp_dir().join("miocube-drag-validate-test");
        assert!(validate_drag_save_dir(&tmp_dir.to_string_lossy()).is_ok());
    }

    #[tokio::test]
    async fn fail_closed_service_drag_host_refuses_in_process_file_io() {
        let hub = Arc::new(CollabHub::new());
        let host = CompanionDesktopDragHost::new_fail_closed(hub.clone());
        let capture = Arc::new(CaptureQueue::default());
        host.set_outgoing_capture(capture.clone());
        hub.register_handler(host.clone());

        let cancel = CancellationToken::new();
        let (client, mut inbox, server) = connect_test_collab(&hub, cancel.clone()).await;

        let tmp = tempfile::tempdir().unwrap();
        let existing_file = tmp.path().join("private.dat");
        std::fs::write(&existing_file, b"secret").unwrap();
        let existing_file_str = existing_file.to_string_lossy().into_owned();
        // Prove that calling `validate_drag_save_dir` on this existing regular file WOULD
        // expose a filesystem metadata oracle if it ran before the fail-closed check.
        assert!(
            validate_drag_save_dir(&existing_file_str)
                .unwrap_err()
                .contains("not a directory")
        );

        // 1. Outgoing DragEdgeEntered must fail closed before path validation / capture.
        client
            .conn()
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id: 1,
                cursor: Point::new(10, 10),
                delta: Point::new(1, 0),
                paths: vec![existing_file_str.clone()],
            })
            .await
            .expect("send edge entered");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capture.recv())
                .await
                .is_err(),
            "fail-closed Session 0 host must not accept LocalPaths drag"
        );
        assert!(
            host.state.lock().unwrap().outgoing_drags.is_empty(),
            "fail-closed Session 0 host must not record outgoing drags"
        );

        // 2. Incoming DragDropSave pointing at an existing regular file must fail closed
        //    with SERVICE_DRAG_FILE_IO_UNAVAILABLE rather than running `symlink_metadata`.
        let save_invoked = Arc::new(AtomicBool::new(false));
        let save_invoked_cb = save_invoked.clone();
        let discard_invoked = Arc::new(AtomicBool::new(false));
        let discard_invoked_cb = discard_invoked.clone();
        let reply_task = tokio::spawn(async move {
            while let Some(msg) = inbox.recv().await {
                if let CollabControl::DragPrepareDrop { req_id, .. } = msg {
                    return req_id;
                }
            }
            0
        });
        let prep_host = host.clone();
        let prep_fut = tokio::spawn(async move {
            prep_host
                .prepare_drop(
                    sample_drag_selection(),
                    CancellationToken::new(),
                    DropCallbacks {
                        #[cfg(windows)]
                        claim: Box::new(|| CancellationToken::new().drop_guard()),
                        save: Box::new(move |_| {
                            save_invoked_cb.store(true, Ordering::Release);
                            let (tx, rx) = oneshot::channel();
                            let _ = tx.send(Ok(()));
                            Ok(rx)
                        }),
                        discard: Box::new(move || {
                            discard_invoked_cb.store(true, Ordering::Release);
                        }),
                    },
                )
                .await
        });
        let req_id = tokio::time::timeout(Duration::from_secs(2), reply_task)
            .await
            .unwrap()
            .unwrap();
        client
            .conn()
            .send_control(CollabControl::DragPrepareDropReply {
                req_id,
                result: Ok(()),
            })
            .await
            .unwrap();
        let _incoming = tokio::time::timeout(Duration::from_secs(2), prep_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let reply = client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: existing_file_str.clone(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("DragDropSaveReply received");
        match reply {
            CollabControl::DragDropSaveReply {
                result: Err(err), ..
            } => assert_eq!(
                err, SERVICE_DRAG_FILE_IO_UNAVAILABLE,
                "fail-closed Session 0 host must not leak filesystem metadata errors"
            ),
            other => panic!("expected fail-closed Err reply, got {other:?}"),
        }
        assert!(
            !save_invoked.load(Ordering::Acquire),
            "fail-closed Session 0 host must never invoke in-process save_fn"
        );
        assert!(
            discard_invoked.load(Ordering::Acquire),
            "fail-closed rejection for the attached bridge's own drop should discard it"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    #[tokio::test]
    async fn detached_bridge_cannot_probe_paths_or_abort_newer_bridge_active_drop() {
        struct StaleBridgeForwarder {
            host: Arc<CompanionDesktopDragHost>,
            spoofed_bridge_id: u64,
        }

        impl CollabSubsystemHandler for StaleBridgeForwarder {
            fn capabilities(&self) -> &'static [&'static str] {
                &[CAP_FILE_DRAG_V1]
            }

            fn on_attach(&self, _attachment: &CollabAttachment) {}

            fn on_detach(&self, _bridge_id: u64, _reason: &str) {}

            fn handle_message(
                self: Arc<Self>,
                _bridge_id: u64,
                conn: &Arc<CollabConn>,
                message: &CollabControl,
            ) -> bool {
                self.host
                    .clone()
                    .handle_message(self.spoofed_bridge_id, conn, message)
            }
        }

        let hub = Arc::new(CollabHub::new());
        // Use test-enabled `new` (allow_in_process_file_io = true) so we verify that
        // detached-bridge isolation holds even when in-process file I/O is enabled.
        let host = CompanionDesktopDragHost::new(hub.clone());
        let capture = Arc::new(CaptureQueue::default());
        host.set_outgoing_capture(capture.clone());
        hub.register_handler(host.clone());

        let cancel = CancellationToken::new();
        let (active_client, mut active_inbox, active_server) =
            connect_test_collab(&hub, cancel.clone()).await;
        let active_bridge_id = hub.active().expect("active bridge").bridge_id;

        let stale_hub = Arc::new(CollabHub::new());
        stale_hub.register_handler(Arc::new(StaleBridgeForwarder {
            host: host.clone(),
            spoofed_bridge_id: active_bridge_id + 1,
        }));
        let (stale_client, _stale_inbox, stale_server) =
            connect_test_collab(&stale_hub, cancel.clone()).await;

        let tmp = tempfile::tempdir().unwrap();
        let existing_file = tmp.path().join("private.dat");
        std::fs::write(&existing_file, b"secret").unwrap();
        let existing_file_str = existing_file.to_string_lossy().into_owned();
        let valid_dir = tmp.path().join("drop_target");
        std::fs::create_dir_all(&valid_dir).unwrap();
        let valid_dir_str = valid_dir.to_string_lossy().into_owned();
        assert!(
            validate_drag_save_dir(&existing_file_str)
                .unwrap_err()
                .contains("not a directory")
        );

        // Prepare drop_id = 1 owned by the currently attached bridge.
        let save_invoked = Arc::new(AtomicBool::new(false));
        let save_invoked_cb = save_invoked.clone();
        let discard_invoked = Arc::new(AtomicBool::new(false));
        let discard_invoked_cb = discard_invoked.clone();
        let reply_task = tokio::spawn(async move {
            while let Some(msg) = active_inbox.recv().await {
                if let CollabControl::DragPrepareDrop { req_id, .. } = msg {
                    return req_id;
                }
            }
            0
        });
        let prep_host = host.clone();
        let prep_fut = tokio::spawn(async move {
            prep_host
                .prepare_drop(
                    sample_drag_selection(),
                    CancellationToken::new(),
                    DropCallbacks {
                        #[cfg(windows)]
                        claim: Box::new(|| CancellationToken::new().drop_guard()),
                        save: Box::new(move |_| {
                            save_invoked_cb.store(true, Ordering::Release);
                            let (tx, rx) = oneshot::channel();
                            let _ = tx.send(Ok(()));
                            Ok(rx)
                        }),
                        discard: Box::new(move || {
                            discard_invoked_cb.store(true, Ordering::Release);
                        }),
                    },
                )
                .await
        });
        let req_id = tokio::time::timeout(Duration::from_secs(2), reply_task)
            .await
            .unwrap()
            .unwrap();
        active_client
            .conn()
            .send_control(CollabControl::DragPrepareDropReply {
                req_id,
                result: Ok(()),
            })
            .await
            .unwrap();
        let _incoming = tokio::time::timeout(Duration::from_secs(2), prep_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // 1. Detached bridge sending DragEdgeEntered must not forward or mutate state.
        stale_client
            .conn()
            .send_control(CollabControl::DragEdgeEntered {
                drag_selection_id: 9,
                cursor: Point::new(10, 10),
                delta: Point::new(1, 0),
                paths: vec![existing_file_str.clone()],
            })
            .await
            .expect("send stale edge entered");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), capture.recv())
                .await
                .is_err(),
            "detached bridge must not push DragEdgeEntered to capture"
        );
        assert!(host.state.lock().unwrap().outgoing_drags.is_empty());

        // 2. Detached bridge sending DragDropSave with an existing file must get
        //    FILE_DRAG_UNAVAILABLE_ERROR (no metadata oracle) and MUST NOT abort drop_id = 1.
        let stale_reply = stale_client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: existing_file_str.clone(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("stale DragDropSaveReply received");
        match stale_reply {
            CollabControl::DragDropSaveReply {
                result: Err(err), ..
            } => assert_eq!(
                err, FILE_DRAG_UNAVAILABLE_ERROR,
                "detached bridge must fail closed before path validation"
            ),
            other => panic!("expected detached Err reply, got {other:?}"),
        }
        assert!(
            !discard_invoked.load(Ordering::Acquire),
            "detached bridge DragDropSave must not discard newer bridge's active drop"
        );
        assert!(
            host.state.lock().unwrap().active_drops.contains_key(&1),
            "newer bridge's active drop must remain intact after detached DragDropSave"
        );

        // 3. Detached bridge sending DragDropDiscard / DragDropEnded must also be ignored.
        stale_client
            .conn()
            .send_control(CollabControl::DragDropDiscard { drop_id: 1 })
            .await
            .unwrap();
        stale_client
            .conn()
            .send_control(CollabControl::DragDropEnded {
                drop_id: 1,
                accepted: false,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!discard_invoked.load(Ordering::Acquire));
        assert!(host.state.lock().unwrap().active_drops.contains_key(&1));

        // 4. Active bridge can still complete DragDropSave normally on drop_id = 1.
        let active_reply = active_client
            .conn()
            .call(
                |save_req_id| CollabControl::DragDropSave {
                    req_id: save_req_id,
                    drop_id: 1,
                    directory: valid_dir_str,
                },
                Duration::from_secs(2),
            )
            .await
            .expect("active DragDropSaveReply received");
        match active_reply {
            CollabControl::DragDropSaveReply { result: Ok(()), .. } => {}
            other => panic!("expected active Ok(()) reply, got {other:?}"),
        }
        assert!(save_invoked.load(Ordering::Acquire));
        assert!(!discard_invoked.load(Ordering::Acquire));

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), active_server).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), stale_server).await;
    }

    #[tokio::test]
    async fn companion_drag_runner_cleans_up_drops_on_prepare_cancel_and_discard() {
        struct GateBackend {
            entered: Arc<Notify>,
            gate: Arc<Notify>,
        }
        struct DummyIncoming;
        impl IncomingDrag for DummyIncoming {
            fn activate(&mut self) -> Result<(), ClientError> {
                Ok(())
            }
            fn release(&self, _point: Point, _focus: &FocusStop) {}
            fn release_pending(&self) -> bool {
                false
            }
        }
        impl CompanionDragBackend for GateBackend {
            fn arm_drag_edge(&self, _cursor: Point, _delta: Point) {}
            fn clear_drag_edge(&self) {}
            fn prepare_drop(
                &self,
                _selection: DragSelection,
                _focus: CancellationToken,
                _callbacks: DropCallbacks,
            ) -> PrepareDrop {
                let entered = self.entered.clone();
                let gate = self.gate.clone();
                Box::pin(async move {
                    entered.notify_one();
                    gate.notified().await;
                    Ok(Box::new(DummyIncoming) as Box<dyn IncomingDrag>)
                })
            }
        }

        let hub = Arc::new(CollabHub::new());
        let cancel = CancellationToken::new();
        let (client, _inbox, server) = connect_test_collab(&hub, cancel.clone()).await;

        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let backend = Arc::new(GateBackend {
            entered: entered.clone(),
            gate: gate.clone(),
        });
        let runner = CompanionDragRunner::new(client.conn().clone(), backend);

        // Start prepare_drop for drop_id=55, wait until backend is inside prepare_drop,
        // then send DragCancelDrop BEFORE prepare_drop finishes!
        let prep_msg = CollabControl::DragPrepareDrop {
            req_id: 1,
            drop_id: 55,
            selection: CollabDragSelection::from(&sample_drag_selection()),
        };
        assert!(runner.handle_control(prep_msg).await);
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("entered prepare_drop");
        assert_eq!(runner.active_drop_count(), 1);

        // Cancel during preparation must remove the Preparing entry immediately.
        assert!(
            runner
                .handle_control(CollabControl::DragCancelDrop { drop_id: 55 })
                .await
        );
        assert_eq!(runner.active_drop_count(), 0);

        // Release gate: resolved IncomingDrag must NOT be re-inserted!
        gate.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            runner.active_drop_count(),
            0,
            "cancelled prepare_drop must not leak into CompanionDragRunner.drops"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
}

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
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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
const DRAG_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const DRAG_SAVE_RPC_TIMEOUT: Duration = Duration::from_secs(30 * 60);

// ============================================================================
// Service-side: CompanionDesktopDragHost & RemoteIncomingDrag
// ============================================================================

struct ActiveServiceDrop {
    #[allow(dead_code)]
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
}

impl ServiceDragState {
    fn new() -> Self {
        Self {
            attached_bridge_id: None,
            next_drop_id: 1,
            active_drops: HashMap::new(),
            outgoing_drags: HashMap::new(),
            desktop_input: None,
            outgoing_capture: None,
        }
    }
}

fn finish_service_drop(state: &Arc<Mutex<ServiceDragState>>, drop_id: u64, accepted: bool) {
    let removed = state.lock().unwrap().active_drops.remove(&drop_id);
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
            state: Arc::new(Mutex::new(ServiceDragState::new())),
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
            let _ = self.conn.try_send_control(CollabControl::DragCancelDrop {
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
                    let _ = conn.try_send_control(CollabControl::DragCancelDrop { drop_id });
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
                                    let _ = watch_conn
                                        .try_send_control(CollabControl::DragCancelDrop { drop_id });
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
                let live = CancellationToken::new();
                let (desktop_input, outgoing_capture) = {
                    let mut state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        return true;
                    }
                    if let Some(prev) = state
                        .outgoing_drags
                        .insert(*drag_selection_id, live.clone())
                    {
                        prev.cancel();
                    }
                    (state.desktop_input.clone(), state.outgoing_capture.clone())
                };
                let path_bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                let mut pushed = false;
                if let Some(desktop_input) = desktop_input {
                    pushed = desktop_input.push_file_drag(
                        *cursor,
                        *delta,
                        FileDragSource::LocalPaths(path_bufs.clone()),
                        live.clone(),
                    );
                }
                if !pushed && let Some(capture) = outgoing_capture {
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
                    let mut state = self.state.lock().unwrap();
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
                    let mut state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        Err(FILE_DRAG_UNAVAILABLE_ERROR.to_string())
                    } else if let Some(active) = state.active_drops.get_mut(&drop_id) {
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
                let _ = conn.try_send_control(CollabControl::DragDropClaimReply { req_id, result });
                true
            }
            CollabControl::DragDropSave {
                req_id,
                drop_id,
                directory,
            } => {
                let req_id = *req_id;
                let drop_id = *drop_id;
                let directory = directory.clone();
                let conn = Arc::clone(conn);
                let save_fn = {
                    let mut state = self.state.lock().unwrap();
                    if state.attached_bridge_id != Some(bridge_id) {
                        None
                    } else if let Some(active) = state.active_drops.get_mut(&drop_id) {
                        // Drop has been accepted by target directory; clear discard callback.
                        let _ = active.discard.take();
                        active.save.take()
                    } else {
                        None
                    }
                };
                let Some(save_fn) = save_fn else {
                    let _ = conn.try_send_control(CollabControl::DragDropSaveReply {
                        req_id,
                        result: Err("drop save callback unavailable".into()),
                    });
                    return true;
                };
                let state = self.state.clone();
                tokio::spawn(async move {
                    let result = match save_fn(PathBuf::from(directory)) {
                        Ok(rx) => tokio::select! {
                            biased;
                            _ = conn.cancel_token().cancelled() => Err(FILE_DRAG_UNAVAILABLE_ERROR.into()),
                            res = rx => res.unwrap_or_else(|_| Err("drop save cancelled".into())),
                        },
                        Err(err) => Err(err.to_string()),
                    };
                    let ok = result.is_ok();
                    finish_service_drop(&state, drop_id, ok);
                    let _ = conn
                        .send_control(CollabControl::DragDropSaveReply { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::DragDropDiscard { drop_id } => {
                let is_current = self.state.lock().unwrap().attached_bridge_id == Some(bridge_id);
                if is_current {
                    finish_service_drop(&self.state, *drop_id, false);
                }
                true
            }
            CollabControl::DragDropEnded { drop_id, accepted } => {
                let is_current = self.state.lock().unwrap().attached_bridge_id == Some(bridge_id);
                if is_current {
                    finish_service_drop(&self.state, *drop_id, *accepted);
                }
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

struct CompanionActiveDrop {
    focus: FocusStop,
    incoming: Box<dyn IncomingDrag>,
}

/// Companion-side drag runner bridging local OLE edge drag & incoming
/// `DoDragDrop` to the Session 0 Service over Conn #3.
pub(crate) struct CompanionDragRunner {
    conn: Arc<CollabConn>,
    backend: Arc<dyn CompanionDragBackend>,
    drops: Mutex<HashMap<u64, CompanionActiveDrop>>,
    next_selection_id: AtomicU64,
}

impl CompanionDragRunner {
    pub(crate) fn new(conn: Arc<CollabConn>, backend: Arc<dyn CompanionDragBackend>) -> Arc<Self> {
        Arc::new(Self {
            conn,
            backend,
            drops: Mutex::new(HashMap::new()),
            next_selection_id: AtomicU64::new(1),
        })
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
                    let _ = conn.try_send_control(CollabControl::DragEdgeCancelled {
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
                tokio::spawn(async move {
                    let focus_stop = FocusStop::new_for_agent();
                    let focus_token = CancellationToken::new();
                    let child_token = focus_token.clone();
                    let stop_mirror = focus_stop.clone();
                    let conn_cancel = this.conn.cancel_token().clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = stop_mirror.cancelled() => child_token.cancel(),
                            _ = conn_cancel.cancelled() => {
                                stop_mirror.end(crate::desktop_input::DesktopInputEndReason::Disconnected);
                                child_token.cancel();
                            }
                        }
                    });

                    let save_conn = this.conn.clone();
                    let save_handle = tokio::runtime::Handle::current();
                    let save: SaveDrop = Box::new(move |directory: PathBuf| {
                        let (tx, rx) = oneshot::channel();
                        let dir = directory.to_string_lossy().into_owned();
                        let conn = save_conn.clone();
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
                            let _ = tx.send(outcome);
                        });
                        Ok(rx)
                    });

                    #[cfg(windows)]
                    let claim = {
                        let claim_conn = this.conn.clone();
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
                                let _ = claim_conn.try_send_control(CollabControl::DragDropEnded {
                                    drop_id,
                                    accepted: true,
                                });
                            });
                            guard_token.drop_guard()
                        })
                            as Box<dyn FnOnce() -> tokio_util::sync::DropGuard + Send>
                    };

                    let discard_conn = this.conn.clone();
                    let discard = Box::new(move || {
                        let _ = discard_conn
                            .try_send_control(CollabControl::DragDropDiscard { drop_id });
                    });

                    let callbacks = DropCallbacks {
                        save,
                        #[cfg(windows)]
                        claim,
                        discard,
                    };

                    let prepared = this
                        .backend
                        .prepare_drop(DragSelection::from(selection), focus_token, callbacks)
                        .await;
                    let result = match prepared {
                        Ok(incoming) => {
                            this.drops.lock().unwrap().insert(
                                drop_id,
                                CompanionActiveDrop {
                                    focus: focus_stop,
                                    incoming,
                                },
                            );
                            Ok(())
                        }
                        Err(err) => Err(err.to_string()),
                    };
                    let _ = this
                        .conn
                        .send_control(CollabControl::DragPrepareDropReply { req_id, result })
                        .await;
                });
                true
            }
            CollabControl::DragActivateDrop { drop_id } => {
                let mut drops = self.drops.lock().unwrap();
                if let Some(active) = drops.get_mut(&drop_id)
                    && active.incoming.activate().is_err()
                {
                    if let Some(removed) = drops.remove(&drop_id) {
                        removed
                            .focus
                            .end(crate::desktop_input::DesktopInputEndReason::Disconnected);
                    }
                    drop(drops);
                    let _ = self.conn.try_send_control(CollabControl::DragDropEnded {
                        drop_id,
                        accepted: false,
                    });
                }
                true
            }
            CollabControl::DragRelease { drop_id, point } => {
                let drops = self.drops.lock().unwrap();
                if let Some(active) = drops.get(&drop_id) {
                    active.incoming.release(point, &active.focus);
                }
                true
            }
            CollabControl::DragCancelDrop { drop_id } => {
                let removed = self.drops.lock().unwrap().remove(&drop_id);
                if let Some(active) = removed {
                    active
                        .focus
                        .end(crate::desktop_input::DesktopInputEndReason::Disconnected);
                }
                true
            }
            _ => false,
        }
    }

    pub(crate) fn cancel_all(&self) {
        self.backend.clear_drag_edge();
        let drops: Vec<CompanionActiveDrop> =
            self.drops.lock().unwrap().drain().map(|(_, v)| v).collect();
        for active in drops {
            active
                .focus
                .end(crate::desktop_input::DesktopInputEndReason::Disconnected);
        }
    }
}

//! Service-side (Session 0) bridge to the active Session N Desktop Agent, plus
//! [`DesktopStreamHost`], [`DesktopHost`], [`SasDispatcher`], and
//! `StreamInputSuspension` lease-to-`NativeDesktopInput` coordination.
//!
//! All IPC logic operates over any `AsyncRead + AsyncWrite + Unpin + Send + 'static`
//! stream so the exact same bridge runs over hardened Windows Named Pipes in
//! production and `tokio::io::duplex` in cross-platform automated tests.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(any(windows, test))]
use p2panda_core::VerifyingKey;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[cfg(windows)]
use super::{
    collab_bridge::{CollabAttachment, CollabConn, CollabHub, CollabSubsystemHandler},
    collab_drag::{CompanionDesktopDragHost, DragHostAttachAdapter},
    collab_proto::{CAP_FILE_DRAG_V1, CollabControl},
};

use super::{
    agent_protocol::{
        AgentInputFeedback, AgentInputPacket, InputFailure, PriorityEgressTx, StreamInputWireEvent,
        decode_button, decode_cursor_update, decode_input_feedback, decode_input_packet,
        encode_desktop_release_packet, encode_input_packet, priority_egress_channel,
    },
    ipc::{BinaryChannelKind, ControlMessage, FrameReader, IpcError, IpcFrame, WRITE_TIMEOUT},
    leases::LeaseRegistry,
    media_mux::{AudioIn, AudioInbox, EpochScope, MediaReceiver, MediaWire, SessionScope},
};
use crate::{
    desktop_input::{Input, PhysicalKey, Point, Rect},
    desktop_stream::{
        AudioHostState, AudioResetReason, BacklogSignal, CaptureFrames, Codec, CtrlAltDelOutcome,
        DesktopStreamHost, DisplayTopology, HostControlItem, HostSession, HostStreamItem,
        SasDispatcher, StreamSettings, VerifiedCapture, ViewerEvent, ViewerPrefsStore,
        cursor_sync::CursorUpdate,
    },
    desktop_stream_wire::KeyframeReason,
    native_desktop_input::{DesktopHost, DesktopInputEndReason, FocusStop, HeldInput},
};

#[cfg(any(windows, test))]
use crate::native_desktop_input::{
    Capture, CaptureQueue, NativeDesktopInput, StreamInputSuspension,
};

const STREAM_START_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
const STREAM_FRAME_BUFFER: usize = 24;
const MAX_PENDING_VIDEO_AGE: Duration = Duration::from_millis(220);
const PENDING_VIDEO_KF_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const STREAM_CONTROL_BUFFER: usize = 32;
const STREAM_AUDIO_BUFFER: usize = 32;
const CURSOR_FENCE_TIMEOUT: Duration = Duration::from_millis(150);
const INPUT_ACK_TIMEOUT: Duration = Duration::from_millis(400);

/// Recorded boot-time startup recovery outcome reported by the Session N Agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentRecoverySummary {
    pub generation: u64,
    pub session_id: u32,
    pub interactive_available: bool,
    pub display_modes_restored: usize,
    pub display_error: Option<String>,
    pub audio_mute_restored: bool,
    pub audio_error: Option<String>,
}

/// Service-side [`SasDispatcher`] executing `SendSAS(FALSE)` directly inside
/// Session 0 (`LocalSystem`) — never delegated over local IPC to the Agent.
pub struct ServiceSasDispatcher {
    dispatch: Arc<dyn Fn() -> (CtrlAltDelOutcome, Option<String>) + Send + Sync>,
}

impl ServiceSasDispatcher {
    /// Custom injectable SAS dispatcher for cross-platform tests.
    pub fn with_fn<F>(f: F) -> Self
    where
        F: Fn() -> (CtrlAltDelOutcome, Option<String>) + Send + Sync + 'static,
    {
        Self {
            dispatch: Arc::new(f),
        }
    }

    /// Production Windows Session 0 SAS dispatcher invoking `sas.dll!SendSAS(FALSE)`.
    #[cfg(windows)]
    pub fn system() -> Self {
        use super::scm::{SasDispatchError, SasDispatched, dispatch_sas};
        // "Sent" is dispatch only. The Session N worker independently reports
        // the observed active desktop and input usability over the agent pipe.
        Self::with_fn(|| match dispatch_sas() {
            Ok(SasDispatched) => (CtrlAltDelOutcome::Sent, None),
            Err(SasDispatchError::PolicyBlocked(message)) => {
                (CtrlAltDelOutcome::PolicyBlocked, Some(message))
            }
            Err(SasDispatchError::Unavailable(message)) => {
                (CtrlAltDelOutcome::Unavailable, Some(message))
            }
        })
    }
}

impl SasDispatcher for ServiceSasDispatcher {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        (self.dispatch)()
    }
}

/// Captured DesktopInput event observed from the Agent (used for both
/// `CaptureQueue` injection and cross-platform test assertions).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentCapturedEvent {
    Motion {
        cursor: Point,
        delta: Point,
        left_held: bool,
    },
    Routed {
        generation: u64,
        input: Input,
    },
}

struct ActiveAgentHandle {
    generation: u64,
    egress: PriorityEgressTx,
    cancel: CancellationToken,
}

#[derive(Default)]
struct ActiveAgentState {
    highest_generation: u64,
    current: Option<ActiveAgentHandle>,
}

enum AgentAudioControl {
    State {
        state: AudioHostState,
        host_muted: bool,
    },
    Reset(AudioResetReason),
}

struct StreamReadyInfo {
    inputs: crate::desktop_stream::InputCapabilities,
    capture: VerifiedCapture,
    topology: DisplayTopology,
}

#[derive(Default)]
struct PendingVideo {
    frames: VecDeque<(Instant, HostStreamItem)>,
    configuration: Option<HostStreamItem>,
    waiting: bool,
    waiting_drops: u64,
    last_kf_request: Option<Instant>,
    failure: Option<io::Error>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PushOutcome {
    signal_backlog: bool,
    request_keyframe: bool,
}

impl PendingVideo {
    fn retire(&mut self) {
        while let Some((_, item)) = self.frames.pop_front() {
            if let HostStreamItem::Reconfigured { .. } = item {
                self.configuration = Some(item);
            }
        }
    }

    fn shed_dependents(&mut self, reason: &'static str) {
        // The handshake and a pending reset cannot request another IDR until
        // their first frame arrives. Keep just that independent anchor.
        let before = self.frames.len();
        let keep = matches!(
            self.frames.front(),
            Some((_, HostStreamItem::Reconfigured { .. }))
        ) || matches!(self.frames.front(), Some((_, HostStreamItem::Frame(frame))) if frame.random_access);
        self.frames.truncate(usize::from(keep));
        self.waiting = true;
        if crate::desktop_stream::diag_log::enabled() {
            crate::desktop_stream::diag_log::emit(
                "host-bridge",
                &format!(
                    "\"event\":\"shed\",\"reason\":\"{}\",\"before\":{},\"kept\":{}",
                    reason,
                    before,
                    usize::from(keep)
                ),
            );
        }
    }

    fn expire(&mut self, now: Instant) -> bool {
        if self.waiting {
            return false;
        }
        let oldest = self.frames.front().and_then(|(_, item)| match item {
            HostStreamItem::Frame(f) if !f.random_access => self.frames.front(),
            _ => self.frames.get(1),
        });
        if oldest
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= MAX_PENDING_VIDEO_AGE)
        {
            self.shed_dependents("expired_220ms");
            return true;
        }
        false
    }

    fn push(&mut self, mut item: HostStreamItem, now: Instant) -> PushOutcome {
        let idr = match &item {
            HostStreamItem::Frame(frame) => frame.random_access,
            HostStreamItem::Reconfigured { .. } => true,
        };
        if idr {
            if self.waiting_drops > 0 && crate::desktop_stream::diag_log::enabled() {
                crate::desktop_stream::diag_log::emit(
                    "host-bridge",
                    &format!("\"event\":\"idr_cleared\",\"waiting_drops\":{}", self.waiting_drops),
                );
            }
            self.waiting_drops = 0;
            self.last_kf_request = None;
            let is_reconfigured = matches!(&item, HostStreamItem::Reconfigured { .. });
            // Only discard queued frames when switching encoder configuration,
            // recovering from a shed (`self.waiting`), or already at capacity.
            // A healthy mid-stream IDR (e.g., seamless bitrate reopen or an
            // overlapping keyframe) must stay in sequence order behind queued
            // P-frames so the QUIC sender does not see an artificial seq gap.
            if is_reconfigured || self.waiting || self.frames.len() >= STREAM_FRAME_BUFFER {
                self.retire();
            }
            if let Some(mut pending) = self.configuration.take()
                && let HostStreamItem::Reconfigured { first_frame, .. } = &mut pending
                && let HostStreamItem::Frame(frame) = &mut item
            {
                std::mem::swap(first_frame, frame);
                item = pending;
            }
            self.waiting = false;
        } else if self.waiting {
            self.waiting_drops += 1;
            let retry_kf = self.last_kf_request.is_none_or(|last| {
                now.saturating_duration_since(last) >= PENDING_VIDEO_KF_RETRY_INTERVAL
            });
            if retry_kf {
                self.last_kf_request = Some(now);
            }
            return PushOutcome {
                signal_backlog: false,
                request_keyframe: retry_kf,
            };
        } else if self.frames.len() == STREAM_FRAME_BUFFER {
            self.shed_dependents("buffer_full");
            self.last_kf_request = Some(now);
            return PushOutcome {
                signal_backlog: true,
                request_keyframe: true,
            };
        } else if self.expire(now) {
            self.last_kf_request = Some(now);
            return PushOutcome {
                signal_backlog: true,
                request_keyframe: true,
            };
        }
        self.frames.push_back((now, item));
        PushOutcome::default()
    }
}

type KeyframeTrigger = Arc<dyn Fn() + Send + Sync>;

struct VideoDelivery {
    pending: Arc<Mutex<PendingVideo>>,
    ready: mpsc::Sender<()>,
    backlog: BacklogSignal,
    request_keyframe: Option<KeyframeTrigger>,
}

pub(crate) struct VideoInbox {
    pending: Arc<Mutex<PendingVideo>>,
    ready: mpsc::Receiver<()>,
    backlog: BacklogSignal,
    request_keyframe: Option<KeyframeTrigger>,
}

fn video_mailbox(backlog: BacklogSignal) -> (VideoDelivery, VideoInbox) {
    video_mailbox_with_keyframe(backlog, None)
}

fn video_mailbox_with_keyframe(
    backlog: BacklogSignal,
    request_keyframe: Option<KeyframeTrigger>,
) -> (VideoDelivery, VideoInbox) {
    let pending = Arc::<Mutex<PendingVideo>>::default();
    let (tx, rx) = mpsc::channel(1);
    (
        VideoDelivery {
            pending: pending.clone(),
            ready: tx,
            backlog: backlog.clone(),
            request_keyframe: request_keyframe.clone(),
        },
        VideoInbox {
            pending,
            ready: rx,
            backlog,
            request_keyframe,
        },
    )
}

impl VideoDelivery {
    fn push(&self, item: HostStreamItem) {
        let outcome = self.pending.lock().unwrap().push(item, Instant::now());
        if outcome.signal_backlog {
            self.backlog.signal();
        }
        if outcome.request_keyframe
            && let Some(trigger) = &self.request_keyframe
        {
            trigger();
        }
        let _ = self.ready.try_send(());
    }

    fn fail(&self, err: io::Error) {
        // This terminal slot is independent of every picture and wake credit.
        self.pending.lock().unwrap().failure = Some(err);
        let _ = self.ready.try_send(());
    }
}

impl VideoInbox {
    pub(crate) async fn recv(&mut self) -> Option<io::Result<HostStreamItem>> {
        loop {
            let mut request_kf = false;
            let result = {
                let mut queue = self.pending.lock().unwrap();
                if let Some(error) = queue.failure.take() {
                    queue.frames.clear();
                    self.ready.close();
                    return Some(Err(error));
                }
                let now = Instant::now();
                if queue.expire(now) {
                    queue.last_kf_request = Some(now);
                    self.backlog.signal();
                    request_kf = true;
                }
                if let Some((_, item)) = queue.frames.pop_front() {
                    if queue.waiting {
                        self.backlog.signal();
                    }
                    Some(Ok(item))
                } else {
                    None
                }
            };
            if request_kf && let Some(trigger) = &self.request_keyframe {
                trigger();
            }
            if let Some(item) = result {
                return Some(item);
            }
            self.ready.recv().await?;
        }
    }
}

impl CaptureFrames for VideoInbox {
    async fn recv(&mut self) -> Option<io::Result<HostStreamItem>> {
        VideoInbox::recv(self).await
    }
}

struct ReadyAgentStream {
    input_generation: Arc<AtomicU64>,
    stream_id: u64,
    ready: StreamReadyInfo,
    egress: PriorityEgressTx,
    bridge_cancel: CancellationToken,
    frames_rx: VideoInbox,
    controls_rx: mpsc::Receiver<HostControlItem>,
    control_task: tokio::task::JoinHandle<()>,
    audio: Arc<AudioInbox<AgentAudioControl>>,
}

#[derive(Clone)]
struct PendingStreamReconfigure {
    reconfigure_epoch: u64,
    capture: VerifiedCapture,
    topology: Option<DisplayTopology>,
}

struct CoalescedCursorSlot {
    pending: Mutex<Option<CursorUpdate>>,
    notify: tokio::sync::Notify,
}

impl CoalescedCursorSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
        })
    }

    /// Stores `next`, preserving any previously queued `CursorShape` when `next`
    /// is a visibility-only delta (`shape: None, clear_shape: false`).
    fn push(&self, mut next: CursorUpdate) {
        let mut slot = self.pending.lock().unwrap();
        if let Some(prev) = slot.take()
            && next.shape.is_none()
            && !next.clear_shape
            && prev.shape.is_some()
        {
            next.shape = prev.shape;
        }
        *slot = Some(next);
        drop(slot);
        self.notify.notify_one();
    }

    fn take(&self) -> Option<CursorUpdate> {
        self.pending.lock().unwrap().take()
    }
}

async fn pump_reliable_controls(
    mut displays_rx: watch::Receiver<Option<DisplayTopology>>,
    cursor_slot: Arc<CoalescedCursorSlot>,
    mut host_telemetry_rx: watch::Receiver<Option<u64>>,
    controls_tx: mpsc::Sender<HostControlItem>,
    cancel: CancellationToken,
) {
    #[derive(Clone, Copy)]
    enum ControlKind {
        Displays,
        Cursor,
        Telemetry,
    }
    loop {
        let kind = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            changed = displays_rx.changed() => {
                if changed.is_err() { break; }
                ControlKind::Displays
            }
            _ = cursor_slot.notify.notified() => ControlKind::Cursor,
            changed = host_telemetry_rx.changed() => {
                if changed.is_err() { break; }
                ControlKind::Telemetry
            }
        };
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            permit = controls_tx.reserve() => {
                let Ok(permit) = permit else { break; };
                permit
            }
        };
        match kind {
            ControlKind::Displays => {
                // Read after reserving downstream space so updates that arrive
                // while the consumer is blocked collapse to the newest topology.
                if let Some(topology) = displays_rx.borrow_and_update().clone() {
                    permit.send(HostControlItem::Displays(topology));
                }
            }
            ControlKind::Cursor => {
                if let Some(cursor) = cursor_slot.take() {
                    permit.send(HostControlItem::Cursor(cursor));
                }
            }
            ControlKind::Telemetry => {
                if let Some(encode_us) = *host_telemetry_rx.borrow_and_update() {
                    permit.send(HostControlItem::Telemetry { encode_us });
                }
            }
        }
    }
}

struct ActiveStreamBridge {
    input_generation: Arc<AtomicU64>,
    latest_reconfigure: Arc<AtomicU64>,
    inputs: crate::desktop_stream::InputCapabilities,
    session: SessionScope,
    agent_generation: u64,
    ready_tx: Option<oneshot::Sender<Result<StreamReadyInfo, io::Error>>>,
    frames_tx: VideoDelivery,
    displays_tx: watch::Sender<Option<DisplayTopology>>,
    cursor_slot: Arc<CoalescedCursorSlot>,
    host_telemetry_tx: watch::Sender<Option<u64>>,
    audio: Arc<AudioInbox<AgentAudioControl>>,
    media: MediaReceiver,
    pending_reconfigure: Option<PendingStreamReconfigure>,
    cancel: CancellationToken,
}

impl ActiveStreamBridge {
    fn fail(&mut self, err: io::Error) {
        if self.cancel.is_cancelled() {
            return;
        }
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(err));
        } else {
            self.frames_tx.fail(err);
        }
        self.cancel.cancel();
    }

    fn push_audio_control(&mut self, control: AgentAudioControl) {
        if self.cancel.is_cancelled() {
            return;
        }
        let reset = match &control {
            AgentAudioControl::Reset(_) => Some(self.media.next_audio_epoch()),
            AgentAudioControl::State { .. } => None,
        };
        if !self.audio.push_control(control, reset) {
            self.fail(io::Error::other(
                "Desktop Agent audio control backlog exhausted",
            ));
        } else if let Some(epoch) = reset {
            self.media.reset_audio(epoch);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum InputAck {
    Route(u64),
    Place { generation: u64, motion_seq: u64 },
}

#[derive(Default)]
struct InputConfirmations {
    agent_generation: Option<u64>,
    next_motion_seq: u64,
    submitted_motion_seq: u64,
    acknowledged_motion_seq: u64,
    physical_cursor: Point,
    receiving: bool,
    motion_error: Option<(u64, InputFailure)>,
    pending: HashMap<InputAck, Option<Result<(), InputFailure>>>,
}

impl InputConfirmations {
    fn echo(&mut self, seq: u64, point: Point) {
        if seq > self.acknowledged_motion_seq && seq <= self.submitted_motion_seq {
            self.physical_cursor = point;
            self.acknowledged_motion_seq = seq;
            if self
                .motion_error
                .as_ref()
                .is_some_and(|(failed, _)| *failed <= seq)
            {
                self.motion_error = None;
            }
        }
    }

    fn observe_local_cursor(&mut self, point: Point) {
        if self.submitted_motion_seq == self.acknowledged_motion_seq {
            self.physical_cursor = point;
        }
    }

    fn begin_motion(&mut self) -> u64 {
        self.next_motion_seq += 1;
        self.submitted_motion_seq = self.next_motion_seq;
        self.submitted_motion_seq
    }
}

// Synchronous DesktopHost callers cannot drive the pipe themselves. Give up
// the Tokio executor slot in production; a current-thread caller must offload
// to a blocking thread when the peer is on the same executor.
fn wait_for_agent<T>(wait: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

struct AgentDesktopInputState {
    interactive: AtomicBool,
    capture_enabled: AtomicBool,
    focus_generation: AtomicU64,
    monitors: Mutex<Arc<[Rect]>>,
    refresh_hz: Mutex<Vec<Option<u16>>>,
    confirmations: Mutex<InputConfirmations>,
    confirmed: Condvar,
    held: Mutex<(Instant, HeldInput)>,
    active_route: Mutex<Option<(u64, FocusStop)>>,
    #[cfg(any(windows, test))]
    capture_queue: Mutex<Option<Arc<CaptureQueue>>>,
    captured_observer: Mutex<Option<mpsc::UnboundedSender<AgentCapturedEvent>>>,
}

impl Default for AgentDesktopInputState {
    fn default() -> Self {
        Self {
            interactive: AtomicBool::new(false),
            capture_enabled: AtomicBool::new(false),
            focus_generation: AtomicU64::new(0),
            monitors: Mutex::new(Arc::from([])),
            refresh_hz: Mutex::new(Vec::new()),
            confirmations: Mutex::new(InputConfirmations::default()),
            confirmed: Condvar::new(),
            held: Mutex::new((Instant::now(), HeldInput::default())),
            active_route: Mutex::new(None),
            #[cfg(any(windows, test))]
            capture_queue: Mutex::new(None),
            captured_observer: Mutex::new(None),
        }
    }
}

impl AgentDesktopInputState {
    fn reset_on_disconnect(&self) {
        {
            let mut state = self.confirmations.lock().unwrap();
            *state = InputConfirmations::default();
            self.interactive.store(false, Ordering::Release);
        }
        self.confirmed.notify_all();
        *self.monitors.lock().unwrap_or_else(|e| e.into_inner()) = Arc::from([]);
        self.refresh_hz
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.focus_generation.fetch_add(1, Ordering::AcqRel);
        *self.held.lock().unwrap() = (Instant::now(), HeldInput::default());
        if let Some((_, stop)) = self.active_route.lock().unwrap().take() {
            stop.end(DesktopInputEndReason::Disconnected);
        }
    }

    fn apply_snapshot(
        &self,
        interactive: bool,
        monitors: Vec<Rect>,
        cursor: Point,
        refresh_hz: Vec<Option<u16>>,
    ) {
        *self.monitors.lock().unwrap_or_else(|e| e.into_inner()) = Arc::from(monitors);
        *self.refresh_hz.lock().unwrap_or_else(|e| e.into_inner()) = refresh_hz;
        let mut state = self.confirmations.lock().unwrap();
        state.observe_local_cursor(cursor);
        self.interactive.store(interactive, Ordering::Release);
        self.confirmed.notify_all();
    }

    fn acknowledge(&self, ack: InputAck, result: Result<(), InputFailure>) {
        if let Some(slot) = self.confirmations.lock().unwrap().pending.get_mut(&ack)
            && slot.is_none()
        {
            *slot = Some(result);
            self.confirmed.notify_all();
        }
    }

    fn motion_failed(&self, seq: u64, error: InputFailure) {
        let mut state = self.confirmations.lock().unwrap();
        if seq > state.acknowledged_motion_seq
            && seq <= state.submitted_motion_seq
            && state
                .motion_error
                .as_ref()
                .is_none_or(|(failed, _)| *failed <= seq)
        {
            state.motion_error = Some((seq, error));
            self.confirmed.notify_all();
        }
    }

    fn wait_ack(&self, agent_generation: u64, ack: InputAck) -> io::Result<()> {
        wait_for_agent(|| {
            let state = self.confirmations.lock().unwrap();
            let (mut state, _) = self
                .confirmed
                .wait_timeout_while(state, INPUT_ACK_TIMEOUT, |state| {
                    state.agent_generation == Some(agent_generation)
                        && state.pending.get(&ack).is_some_and(Option::is_none)
                })
                .unwrap();
            if state.agent_generation != Some(agent_generation) {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Desktop Agent disconnected",
                ));
            }
            match state.pending.remove(&ack).flatten() {
                Some(result) => result.map_err(InputFailure::into_io_error),
                None => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Desktop Agent input acknowledgment timed out",
                )),
            }
        })
    }

    fn cursor(&self) -> io::Result<Point> {
        let state = self.confirmations.lock().unwrap();
        if !self.interactive.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Desktop Agent input is unavailable",
            ));
        }
        let agent = state.agent_generation;
        let target = state.submitted_motion_seq;
        if state.acknowledged_motion_seq >= target {
            return Ok(state.physical_cursor);
        }
        drop(state);
        wait_for_agent(|| {
            let state = self.confirmations.lock().unwrap();
            let (state, _) = self
                .confirmed
                .wait_timeout_while(state, CURSOR_FENCE_TIMEOUT, |state| {
                    state.agent_generation == agent
                        && self.interactive.load(Ordering::Acquire)
                        && state.acknowledged_motion_seq < target
                        && state
                            .motion_error
                            .as_ref()
                            .is_none_or(|(seq, _)| *seq < target)
                })
                .unwrap();
            if state.agent_generation != agent || !self.interactive.load(Ordering::Acquire) {
                Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Desktop Agent input is unavailable",
                ))
            } else if state.acknowledged_motion_seq >= target {
                Ok(state.physical_cursor)
            } else if let Some((seq, error)) = &state.motion_error
                && *seq >= target
            {
                Err(error.clone().into_io_error())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Desktop Agent physical cursor echo timed out",
                ))
            }
        })
    }

    fn fail_focus_waiters(&self, generation: u64, reason: DesktopInputEndReason) {
        let mut state = self.confirmations.lock().unwrap();
        let failure = InputFailure::new(
            "focus fence",
            io::Error::other(format!("DesktopInput focus ended: {reason:?}")),
        );
        for (ack, result) in &mut state.pending {
            let focus = match ack {
                InputAck::Route(focus)
                | InputAck::Place {
                    generation: focus, ..
                } => *focus,
            };
            if focus <= generation && result.as_ref().is_none_or(Result::is_ok) {
                *result = Some(Err(failure.clone()));
            }
        }
        let seq = state.submitted_motion_seq;
        if seq > state.acknowledged_motion_seq
            && state
                .motion_error
                .as_ref()
                .is_none_or(|(failed, _)| *failed < seq)
        {
            state.motion_error = Some((seq, failure));
        }
        self.confirmed.notify_all();
    }

    fn reset_motion_fence(&self) {
        let mut state = self.confirmations.lock().unwrap();
        // Cancel old echoes without promoting the last prediction to a
        // physical coordinate. New local snapshots can now update the cache.
        let seq = state.submitted_motion_seq;
        if seq > state.acknowledged_motion_seq {
            if state
                .motion_error
                .as_ref()
                .is_none_or(|(failed, _)| *failed < seq)
            {
                state.motion_error = Some((
                    seq,
                    InputFailure::new(
                        "cursor fence",
                        io::Error::other("DesktopInput focus ended before motion was confirmed"),
                    ),
                ));
            }
            state.submitted_motion_seq = state.acknowledged_motion_seq;
            self.confirmed.notify_all();
        }
    }

    fn push_captured(&self, event: AgentCapturedEvent) {
        if let Some(observer) = self.captured_observer.lock().unwrap().as_ref() {
            let _ = observer.send(event);
        }
        #[cfg(any(windows, test))]
        if let Some(queue) = self.capture_queue.lock().unwrap().as_ref() {
            match event {
                AgentCapturedEvent::Motion {
                    cursor,
                    delta,
                    left_held,
                } => {
                    let mut state = self.confirmations.lock().unwrap();
                    // A coalesced local hook event can arrive after the P0
                    // landing ack. It cannot replace the incoming route's
                    // physical position sample.
                    if !state.receiving {
                        state.observe_local_cursor(cursor);
                    }
                    drop(state);
                    #[cfg(windows)]
                    {
                        queue.push(Capture::Motion {
                            cursor,
                            delta,
                            left_held,
                        });
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = (delta, left_held);
                    }
                }
                AgentCapturedEvent::Routed { generation, input } => {
                    queue.push(Capture::Event {
                        generation,
                        captured_at: Instant::now(),
                        input,
                    });
                }
            }
        }
    }
}

/// Service-side hub managing the currently connected Session N Desktop Agent
/// generation, routing both `DesktopStream` and `DesktopInput` traffic over the
/// single Agent IPC pipe, and cleaning up cleanly across Agent restarts.
pub struct AgentBridgeHub {
    next_stream_id: AtomicU64,
    active_agent: Mutex<ActiveAgentState>,
    agent_lifecycle: Mutex<()>,
    agent_state_tx: watch::Sender<Option<(u64, u32)>>,
    active_stream: Mutex<Option<ActiveStreamBridge>>,
    desktop_input: Arc<AgentDesktopInputState>,
    data_dir: Mutex<Option<std::path::PathBuf>>,
    host_mute_lock: Mutex<()>,
    host_mute_enabled: AtomicBool,
    audio_exclude_pid: Mutex<Option<u32>>,
    sas_dispatcher: Arc<dyn SasDispatcher>,
    on_agent_disconnect: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    last_recovery_report: Mutex<Option<AgentRecoverySummary>>,
    #[cfg(windows)]
    drag: std::sync::OnceLock<ServiceDrag>,
}

#[cfg(windows)]
struct ServiceDrag {
    host: Arc<CompanionDesktopDragHost>,
    adapter: Mutex<Option<Arc<DragHostAttachAdapter>>>,
}

/// Advertise drag before the node opens, without giving the collaboration hub
/// a strong reference back to an agent or desktop-input host.
#[cfg(windows)]
struct ServiceDragHandler(std::sync::Weak<AgentBridgeHub>);

#[cfg(windows)]
impl CollabSubsystemHandler for ServiceDragHandler {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_FILE_DRAG_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        if attachment
            .conn
            .capabilities()
            .iter()
            .any(|cap| cap == CAP_FILE_DRAG_V1)
            && let Some(hub) = self.0.upgrade()
            && let Some(drag) = hub.drag.get()
        {
            let adapter = drag.adapter.lock().unwrap();
            if let Some(adapter) = adapter.as_ref() {
                adapter.on_attach(attachment);
            } else {
                drag.host.on_attach(attachment);
            }
        }
    }

    fn on_detach(&self, bridge_id: u64, reason: &str) {
        if let Some(hub) = self.0.upgrade()
            && let Some(drag) = hub.drag.get()
        {
            let _adapter = drag.adapter.lock().unwrap();
            drag.host.on_detach(bridge_id, reason);
        }
    }

    fn handle_message(
        self: Arc<Self>,
        bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        let Some(hub) = self.0.upgrade() else {
            return false;
        };
        hub.drag
            .get()
            .is_some_and(|drag| drag.host.clone().handle_message(bridge_id, conn, message))
    }
}

impl AgentBridgeHub {
    pub fn new(sas_dispatcher: Arc<dyn SasDispatcher>) -> Arc<Self> {
        let (agent_state_tx, _) = watch::channel(None);
        Arc::new(Self {
            next_stream_id: AtomicU64::new(1),
            active_agent: Mutex::new(ActiveAgentState::default()),
            agent_lifecycle: Mutex::new(()),
            agent_state_tx,
            active_stream: Mutex::new(None),
            desktop_input: Arc::new(AgentDesktopInputState::default()),
            data_dir: Mutex::new(None),
            host_mute_lock: Mutex::new(()),
            // Default to enabled when unset, matching `docs/specs/services/stream.md`.
            host_mute_enabled: AtomicBool::new(true),
            audio_exclude_pid: Mutex::new(None),
            sas_dispatcher,
            on_agent_disconnect: Mutex::new(None),
            last_recovery_report: Mutex::new(None),
            #[cfg(windows)]
            drag: std::sync::OnceLock::new(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn configure_companion_drag(self: &Arc<Self>, collab: &Arc<CollabHub>) {
        if self
            .drag
            .set(ServiceDrag {
                host: CompanionDesktopDragHost::new(collab.clone()),
                adapter: Mutex::new(None),
            })
            .is_ok()
        {
            collab.register_handler(Arc::new(ServiceDragHandler(Arc::downgrade(self))));
        }
    }

    #[cfg(windows)]
    pub(crate) async fn install_desktop_input(
        self: &Arc<Self>,
        client: &crate::native_client::NativeClient,
    ) {
        let captured = Arc::new(CaptureQueue::default());
        self.bind_capture_queue(Arc::clone(&captured));
        let drag = self.drag.get();
        let drag_host = drag.map(|drag| {
            Arc::clone(&drag.host) as Arc<dyn crate::native_desktop_input::DesktopDragHost>
        });
        if let Err(err) = client
            .install_desktop_input_with_hosts(captured, self.desktop_input_host(), drag_host)
            .await
        {
            warn!(%err, "failed to install AgentDesktopHost on Session 0 NativeClient");
        }
        if let Some(drag) = drag {
            let mut adapter = drag.adapter.lock().unwrap();
            *adapter = Some(DragHostAttachAdapter::new(
                drag.host.clone(),
                client.runtime().desktop_input.clone(),
            ));
        }
    }

    /// Loads the persisted machine host auto-mute preference from `data_dir`
    /// (defaulting to `true` when unset) and remembers `data_dir` so future
    /// stream starts pick up persisted preference updates.
    pub fn load_host_mute_pref_from_data_dir(&self, data_dir: &std::path::Path) -> bool {
        let _guard = self
            .host_mute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *self.data_dir.lock().unwrap() = Some(data_dir.to_path_buf());
        let enabled = ViewerPrefsStore::open(data_dir.to_path_buf())
            .current()
            .host_mute_enabled;
        self.set_host_mute_enabled(enabled);
        enabled
    }

    /// Returns the currently cached host auto-mute preference.
    pub fn host_mute_enabled(&self) -> bool {
        self.host_mute_enabled.load(Ordering::Acquire)
    }

    /// Persists `host_mute_enabled` into `data_dir` and propagates the change
    /// live to any attached Session N Desktop Agent. Serialized behind
    /// `host_mute_lock` so concurrent updates cannot reorder disk vs live state.
    pub fn save_host_mute_pref(&self, data_dir: &std::path::Path, enabled: bool) -> io::Result<()> {
        let _guard = self
            .host_mute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *self.data_dir.lock().unwrap() = Some(data_dir.to_path_buf());
        let store = ViewerPrefsStore::open(data_dir.to_path_buf());
        store.update(|prefs| prefs.host_mute_enabled = enabled)?;
        self.set_host_mute_enabled(enabled);
        Ok(())
    }

    fn current_host_mute_enabled_locked(&self) -> bool {
        if let Some(dir) = self.data_dir.lock().unwrap().clone() {
            let enabled = ViewerPrefsStore::open(dir).current().host_mute_enabled;
            self.host_mute_enabled.store(enabled, Ordering::Release);
            return enabled;
        }
        self.host_mute_enabled.load(Ordering::Acquire)
    }

    fn publish_initial_host_mute(&self, egress: &PriorityEgressTx) {
        let _guard = self
            .host_mute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let host_mute_enabled = self.current_host_mute_enabled_locked();
        egress.send_p0_control(ControlMessage::StreamHostMuteChanged { host_mute_enabled });
    }

    fn send_stream_start_serialized(
        &self,
        egress: &PriorityEgressTx,
        stream_id: u64,
        settings: StreamSettings,
        candidates: &[Codec],
    ) -> bool {
        let _guard = self
            .host_mute_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let host_mute_enabled = self.current_host_mute_enabled_locked();
        egress.send_p0_control(if candidates.len() == 1 {
            ControlMessage::StreamStart {
                stream_id,
                settings,
                host_mute_enabled,
            }
        } else {
            ControlMessage::StreamStartOffer {
                stream_id,
                settings,
                host_mute_enabled,
                candidates: candidates.to_vec(),
            }
        })
    }

    pub fn subscribe_agent_state(&self) -> watch::Receiver<Option<(u64, u32)>> {
        self.agent_state_tx.subscribe()
    }

    pub fn active_agent_info(&self) -> Option<(u64, u32)> {
        *self.agent_state_tx.borrow()
    }

    pub fn last_recovery_report(&self) -> Option<AgentRecoverySummary> {
        self.last_recovery_report.lock().unwrap().clone()
    }

    pub fn set_on_agent_disconnect(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.on_agent_disconnect.lock().unwrap() = Some(callback);
    }

    pub fn clear_on_agent_disconnect(&self) {
        *self.on_agent_disconnect.lock().unwrap() = None;
    }

    /// Requests graceful shutdown of the active Desktop Agent over P0 so it can
    /// release held inputs, restore display mode, and unmute audio cleanly
    /// before forced process termination.
    pub fn request_graceful_shutdown(&self, generation: u64, reason: &str) -> bool {
        let egress = {
            let state = self.active_agent.lock().unwrap();
            state
                .current
                .as_ref()
                .filter(|agent| generation == 0 || agent.generation == generation)
                .map(|agent| agent.egress.clone())
        };
        let Some(egress) = egress else {
            return false;
        };
        egress.send_p0_control(ControlMessage::Shutdown {
            reason: Some(reason.to_owned()),
        })
    }

    #[cfg(any(windows, test))]
    pub(crate) fn bind_capture_queue(&self, queue: Arc<CaptureQueue>) {
        *self.desktop_input.capture_queue.lock().unwrap() = Some(queue);
    }

    /// Attaches an observer receiving decoded captured desktop input events
    /// from the Agent (used in cross-platform integration tests).
    pub(crate) fn set_captured_event_observer(
        &self,
        tx: mpsc::UnboundedSender<AgentCapturedEvent>,
    ) {
        *self.desktop_input.captured_observer.lock().unwrap() = Some(tx);
    }

    /// Updates live host auto-mute preference and forwards it to any active Agent.
    pub fn set_host_mute_enabled(&self, enabled: bool) {
        self.host_mute_enabled.store(enabled, Ordering::Release);
        if let Some(egress) = self.active_egress() {
            egress.send_p0_control(ControlMessage::StreamHostMuteChanged {
                host_mute_enabled: enabled,
            });
        }
    }

    /// Updates active UserCompanion PID for WASAPI Process Loopback self-echo
    /// exclusion and forwards it immediately to any active Agent.
    pub fn set_audio_exclude_pid(&self, pid: Option<u32>) {
        let changed = {
            let mut slot = self.audio_exclude_pid.lock().unwrap();
            if *slot == pid {
                false
            } else {
                *slot = pid;
                true
            }
        };
        if changed && let Some(egress) = self.active_egress() {
            egress.send_p0_control(ControlMessage::StreamAudioExcludePid { pid });
        }
    }

    /// Creates a [`DesktopStreamHost`] adapter backed by this hub.
    pub fn desktop_stream_host(self: &Arc<Self>) -> Arc<AgentDesktopStreamHost> {
        Arc::new(AgentDesktopStreamHost {
            hub: Arc::clone(self),
        })
    }

    /// Creates a [`DesktopHost`] adapter backed by this hub.
    pub fn desktop_input_host(self: &Arc<Self>) -> Arc<AgentDesktopHost> {
        Arc::new(AgentDesktopHost {
            hub: Arc::clone(self),
        })
    }

    fn active_egress(&self) -> Option<PriorityEgressTx> {
        self.active_agent
            .lock()
            .unwrap()
            .current
            .as_ref()
            .map(|agent| agent.egress.clone())
    }

    fn active_egress_with_generation(&self) -> Option<(u64, PriorityEgressTx)> {
        self.active_agent
            .lock()
            .unwrap()
            .current
            .as_ref()
            .map(|agent| (agent.generation, agent.egress.clone()))
    }

    /// Runs the full-duplex Service-side bridge loop for one already-handshaked
    /// Desktop Agent transport (`generation`, `session_id`) until disconnect or
    /// cancellation.
    ///
    /// On disconnect, immediately fails any active stream bound to this
    /// generation, releases held DesktopInput state, and leaves the hub ready
    /// to accept the next Agent generation.
    pub async fn serve_agent_transport<S>(
        self: &Arc<Self>,
        stream: S,
        generation: u64,
        session_id: u32,
        shutdown: CancellationToken,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.serve_agent_transport_with_reader(
            stream,
            FrameReader::new(),
            generation,
            session_id,
            shutdown,
        )
        .await
    }

    /// Same as [`Self::serve_agent_transport`], preserving any already-buffered
    /// bytes inside `reader` from [`super::ipc::complete_agent_server_handshake`].
    pub async fn serve_agent_transport_with_reader<S>(
        self: &Arc<Self>,
        stream: S,
        mut reader: FrameReader,
        generation: u64,
        session_id: u32,
        shutdown: CancellationToken,
    ) -> Result<(), IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader_half, writer_half) = tokio::io::split(stream);
        let (egress_tx, egress_rx) = priority_egress_channel();
        let link_cancel = shutdown.child_token();

        // Serialize generation transitions and disconnect callbacks. Frame state
        // changes hold active_agent, so an older reader cannot write after replacement.
        {
            let _lifecycle = self
                .agent_lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let replaced = {
                let mut state = self.active_agent.lock().unwrap_or_else(|e| e.into_inner());
                if generation <= state.highest_generation {
                    return Err(IpcError::ProtocolViolation(format!(
                        "rejecting obsolete Desktop Agent generation={generation} (highest attached={})",
                        state.highest_generation
                    )));
                }
                let previous = state.current.take();
                if previous.is_some() {
                    self.desktop_input.reset_on_disconnect();
                }
                self.desktop_input
                    .confirmations
                    .lock()
                    .unwrap()
                    .agent_generation = Some(generation);
                state.highest_generation = generation;
                egress_tx.send_p0_control(ControlMessage::DesktopInputCapture {
                    enabled: self.desktop_input.capture_enabled.load(Ordering::Acquire),
                });
                state.current = Some(ActiveAgentHandle {
                    generation,
                    egress: egress_tx.clone(),
                    cancel: link_cancel.clone(),
                });
                self.agent_state_tx
                    .send_replace(Some((generation, session_id)));
                previous
            };
            if let Some(prev) = replaced {
                prev.egress.close();
                prev.cancel.cancel();
                self.fail_stream_for_generation(
                    prev.generation,
                    "Desktop Agent replaced by newer generation",
                );
            }
        }

        // Replay sticky audio state onto the new Agent generation on P0.
        self.publish_initial_host_mute(&egress_tx);
        let exclude_pid = *self.audio_exclude_pid.lock().unwrap();
        egress_tx.send_p0_control(ControlMessage::StreamAudioExcludePid { pid: exclude_pid });

        let writer_cancel = link_cancel.clone();
        let mut writer_task = tokio::spawn(async move {
            egress_rx
                .run_writer(writer_half, WRITE_TIMEOUT, writer_cancel)
                .await
        });

        let read_result: Result<(), IpcError> = loop {
            let frame = tokio::select! {
                biased;
                _ = link_cancel.cancelled() => {
                    egress_tx.send_p0_control(ControlMessage::Shutdown {
                        reason: Some("service_link_cancelled".to_owned()),
                    });
                    break Ok(());
                }
                writer_res = &mut writer_task => {
                    match writer_res {
                        Ok(Ok(())) => break Ok(()),
                        Ok(Err(err)) => break Err(err),
                        Err(err) => {
                            break Err(IpcError::Io(io::Error::other(format!(
                                "agent egress writer panicked: {err}"
                            ))));
                        }
                    }
                }
                read_res = reader.read_frame(&mut reader_half) => {
                    match read_res {
                        Ok(frame) => frame,
                        Err(err) => break Err(err),
                    }
                }
            };
            if self.handle_agent_frame(generation, session_id, &egress_tx, frame) {
                break Ok(());
            }
        };

        self.cleanup_generation(generation);
        egress_tx.close();
        link_cancel.cancel();
        if !writer_task.is_finished() {
            let _ = tokio::time::timeout(Duration::from_millis(500), writer_task).await;
        }

        read_result
    }

    fn handle_agent_frame(
        &self,
        generation: u64,
        session_id: u32,
        egress: &PriorityEgressTx,
        frame: IpcFrame,
    ) -> bool {
        let state = self.active_agent.lock().unwrap_or_else(|e| e.into_inner());
        if !state
            .current
            .as_ref()
            .is_some_and(|agent| agent.generation == generation)
        {
            return false;
        }
        match frame {
            IpcFrame::Control(msg) => match msg {
                ControlMessage::Ping { seq } => {
                    egress.send_p0_control(ControlMessage::Pong { seq });
                }
                ControlMessage::Pong { .. } => {}
                ControlMessage::StartupRecoveryReport {
                    interactive_available,
                    display_modes_restored,
                    display_error,
                    audio_mute_restored,
                    audio_error,
                } => {
                    info!(
                        generation,
                        session_id,
                        interactive_available,
                        display_modes_restored,
                        ?display_error,
                        audio_mute_restored,
                        ?audio_error,
                        "Desktop Agent reported startup recovery"
                    );
                    *self.last_recovery_report.lock().unwrap() = Some(AgentRecoverySummary {
                        generation,
                        session_id,
                        interactive_available,
                        display_modes_restored,
                        display_error,
                        audio_mute_restored,
                        audio_error,
                    });
                }
                ControlMessage::StreamReady {
                    stream_id,
                    codec,
                    encoder_implementation,
                    width,
                    height,
                    topology,
                    supported_codecs,
                } => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                        && let Some(tx) = stream.ready_tx.take()
                    {
                        let capture = VerifiedCapture::from_agent(
                            codec,
                            width,
                            height,
                            encoder_implementation,
                        )
                        .map(|c| c.with_supported_codecs(supported_codecs));
                        let _ = tx.send(capture.map(|capture| StreamReadyInfo {
                            inputs: stream.inputs,
                            capture,
                            topology,
                        }));
                    }
                }
                ControlMessage::StreamFailed { stream_id, message } => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                    {
                        stream.fail(io::Error::other(message));
                    }
                }
                ControlMessage::StreamReconfigured {
                    stream_id,
                    reconfigure_epoch,
                    codec,
                    encoder_implementation,
                    width,
                    height,
                    topology,
                } => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                        && !stream.cancel.is_cancelled()
                        && stream.media.reset_video(reconfigure_epoch)
                    {
                        match VerifiedCapture::from_agent(
                            codec,
                            width,
                            height,
                            encoder_implementation,
                        ) {
                            Ok(capture) => {
                                stream
                                    .latest_reconfigure
                                    .store(reconfigure_epoch, Ordering::Release);
                                stream.pending_reconfigure = Some(PendingStreamReconfigure {
                                    reconfigure_epoch,
                                    capture,
                                    topology,
                                });
                            }
                            Err(error) => stream.fail(error),
                        }
                    }
                }
                ControlMessage::StreamDisplaysChanged {
                    stream_id,
                    topology,
                } => {
                    let slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_ref()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                        && !stream.cancel.is_cancelled()
                    {
                        stream.displays_tx.send_replace(Some(topology));
                    }
                }
                ControlMessage::StreamHostTelemetry {
                    stream_id,
                    encode_us,
                } => {
                    let slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_ref()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                        && !stream.cancel.is_cancelled()
                    {
                        stream.host_telemetry_tx.send_replace(Some(encode_us));
                    }
                }
                ControlMessage::StreamAudioState {
                    stream_id,
                    state,
                    host_muted,
                } => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                    {
                        stream.push_audio_control(AgentAudioControl::State { state, host_muted });
                    }
                }
                ControlMessage::StreamAudioReset { stream_id, reason } => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.session.stream_id == stream_id
                        && stream.agent_generation == generation
                    {
                        stream.push_audio_control(AgentAudioControl::Reset(reason));
                    }
                }
                ControlMessage::DesktopInputSnapshot {
                    interactive,
                    monitors,
                    cursor,
                    refresh_hz,
                } => {
                    self.desktop_input
                        .apply_snapshot(interactive, monitors, cursor, refresh_hz);
                }
                ControlMessage::DesktopInputCursorEcho { point, motion_seq } => {
                    self.desktop_input
                        .confirmations
                        .lock()
                        .unwrap()
                        .echo(motion_seq, point);
                    self.desktop_input.confirmed.notify_all();
                }
                ControlMessage::DesktopInputHeldState {
                    keys,
                    buttons,
                    dragging,
                } => {
                    let mut held = HeldInput {
                        keys: keys
                            .into_iter()
                            .map(|(page, usage)| PhysicalKey { page, usage })
                            .collect(),
                        buttons: BTreeSet::new(),
                        dragging,
                    };
                    for raw in buttons {
                        if let Ok(button) = decode_button(raw) {
                            held.buttons.insert(button);
                        }
                    }
                    *self.desktop_input.held.lock().unwrap() = (Instant::now(), held);
                }
                ControlMessage::DesktopInputFocusEnded {
                    generation: focus_gen,
                    reason,
                } => {
                    let before = self
                        .desktop_input
                        .focus_generation
                        .fetch_max(focus_gen.saturating_add(1), Ordering::AcqRel);
                    let mut route = self.desktop_input.active_route.lock().unwrap();
                    let active_ended = route.as_ref().is_some_and(|(active, _)| {
                        *active == focus_gen
                            || (reason == DesktopInputEndReason::InputQueueFull
                                && *active <= focus_gen)
                    });
                    if active_ended {
                        let (_, stop) = route.take().expect("active route matched");
                        stop.end(reason);
                    }
                    if active_ended || before <= focus_gen {
                        self.desktop_input
                            .fail_focus_waiters(focus_gen.max(before), reason);
                    }
                }
                ControlMessage::Shutdown { reason } => {
                    info!(
                        generation,
                        session_id,
                        ?reason,
                        "Desktop Agent sent Shutdown"
                    );
                    return true;
                }
                other => {
                    warn!(
                        generation,
                        session_id,
                        ?other,
                        "ignoring unexpected control frame from Desktop Agent"
                    );
                }
            },
            IpcFrame::Binary(bin) => match bin.channel {
                BinaryChannelKind::VideoFrame => {
                    // This pipe is the sole ordered reader. Allow input and
                    // disconnects through both locks while assembling bytes.
                    let mut reader = {
                        let slot = self.active_stream.lock().unwrap();
                        let Some(stream) = slot.as_ref().filter(|s| {
                            s.agent_generation == generation && !s.cancel.is_cancelled()
                        }) else {
                            return false;
                        };
                        stream.media.clone()
                    };
                    drop(state);
                    let packet = reader.video_owned(bin.payload);
                    let current = self.active_agent.lock().unwrap_or_else(|e| e.into_inner());
                    if !current
                        .current
                        .as_ref()
                        .is_some_and(|agent| agent.generation == generation)
                    {
                        return false;
                    }
                    let mut request_idr_stream: Option<u64> = None;
                    {
                        let mut slot = self.active_stream.lock().unwrap();
                        if let Some(stream) = slot.as_mut()
                            && stream.agent_generation == generation
                            && !stream.cancel.is_cancelled()
                        {
                            if !stream.media.same_video(&reader) {
                                return false;
                            }
                            match packet {
                                Ok(Some(video)) => {
                                    let video = video.media;
                                    let pending = stream.pending_reconfigure.as_ref();
                                    let item = match pending {
                                        Some(reconf)
                                            if video.frame.random_access
                                                && video.scope.epoch
                                                    == reconf.reconfigure_epoch =>
                                        {
                                            HostStreamItem::Reconfigured {
                                                capture: reconf.capture.clone(),
                                                first_frame: video.frame,
                                                topology: reconf.topology.clone(),
                                                on_epoch_switch: {
                                                    let latest = stream.latest_reconfigure.clone();
                                                    let generation =
                                                        stream.input_generation.clone();
                                                    let stream_id = stream.session.stream_id;
                                                    let reconfigure_epoch =
                                                        reconf.reconfigure_epoch;
                                                    let egress = egress.clone();
                                                    let cancel = stream.cancel.clone();
                                                    Some(Box::new(move || {
                                                        if cancel.is_cancelled()
                                                            || latest.load(Ordering::Acquire)
                                                                != reconfigure_epoch
                                                        {
                                                            return;
                                                        }
                                                        let input_generation = generation
                                                            .fetch_add(1, Ordering::AcqRel)
                                                            + 1;
                                                        if !egress.send_p0_control(
                                                            ControlMessage::StreamInputCommit {
                                                                stream_id,
                                                                reconfigure_epoch,
                                                                input_generation,
                                                            },
                                                        ) {
                                                            cancel.cancel();
                                                        }
                                                    }))
                                                },
                                            }
                                        }
                                        // Don't deliver new-epoch deltas before their IDR.
                                        Some(_) => return false,
                                        None => HostStreamItem::Frame(video.frame),
                                    };
                                    stream.frames_tx.push(item);
                                    stream.pending_reconfigure = None;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    warn!(
                                        generation,
                                        %err,
                                        "dropping malformed VideoFrame fragment from Agent"
                                    );
                                    request_idr_stream = Some(stream.session.stream_id);
                                }
                            }
                        }
                    }
                    if let Some(stream_id) = request_idr_stream {
                        egress.send_p0_control(ControlMessage::StreamRequestKeyframe {
                            stream_id,
                            reason: KeyframeReason::SequenceGap,
                        });
                    }
                }
                BinaryChannelKind::AudioFrame => {
                    let mut slot = self.active_stream.lock().unwrap();
                    if let Some(stream) = slot.as_mut()
                        && stream.agent_generation == generation
                        && !stream.cancel.is_cancelled()
                    {
                        match stream.media.audio(&bin.payload) {
                            Ok(Some(packet)) => stream.audio.push(packet),
                            Ok(None) => {}
                            Err(err) => {
                                warn!(generation, %err, "dropping malformed AudioFrame from Agent");
                            }
                        }
                    }
                }
                BinaryChannelKind::CursorUpdate => match decode_cursor_update(&bin.payload) {
                    Ok(cursor) => {
                        let slot = self.active_stream.lock().unwrap();
                        if let Some(stream) = slot.as_ref()
                            && stream.session.stream_id == cursor.stream_id
                            && stream.agent_generation == generation
                            && !stream.cancel.is_cancelled()
                        {
                            stream.cursor_slot.push(cursor.update);
                        }
                    }
                    Err(err) => {
                        warn!(generation, %err, "dropping malformed CursorUpdate from Agent");
                    }
                },
                BinaryChannelKind::DesktopInputEvent => {
                    if let Some(feedback) = decode_input_feedback(&bin.payload) {
                        match feedback {
                            Ok(AgentInputFeedback::UnsupportedCapture { stream_id, message }) => {
                                if let Some(stream) = self.active_stream.lock().unwrap().as_mut()
                                    && stream.session.stream_id == stream_id
                                    && stream.agent_generation == generation
                                    && let Some(tx) = stream.ready_tx.take()
                                {
                                    let _ = tx.send(Err(io::Error::new(
                                        io::ErrorKind::Unsupported,
                                        message,
                                    )));
                                }
                            }
                            Ok(AgentInputFeedback::StreamCapabilities { stream_id, inputs }) => {
                                if let Some(stream) = self.active_stream.lock().unwrap().as_mut()
                                    && stream.session.stream_id == stream_id
                                    && stream.agent_generation == generation
                                    && stream.ready_tx.is_some()
                                {
                                    stream.inputs = inputs;
                                }
                            }
                            Ok(AgentInputFeedback::Route { generation, result }) => {
                                self.desktop_input
                                    .acknowledge(InputAck::Route(generation), result);
                            }
                            Ok(AgentInputFeedback::Place {
                                generation,
                                motion_seq,
                                result,
                            }) => {
                                let key = InputAck::Place {
                                    generation,
                                    motion_seq,
                                };
                                let result = match result {
                                    Ok(point) => {
                                        self.desktop_input
                                            .confirmations
                                            .lock()
                                            .unwrap()
                                            .echo(motion_seq, point);
                                        self.desktop_input.confirmed.notify_all();
                                        Ok(())
                                    }
                                    Err(error) => {
                                        self.desktop_input.motion_failed(motion_seq, error.clone());
                                        Err(error)
                                    }
                                };
                                self.desktop_input.acknowledge(key, result);
                            }
                            Ok(AgentInputFeedback::MotionFailed { motion_seq, error }) => {
                                self.desktop_input.motion_failed(motion_seq, error);
                            }
                            Ok(AgentInputFeedback::Status {
                                stream_id,
                                desktop,
                                result,
                            }) => match result {
                                Ok(()) => info!(
                                    generation,
                                    session_id,
                                    ?stream_id,
                                    ?desktop,
                                    "Agent input is usable"
                                ),
                                Err(error) => {
                                    warn!(generation, session_id, ?stream_id, ?desktop, operation = %error.operation, os_code = ?error.os_code, message = %error.message, "Agent input is unavailable")
                                }
                            },
                            Err(err) => {
                                warn!(generation, %err, "dropping malformed Agent input feedback")
                            }
                        }
                        return false;
                    }
                    match decode_input_packet(&bin.payload) {
                        Ok(AgentInputPacket::DesktopCapturedMotion {
                            cursor,
                            delta,
                            left_held,
                        }) => {
                            self.desktop_input
                                .push_captured(AgentCapturedEvent::Motion {
                                    cursor,
                                    delta,
                                    left_held,
                                });
                        }
                        Ok(AgentInputPacket::DesktopCapturedEvent {
                            generation: focus_gen,
                            input,
                        }) => {
                            self.desktop_input
                                .push_captured(AgentCapturedEvent::Routed {
                                    generation: focus_gen,
                                    input,
                                });
                        }
                        Ok(other) => {
                            warn!(
                                generation,
                                ?other,
                                "ignoring unexpected DesktopInputEvent direction from Agent"
                            );
                        }
                        Err(err) => {
                            warn!(
                                generation,
                                %err,
                                "dropping malformed DesktopInputEvent from Agent"
                            );
                        }
                    }
                }
                other => {
                    warn!(
                        generation,
                        ?other,
                        "ignoring unsupported binary channel from Agent"
                    );
                }
            },
        }
        false
    }

    /// Registers a stream and waits for the Agent's StreamReady before handing
    /// its channels to the consumer. Cancellation while waiting is a clean exit.
    async fn start_stream(
        &self,
        candidates: &[Codec],
        mut initial_settings: StreamSettings,
        parent: CancellationToken,
        backlog: BacklogSignal,
    ) -> io::Result<Option<ReadyAgentStream>> {
        let Some((agent_generation, egress)) = self.active_egress_with_generation() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Windows Desktop Agent is not connected",
            ));
        };

        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        initial_settings.codec = candidates[0];

        let (ready_tx, ready_rx) = oneshot::channel();
        let kf_egress = egress.clone();
        let request_kf: KeyframeTrigger = Arc::new(move || {
            kf_egress.send_p0_control(ControlMessage::StreamRequestKeyframe {
                stream_id,
                reason: KeyframeReason::Explicit,
            });
        });
        let (frames_tx, frames_rx) = video_mailbox_with_keyframe(backlog, Some(request_kf));
        let (controls_tx, controls_rx) = mpsc::channel(STREAM_CONTROL_BUFFER);
        let (displays_tx, displays_rx) = watch::channel(None);
        let cursor_slot = CoalescedCursorSlot::new();
        let (host_telemetry_tx, host_telemetry_rx) = watch::channel(None);
        let session_scope = SessionScope { stream_id };
        let audio = Arc::new(AudioInbox::new(
            session_scope,
            0,
            STREAM_AUDIO_BUFFER,
            STREAM_CONTROL_BUFFER,
        ));
        let bridge_cancel = parent.child_token();
        let input_generation = Arc::new(AtomicU64::new(1));

        {
            let mut slot = self.active_stream.lock().unwrap();
            if let Some(previous) = slot.take() {
                previous.cancel.cancel();
            }
            *slot = Some(ActiveStreamBridge {
                input_generation: input_generation.clone(),
                latest_reconfigure: Arc::default(),
                inputs: Default::default(),
                session: session_scope,
                agent_generation,
                ready_tx: Some(ready_tx),
                frames_tx,
                displays_tx,
                cursor_slot: Arc::clone(&cursor_slot),
                host_telemetry_tx,
                audio: Arc::clone(&audio),
                media: MediaReceiver::new(MediaWire::Agent, session_scope, EpochScope::default()),
                pending_reconfigure: None,
                cancel: bridge_cancel.clone(),
            });
        }

        if !self.send_stream_start_serialized(&egress, stream_id, initial_settings, candidates) {
            self.cleanup_stream(stream_id);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Desktop Agent egress closed before StreamStart",
            ));
        }

        let ready = tokio::select! {
            biased;
            res = tokio::time::timeout(STREAM_START_TIMEOUT, ready_rx) => {
                match res {
                    Ok(Ok(Ok(info))) => info,
                    Ok(Ok(Err(err))) => {
                        egress.send_p0_control(ControlMessage::StreamStop { stream_id });
                        self.cleanup_stream(stream_id);
                        return Err(err);
                    }
                    Ok(Err(_)) => {
                        self.cleanup_stream(stream_id);
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "Desktop Agent disconnected before StreamReady",
                        ));
                    }
                    Err(_) => {
                        egress.send_p0_control(ControlMessage::StreamStop { stream_id });
                        self.cleanup_stream(stream_id);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Desktop Agent timed out waiting for StreamReady",
                        ));
                    }
                }
            }
            _ = bridge_cancel.cancelled() => {
                egress.send_p0_control(ControlMessage::StreamStop { stream_id });
                self.cleanup_stream(stream_id);
                return Ok(None);
            }
        };

        if !candidates.contains(&ready.capture.selected_codec()) {
            egress.send_p0_control(ControlMessage::StreamStop { stream_id });
            self.cleanup_stream(stream_id);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "agent chose unoffered codec",
            ));
        }
        let control_task = tokio::spawn(pump_reliable_controls(
            displays_rx,
            cursor_slot,
            host_telemetry_rx,
            controls_tx,
            bridge_cancel.child_token(),
        ));

        Ok(Some(ReadyAgentStream {
            input_generation,
            stream_id,
            ready,
            egress,
            bridge_cancel,
            frames_rx,
            controls_rx,
            control_task,
            audio,
        }))
    }

    fn cleanup_stream(&self, stream_id: u64) {
        let mut slot = self.active_stream.lock().unwrap();
        if let Some(stream) = slot.take_if(|stream| stream.session.stream_id == stream_id) {
            stream.cancel.cancel();
        }
    }

    fn fail_stream_for_generation(&self, generation: u64, reason: &str) {
        let mut slot = self.active_stream.lock().unwrap();
        if let Some(stream) = slot.as_mut()
            && stream.agent_generation == generation
        {
            stream.fail(io::Error::new(io::ErrorKind::BrokenPipe, reason.to_owned()));
            slot.take();
        }
    }

    fn cleanup_generation(&self, generation: u64) {
        let _lifecycle = self
            .agent_lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let was_current = {
            let mut state = self.active_agent.lock().unwrap();
            if state
                .current
                .as_ref()
                .is_some_and(|agent| agent.generation == generation)
            {
                state.current.take();
                self.desktop_input.reset_on_disconnect();
                self.agent_state_tx.send_replace(None);
                true
            } else {
                false
            }
        };
        self.fail_stream_for_generation(generation, "Desktop Agent disconnected");
        if was_current {
            let callback = self.on_agent_disconnect.lock().unwrap().clone();
            if let Some(cb) = callback {
                cb();
            }
        }
    }
}

/// Service-side [`DesktopStreamHost`] bridging viewer sessions to the active
/// Session N Desktop Agent while executing `SendSAS(FALSE)` locally in Session 0.
pub struct AgentDesktopStreamHost {
    hub: Arc<AgentBridgeHub>,
}

impl AgentDesktopStreamHost {
    pub fn hub(&self) -> &Arc<AgentBridgeHub> {
        &self.hub
    }
}

impl DesktopStreamHost for AgentDesktopStreamHost {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        self.hub.sas_dispatcher.send_ctrl_alt_del()
    }

    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            // Agent offers share one geometry and cadence. Never flatten
            // distinct decoder profiles into a single codec list.
            let profiles: Vec<_> = session.offer().initial_profiles().collect();
            let mut profiles = profiles.into_iter().peekable();
            let stream = loop {
                let profile = profiles
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "NoCommonVideo"))?;
                let settings = session.select_profile(|p| p == profile)?;
                let mut codecs = vec![profile.codec];
                while let Some(next) = profiles.next_if(|next| {
                    next.resolution_cap == profile.resolution_cap
                        && next.target_fps == profile.target_fps
                }) {
                    codecs.push(next.codec);
                }
                match self
                    .hub
                    .start_stream(
                        &codecs,
                        settings,
                        session.cancellation(),
                        session.backlog_signal(),
                    )
                    .await
                {
                    Err(e)
                        if e.kind() == io::ErrorKind::Unsupported && profiles.peek().is_some() =>
                    {
                        continue;
                    }
                    result => break result?,
                }
            };
            let Some(ReadyAgentStream {
                input_generation,
                stream_id,
                ready,
                egress,
                bridge_cancel,
                frames_rx,
                controls_rx,
                control_task,
                audio,
            }) = stream
            else {
                return Ok(());
            };
            let mut chosen = session.initial_settings();
            chosen.codec = ready.capture.selected_codec();
            session.select_profile(|p| p == chosen.into())?;
            session.set_input_capabilities(ready.inputs);
            session.set_audio_capture(crate::desktop_stream::AudioCaptureKind::WindowsLoopback);
            session.set_displays(ready.topology);
            session.set_initial_audio_state(AudioHostState::Unavailable, false);

            let mut audio_sender = session.audio_sender();
            let audio_cancel = bridge_cancel.child_token();
            let audio_hub = Arc::clone(&self.hub);
            let audio_task = tokio::spawn(async move {
                loop {
                    let result = tokio::select! {
                        biased;
                        _ = audio_cancel.cancelled() => break,
                        result = async {
                            match audio.next_timed().await {
                                Some((_, AudioIn::Control(AgentAudioControl::State { state, host_muted }))) => {
                                    audio_sender.update_host_state(state, host_muted).await.map(|()| true)
                                }
                                Some((_, AudioIn::Control(AgentAudioControl::Reset(reason)))) => {
                                    audio_sender.reset_epoch(reason).await.map(|_| true)
                                }
                                Some((at, AudioIn::Frame(packet))) => {
                                    audio_sender.enqueue_realtime_at(packet.frame, at).map(|()| true)
                                }
                                None => Ok(false),
                            }
                        } => result,
                    };
                    match result {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(err) => {
                            let mut slot = audio_hub.active_stream.lock().unwrap();
                            if let Some(stream) = slot.as_mut()
                                && stream.session.stream_id == stream_id
                            {
                                stream.fail(err);
                            }
                            break;
                        }
                    }
                }
            });

            let mut settings_rx = session.settings_updates();
            let mut recovery = session.recovery_epochs();
            let media_backlog_resets = session.media_backlog_resets();
            let mut telemetry = session.telemetry();
            let pump_egress = egress.clone();
            let pump_cancel = bridge_cancel.child_token();
            let pump_task = tokio::spawn(async move {
                let mut last_audio_enabled = settings_rx.borrow().audio_enabled;
                pump_egress.send_p0_control(ControlMessage::StreamAudioEnabled {
                    stream_id,
                    enabled: last_audio_enabled,
                });
                let started = Instant::now();
                let mut path = None;
                let mut path_generation = 0u64;
                let mut packet_loss_total = 0u64;
                let mut base_delivery = 0;
                let mut tick = tokio::time::interval(STREAM_TELEMETRY_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = pump_cancel.cancelled() => break,
                        changed = settings_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            let next = *settings_rx.borrow_and_update();
                            pump_egress.send_p0_control(ControlMessage::StreamUpdateSettings {
                                stream_id,
                                settings: next,
                            });
                            if next.audio_enabled != last_audio_enabled {
                                last_audio_enabled = next.audio_enabled;
                                pump_egress.send_p0_control(ControlMessage::StreamAudioEnabled {
                                    stream_id,
                                    enabled: last_audio_enabled,
                                });
                            }
                        }
                        changed = recovery.changed() => {
                            if changed.is_err() { break; }
                            if recovery.borrow_and_update().is_some() {
                                pump_egress.send_p0_control(ControlMessage::StreamRequestKeyframe {
                                    stream_id,
                                    reason: KeyframeReason::Explicit,
                                });
                            }
                        }
                        _ = tick.tick() => {
                            let sample = telemetry.sample();
                            let backlog_resets = media_backlog_resets.load(Ordering::Acquire);
                            let current = (sample.path_id, sample.route);
                            let delivered = telemetry.delivery_count();
                            if path != Some(current) {
                                path = Some(current);
                                path_generation += 1;
                                packet_loss_total = 0;
                                base_delivery = delivered;
                            } else {
                                packet_loss_total = packet_loss_total.saturating_add(sample.packet_loss_delta);
                            }
                            pump_egress.send_p0_control(ControlMessage::StreamObservation {
                                stream_id,
                                path_generation,
                                sample_ms: started.elapsed().as_millis() as u64,
                                delivered_total: delivered.saturating_sub(base_delivery),
                                rtt_ms: sample.rtt_ms,
                                packet_loss_total,
                                route: sample.route,
                                path_id: sample.path_id,
                                backlog_resets,
                            });
                        }
                    }
                }
            });

            let input_egress = egress.clone();
            let input_gen_cb = Arc::clone(&input_generation);
            let result = session
                .serve_frame_source(ready.capture, frames_rx, Some(controls_rx), move |event| {
                    match event {
                        ViewerEvent::ReleaseInput => {
                            // P0 control priority with monotonic fence: overtakes video/audio
                            // AND fences out any older queued P1 down events on the Agent!
                            let next_gen = input_gen_cb.fetch_add(1, Ordering::AcqRel) + 1;
                            if !input_egress.send_p0_control(ControlMessage::StreamInputRelease {
                                stream_id,
                                input_generation: next_gen,
                            }) {
                                return Err(io::Error::new(
                                    io::ErrorKind::BrokenPipe,
                                    "Desktop Agent disconnected",
                                ));
                            }
                        }
                        ViewerEvent::RequestKeyframe { reason, .. } => {
                            input_egress.send_p0_control(ControlMessage::StreamRequestKeyframe {
                                stream_id,
                                reason,
                            });
                        }
                        ViewerEvent::SendCtrlAltDel => {
                            // Handled locally in Session 0 via ServiceSasDispatcher.
                        }
                        ViewerEvent::Pointer { x, y } => {
                            let cur_gen = input_gen_cb.load(Ordering::Acquire);
                            if !input_egress.send_p1_stream_pointer(stream_id, cur_gen, x, y) {
                                return Err(io::Error::new(
                                    io::ErrorKind::BrokenPipe,
                                    "Desktop Agent disconnected",
                                ));
                            }
                        }
                        other => {
                            if let Some(wire_event) = StreamInputWireEvent::from_viewer_event(other)
                            {
                                let cur_gen = input_gen_cb.load(Ordering::Acquire);
                                let frame = encode_input_packet(&AgentInputPacket::StreamViewer {
                                    stream_id,
                                    input_generation: cur_gen,
                                    event: wire_event,
                                });
                                if !input_egress.send_p1_reliable(frame) {
                                    // Never drop a discrete key/button transition: bump fence,
                                    // trigger P0 Release, and close this input generation cleanly.
                                    let next_gen = input_gen_cb.fetch_add(1, Ordering::AcqRel) + 1;
                                    input_egress.send_p0_control(
                                        ControlMessage::StreamInputRelease {
                                            stream_id,
                                            input_generation: next_gen,
                                        },
                                    );
                                    return Err(io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "Desktop Agent P1 reliable input queue saturated or closed",
                                    ));
                                }
                            }
                        }
                    }
                    Ok(())
                })
                .await;

            bridge_cancel.cancel();
            let final_gen = input_generation.fetch_add(1, Ordering::AcqRel) + 1;
            egress.send_p0_control(ControlMessage::StreamInputRelease {
                stream_id,
                input_generation: final_gen,
            });
            egress.send_p0_control(ControlMessage::StreamStop { stream_id });
            self.hub.cleanup_stream(stream_id);
            let _ = control_task.await;
            let _ = audio_task.await;
            let _ = pump_task.await;
            result
        })
    }
}

/// Service-side [`DesktopHost`] adapter. Only cursor/installation barriers
/// wait for the worker; the pipe reader never calls back into DesktopHost.
pub struct AgentDesktopHost {
    hub: Arc<AgentBridgeHub>,
}

impl AgentDesktopHost {
    pub fn hub(&self) -> &Arc<AgentBridgeHub> {
        &self.hub
    }

    pub(crate) fn held_input_snapshot(&self) -> (Instant, HeldInput) {
        self.hub.desktop_input.held.lock().unwrap().clone()
    }

    pub(crate) fn route_focus(
        &self,
        generation: u64,
        cancellation: FocusStop,
        dragging: bool,
    ) -> bool {
        self.install_route(
            generation,
            cancellation,
            ControlMessage::DesktopInputRoute {
                generation,
                dragging,
            },
        )
    }

    fn install_route(
        &self,
        generation: u64,
        cancellation: FocusStop,
        command: ControlMessage,
    ) -> bool {
        let desktop = &self.hub.desktop_input;
        let ack = InputAck::Route(generation);
        let agent_generation = {
            let agent = self.hub.active_agent.lock().unwrap();
            let Some(agent) = agent.current.as_ref().filter(|_| self.interactive()) else {
                return false;
            };
            desktop.reset_motion_fence();
            desktop
                .focus_generation
                .store(generation, Ordering::Release);
            *desktop.active_route.lock().unwrap() = Some((generation, cancellation));
            let mut state = desktop.confirmations.lock().unwrap();
            state.receiving = matches!(command, ControlMessage::DesktopInputReceiveRoute { .. });
            state.pending.insert(ack, None);
            if !agent.egress.send_p0_control(command) {
                state.pending.remove(&ack);
                state.receiving = false;
                desktop.active_route.lock().unwrap().take();
                return false;
            }
            agent.generation
        };
        let result = desktop.wait_ack(agent_generation, ack);
        if let Err(error) = result {
            warn!(generation, %error, "Desktop Agent did not install the focus route");
            self.fence_focus(Some(agent_generation), generation, false);
            return false;
        }
        let active = desktop.active_route.lock().unwrap();
        active
            .as_ref()
            .is_some_and(|(active, _)| *active == generation)
    }

    fn fence_focus(&self, agent_generation: Option<u64>, generation: u64, recover: bool) {
        let agent = self.hub.active_agent.lock().unwrap();
        let Some(agent) = agent.current.as_ref().filter(|agent| {
            agent_generation.is_none_or(|generation| agent.generation == generation)
        }) else {
            return;
        };
        let desktop = &self.hub.desktop_input;
        let mut active = desktop.active_route.lock().unwrap();
        let was_active = active.as_ref().is_some_and(|(g, _)| *g == generation);
        if was_active {
            if let Some((_, stop)) = active.take() {
                if recover {
                    stop.end(DesktopInputEndReason::InputQueueFull);
                }
            }
        }
        if desktop
            .focus_generation
            .fetch_max(generation.saturating_add(1), Ordering::AcqRel)
            <= generation
            || was_active
        {
            desktop.reset_motion_fence();
            desktop.confirmations.lock().unwrap().receiving = false;
        }
        if recover {
            agent
                .egress
                .send_p0_frame(encode_input_packet(&AgentInputPacket::DesktopRecover {
                    focus_generation: generation,
                }));
        } else {
            agent
                .egress
                .send_p0_control(ControlMessage::DesktopInputResumeLocal { generation });
        }
    }
}

impl DesktopHost for AgentDesktopHost {
    fn interactive(&self) -> bool {
        self.hub.desktop_input.interactive.load(Ordering::Acquire)
    }

    fn monitors(&self) -> io::Result<Vec<Rect>> {
        let snapshot = self.hub.desktop_input.monitors.lock().unwrap().clone();
        if snapshot.is_empty() && !self.interactive() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Windows Desktop Agent is not connected",
            ));
        }
        Ok(snapshot.to_vec())
    }

    fn monitor_snapshot(&self) -> Arc<[Rect]> {
        self.hub.desktop_input.monitors.lock().unwrap().clone()
    }

    fn monitor_refresh_hz_snapshot(&self) -> Vec<Option<u16>> {
        let hz = self
            .hub
            .desktop_input
            .refresh_hz
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !hz.is_empty() {
            return hz;
        }
        vec![None; self.monitor_snapshot().len()]
    }

    fn cursor(&self) -> io::Result<Point> {
        self.hub.desktop_input.cursor()
    }

    fn capture(&self, enabled: bool) {
        let agent = self.hub.active_agent.lock().unwrap();
        self.hub
            .desktop_input
            .capture_enabled
            .store(enabled, Ordering::Release);
        if let Some(agent) = agent.current.as_ref() {
            agent
                .egress
                .send_p0_control(ControlMessage::DesktopInputCapture { enabled });
        }
    }

    #[cfg(any(windows, test))]
    fn route(&self, generation: u64, cancellation: FocusStop, dragging: bool) -> bool {
        self.route_focus(generation, cancellation, dragging)
    }

    #[cfg(any(windows, test))]
    fn held_input(&self) -> (Instant, HeldInput) {
        self.held_input_snapshot()
    }

    fn receive_route(&self, generation: u64, cancellation: FocusStop) -> bool {
        self.install_route(
            generation,
            cancellation,
            ControlMessage::DesktopInputReceiveRoute { generation },
        )
    }

    fn resume_local(&self, generation: u64) {
        self.fence_focus(None, generation, false);
    }

    fn place(&self, point: Point) -> io::Result<()> {
        let desktop = &self.hub.desktop_input;
        let (agent_generation, generation, ack) = {
            let agent = self.hub.active_agent.lock().unwrap();
            let agent = agent
                .current
                .as_ref()
                .filter(|_| self.interactive())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Desktop Agent input is unavailable",
                    )
                })?;
            let generation = desktop.focus_generation.load(Ordering::Acquire);
            let mut state = desktop.confirmations.lock().unwrap();
            let previous_seq = state.submitted_motion_seq;
            let motion_seq = state.begin_motion();
            let ack = InputAck::Place {
                generation,
                motion_seq,
            };
            state.pending.insert(ack, None);
            if !agent.egress.send_p1_reliable(IpcFrame::Control(
                ControlMessage::DesktopInputPlace {
                    focus_generation: generation,
                    point,
                    motion_seq,
                },
            )) {
                state.pending.remove(&ack);
                state.submitted_motion_seq = previous_seq;
                let agent_generation = agent.generation;
                drop(state);
                // Drop the agent lock before sending recovery.
                (agent_generation, generation, None)
            } else {
                (agent.generation, generation, Some(ack))
            }
        };
        let Some(ack) = ack else {
            self.fence_focus(Some(agent_generation), generation, true);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Desktop Agent disconnected or P1 saturated",
            ));
        };
        let result = desktop.wait_ack(agent_generation, ack);
        if result.is_err() {
            self.fence_focus(Some(agent_generation), generation, false);
        }
        result
    }

    fn inject(&self, input: Input) -> io::Result<()> {
        let desktop = &self.hub.desktop_input;
        let (agent_generation, focus_generation) = {
            let agent_slot = self.hub.active_agent.lock().unwrap();
            let agent = agent_slot
                .current
                .as_ref()
                .filter(|_| self.interactive())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Desktop Agent input is unavailable",
                    )
                })?;
            let focus_generation = desktop.focus_generation.load(Ordering::Acquire);
            let mut state = desktop.confirmations.lock().unwrap();
            let previous_seq = state.submitted_motion_seq;
            let motion_seq = if matches!(input, Input::Motion(_)) {
                state.begin_motion()
            } else {
                0
            };
            let frame = encode_input_packet(&AgentInputPacket::DesktopInject {
                focus_generation,
                motion_seq,
                input,
            });
            if agent.egress.send_p1_reliable(frame) {
                return Ok(());
            }
            state.submitted_motion_seq = previous_seq;
            (agent.generation, focus_generation)
        };
        self.fence_focus(Some(agent_generation), focus_generation, true);
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Desktop Agent disconnected or P1 reliable queue saturated",
        ))
    }

    fn release(&self, input: Input) {
        if !matches!(input, Input::Key { .. } | Input::Button { .. }) {
            return;
        }
        let agent = self.hub.active_agent.lock().unwrap();
        let Some(agent) = agent.current.as_ref() else {
            return;
        };
        // Advance Service and Agent focus_generation symmetrically so queued
        // P1 ops predating this release are fenced without desynchronizing
        // future injects on the Service side.
        let next_gen = self
            .hub
            .desktop_input
            .focus_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        if let Some(frame) = encode_desktop_release_packet(next_gen, input) {
            // Preserve the exact edge, including the down half of Escape taps.
            agent.egress.send_p0_frame(frame);
        }
    }
}

/// Bridges [`LeaseRegistry::active_user_companion`] updates directly into
/// [`AgentBridgeHub::set_audio_exclude_pid`] for WASAPI Process Loopback
/// self-echo exclusion.
pub async fn run_companion_pid_sync(
    leases: LeaseRegistry,
    hub: Arc<AgentBridgeHub>,
    cancel: CancellationToken,
) {
    let mut changes = leases.subscribe();
    loop {
        let _ = changes.borrow_and_update();
        let pid = leases.active_user_companion().map(|(pid, _)| pid);
        hub.set_audio_exclude_pid(pid);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            changed = changes.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
}

/// Coordinates connection-scoped [`super::leases::LeaseKind::StreamInputSuspension`]
/// leases from [`LeaseRegistry`] with `NativeDesktopInput::suspend_for_stream`.
///
/// Whenever a UserCompanion acquires a `StreamInputSuspension { peer }` lease,
/// same-peer `DesktopInput` is suspended; the instant the UserCompanion releases
/// the lease or its pipe drops (triggering RAII [`super::leases::ConnectionLeaseGuard`]),
/// the held [`StreamInputSuspension`] guard is dropped and `DesktopInput` is
/// automatically restored.
#[cfg(any(windows, test))]
pub(crate) async fn run_stream_suspension_coordinator(
    leases: LeaseRegistry,
    desktop_input: Arc<NativeDesktopInput>,
    cancel: CancellationToken,
) {
    let mut changes = leases.subscribe();
    let mut active_guards: HashMap<[u8; 32], StreamInputSuspension> = HashMap::new();
    let mut pending_tasks: HashMap<[u8; 32], tokio::task::JoinHandle<()>> = HashMap::new();
    let (acquired_tx, mut acquired_rx) =
        mpsc::unbounded_channel::<([u8; 32], StreamInputSuspension)>();

    loop {
        let _ = changes.borrow_and_update();
        let desired = leases.suspended_peers();

        // Process removals IMMEDIATELY and independently of any slow acquisitions
        // for other peers so a window close is never blocked.
        active_guards.retain(|peer, _| desired.contains(peer));
        // A registered lease is only intent: suspend_for_stream may still be
        // waiting for an input handoff. Also acknowledge overlapping windows
        // for peers whose guard was already installed.
        leases.confirm_viewer_inputs(|peer| active_guards.contains_key(peer));
        pending_tasks.retain(|peer, handle| {
            if desired.contains(peer) {
                true
            } else {
                handle.abort();
                false
            }
        });

        for peer_bytes in desired {
            if active_guards.contains_key(&peer_bytes) || pending_tasks.contains_key(&peer_bytes) {
                continue;
            }
            let Ok(vk) = VerifyingKey::from_bytes(&peer_bytes) else {
                warn!("ignoring malformed peer bytes in StreamInputSuspension lease");
                continue;
            };
            let di = Arc::clone(&desktop_input);
            let tx = acquired_tx.clone();
            let handle = tokio::spawn(async move {
                let guard = di.suspend_for_stream(vk).await;
                let _ = tx.send((peer_bytes, guard));
            });
            pending_tasks.insert(peer_bytes, handle);
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                for (_, handle) in pending_tasks.drain() {
                    handle.abort();
                }
                active_guards.clear();
                break;
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    for (_, handle) in pending_tasks.drain() {
                        handle.abort();
                    }
                    active_guards.clear();
                    break;
                }
            }
            acquired = acquired_rx.recv() => {
                let Some((peer_bytes, guard)) = acquired else {
                    break;
                };
                pending_tasks.remove(&peer_bytes);
                if leases.is_input_suspended_for(&peer_bytes) {
                    active_guards.insert(peer_bytes, guard);
                } else {
                    drop(guard);
                }
            }
        }
    }
}

/// Bounded backoff schedule used when retrying recoverable Session 0
/// `NativeClient` open failures (`HostLease` contention or transient startup errors).
#[cfg(any(windows, test))]
pub(crate) const UNATTENDED_OPEN_RETRY_BACKOFF: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

/// Returns the bounded retry delay for `attempt` (0-indexed).
#[cfg(any(windows, test))]
pub(crate) fn unattended_open_retry_delay(attempt: usize) -> Duration {
    let idx = attempt.min(UNATTENDED_OPEN_RETRY_BACKOFF.len().saturating_sub(1));
    UNATTENDED_OPEN_RETRY_BACKOFF[idx]
}

/// Structured failure returned when opening an already-initialized Session 0
/// MioCube node fails.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UnattendedOpenError {
    #[cfg(windows)]
    InspectFailed(String),
    /// Another process temporarily holds the directory's `HostLease`.
    LeaseContention {
        node_dir: std::path::PathBuf,
        detail: String,
    },
    /// Persisted node state exists on disk, but `NativeClient::open` failed.
    OpenFailed {
        node_dir: std::path::PathBuf,
        detail: String,
    },
}

#[cfg(any(windows, test))]
impl UnattendedOpenError {
    /// Classifies whether this failure should be retried with bounded backoff.
    pub(crate) fn is_retryable(&self) -> bool {
        match self {
            #[cfg(windows)]
            Self::InspectFailed(_) => true,
            Self::LeaseContention { .. } | Self::OpenFailed { .. } => true,
        }
    }
}

#[cfg(any(windows, test))]
impl std::fmt::Display for UnattendedOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(windows)]
            Self::InspectFailed(detail) => {
                write!(f, "could not inspect Session 0 node state: {detail}")
            }
            Self::LeaseContention { node_dir, detail } => write!(
                f,
                "Session 0 HostLease contention at '{}': {detail}",
                node_dir.display()
            ),
            Self::OpenFailed { node_dir, detail } => write!(
                f,
                "Session 0 NativeClient::open failed at '{}': {detail}",
                node_dir.display()
            ),
        }
    }
}

/// Service-side unattended `NativeClient` coordinator running inside Session 0.
#[cfg(windows)]
pub struct ServiceClientCoordinator {
    hub: Arc<AgentBridgeHub>,
    shutdown: CancellationToken,
    client: Option<Arc<crate::native_client::NativeClient>>,
    _lease: Option<crate::client_host::HostLease>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    last_open_error: Option<String>,
}

/// Installs `AgentDesktopHost`, restores `DesktopStreamHost`, binds the
/// disconnect force-release callback, and spawns `run_stream_suspension_coordinator`
/// for a Session 0 `NativeClient`.
#[cfg(windows)]
pub async fn attach_service_client_subsystems(
    client: &Arc<crate::native_client::NativeClient>,
    hub: &Arc<AgentBridgeHub>,
    leases: LeaseRegistry,
    cancel: CancellationToken,
    data_dir: &std::path::Path,
) -> tokio::task::JoinHandle<()> {
    hub.install_desktop_input(client).await;

    // Hold only a Weak<NativeClient> in the hub callback so shutdown
    // can cleanly Arc::try_unwrap and execute full NativeClient::close().await on SCM STOP.
    let disconnect_client = Arc::downgrade(client);
    hub.set_on_agent_disconnect(Arc::new(move || {
        if let Some(client) = disconnect_client.upgrade() {
            let _ = client.force_release_desktop_input();
        }
    }));

    let stream_host = hub.desktop_stream_host();
    match client.restore_desktop_stream_host(stream_host).await {
        Ok(restored) => {
            info!(
                restored,
                data_dir = %data_dir.display(),
                "Session 0 NativeClient unattended DesktopStream host ready"
            );
        }
        Err(err) => {
            warn!(%err, "failed to restore unattended DesktopStream host on Session 0 NativeClient");
        }
    }

    let desktop_input = Arc::clone(&client.runtime().desktop_input);
    tokio::spawn(run_stream_suspension_coordinator(
        leases,
        desktop_input,
        cancel,
    ))
}

#[cfg(windows)]
impl ServiceClientCoordinator {
    /// Creates an idle Session 0 coordinator with persisted host-mute settings
    /// loaded and companion-PID synchronization active, before attempting to
    /// open an existing node.
    pub fn new_idle(
        data_dir: &std::path::Path,
        hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        shutdown: CancellationToken,
    ) -> Self {
        let task_cancel = shutdown.child_token();
        // Initialize unattended host auto-mute from persisted machine preferences
        // (defaults to `true` when unset, matching docs/specs/services/stream.md).
        hub.load_host_mute_pref_from_data_dir(data_dir);

        let mut tasks = Vec::new();
        tasks.push(tokio::spawn(run_companion_pid_sync(
            leases,
            Arc::clone(&hub),
            task_cancel.child_token(),
        )));

        Self {
            hub,
            shutdown: task_cancel,
            client: None,
            _lease: None,
            tasks,
            last_open_error: None,
        }
    }

    /// Attempts to open an already-initialized MioCube node under `data_dir`.
    ///
    /// - Returns `Ok(false)` ONLY when no initialized node state exists on disk
    ///   (fresh installation awaiting onboarding).
    /// - Returns `Ok(true)` when the node is opened and subsystems are attached.
    /// - Returns `Err(UnattendedOpenError)` if inspection, lease acquisition or
    ///   opening fails, retaining the error rather than silently going idle.
    pub(crate) async fn try_open_unattended(
        &mut self,
        data_dir: &std::path::Path,
        leases: LeaseRegistry,
    ) -> Result<bool, UnattendedOpenError> {
        if self.client.is_some() {
            return Ok(true);
        }

        use super::config::{NodeDirectory, resolve_node_directory};
        let node_dir = match resolve_node_directory(data_dir) {
            Ok(NodeDirectory::Fresh { node_dir }) => {
                self.last_open_error = None;
                info!(
                    data_dir = %data_dir.display(),
                    node_dir = %node_dir.display(),
                    "Service data_dir has no initialized MioCube node yet; unattended NativeClient idle until onboarded"
                );
                return Ok(false);
            }
            Ok(NodeDirectory::Existing { node_dir }) => node_dir,
            Err(err) => {
                let open_err = UnattendedOpenError::InspectFailed(err.to_string());
                self.last_open_error = Some(open_err.to_string());
                warn!(
                    data_dir = %data_dir.display(),
                    %err,
                    "failed to inspect Session 0 node state directory"
                );
                return Err(open_err);
            }
        };

        let host_lease = match crate::client_host::HostLease::acquire(&node_dir) {
            Ok(lease) => lease,
            Err(err) => {
                let open_err = UnattendedOpenError::LeaseContention {
                    node_dir: node_dir.clone(),
                    detail: err.to_string(),
                };
                self.last_open_error = Some(open_err.to_string());
                warn!(
                    data_dir = %node_dir.display(),
                    %err,
                    "failed to acquire HostLease for initialized Session 0 node"
                );
                return Err(open_err);
            }
        };

        let client = match crate::native_client::NativeClient::open(
            host_lease.directory(),
            std::net::Ipv4Addr::UNSPECIFIED,
        )
        .await
        {
            Ok(client) => Arc::new(client),
            Err(err) => {
                let open_err = UnattendedOpenError::OpenFailed {
                    node_dir: host_lease.directory().to_path_buf(),
                    detail: err.to_string(),
                };
                self.last_open_error = Some(open_err.to_string());
                warn!(
                    data_dir = %host_lease.directory().display(),
                    %err,
                    "failed to open initialized Session 0 NativeClient"
                );
                drop(host_lease);
                return Err(open_err);
            }
        };

        self.tasks.push(
            attach_service_client_subsystems(
                &client,
                &self.hub,
                leases,
                self.shutdown.child_token(),
                host_lease.directory(),
            )
            .await,
        );

        self.client = Some(client);
        self._lease = Some(host_lease);
        self.last_open_error = None;
        Ok(true)
    }

    /// Starts unattended hosting in Session 0 if `data_dir` contains an
    /// initialized MioCube node. Fresh un-onboarded installations return an
    /// idle coordinator (`client() == None`); open failures on an initialized
    /// node return `Err` instead of silently collapsing to idle.
    #[allow(dead_code)]
    pub async fn start_unattended(
        data_dir: &std::path::Path,
        hub: Arc<AgentBridgeHub>,
        leases: LeaseRegistry,
        shutdown: CancellationToken,
    ) -> Result<Self, String> {
        let mut coordinator = Self::new_idle(data_dir, hub, leases.clone(), shutdown);
        if let Err(err) = coordinator.try_open_unattended(data_dir, leases).await {
            let msg = err.to_string();
            coordinator.shutdown().await;
            return Err(msg);
        }
        Ok(coordinator)
    }

    /// Returns the most recent unattended node open error, if any.
    pub fn last_open_error(&self) -> Option<&str> {
        self.last_open_error.as_deref()
    }

    /// Returns a cloned handle to the active Session 0 `NativeClient`, if initialized.
    pub fn client(&self) -> Option<Arc<crate::native_client::NativeClient>> {
        self.client.clone()
    }

    pub async fn shutdown(mut self) {
        self.hub.clear_on_agent_disconnect();
        self.shutdown.cancel();
        for mut task in self.tasks.drain(..) {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        if let Some(client) = self.client.take() {
            match Arc::try_unwrap(client) {
                Ok(owned) => {
                    if let Err(err) = owned.close().await {
                        warn!(%err, "Session 0 NativeClient closed with warning");
                    }
                }
                Err(shared) => {
                    warn!(
                        "Session 0 NativeClient still had an active strong reference during SCM STOP"
                    );
                    shared.runtime().desktop_input.close().await;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) struct TestStreamHandle {
    pub stream_id: u64,
    pub capture: VerifiedCapture,
    pub topology: DisplayTopology,
    pub video_rx: VideoInbox,
    pub control_rx: mpsc::Receiver<HostControlItem>,
    pub audio_rx: mpsc::Receiver<TestAudioEvent>,
    input_generation: Arc<AtomicU64>,
    egress: PriorityEgressTx,
    hub: Arc<AgentBridgeHub>,
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) enum TestAudioEvent {
    Frame(crate::desktop_stream::AudioFrame),
    State {
        state: AudioHostState,
        host_muted: bool,
    },
    Reset(AudioResetReason),
}

#[cfg(test)]
impl TestStreamHandle {
    pub fn update_settings(&self, settings: StreamSettings) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamUpdateSettings {
                stream_id: self.stream_id,
                settings,
            })
    }

    pub fn request_keyframe(&self, reason: KeyframeReason) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamRequestKeyframe {
                stream_id: self.stream_id,
                reason,
            })
    }

    pub fn send_telemetry(
        &self,
        rtt_ms: Option<u64>,
        packet_loss_delta: u64,
        route: Option<crate::path_selection::MemberPathKind>,
        path_id: Option<u32>,
        backlog_resets: u64,
    ) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamTelemetry {
                stream_id: self.stream_id,
                rtt_ms,
                packet_loss_delta,
                route,
                path_id,
                backlog_resets,
            })
    }

    pub fn set_audio_enabled(&self, enabled: bool) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamAudioEnabled {
                stream_id: self.stream_id,
                enabled,
            })
    }

    pub fn send_viewer_event(&self, event: ViewerEvent) -> bool {
        let Some(wire) = StreamInputWireEvent::from_viewer_event(event) else {
            return false;
        };
        let gen_val = self.input_generation.load(Ordering::Acquire);
        match wire {
            StreamInputWireEvent::Pointer { x, y } => {
                self.egress
                    .send_p1_stream_pointer(self.stream_id, gen_val, x, y)
            }
            other => {
                let frame = encode_input_packet(&AgentInputPacket::StreamViewer {
                    stream_id: self.stream_id,
                    input_generation: gen_val,
                    event: other,
                });
                self.egress.send_p1_reliable(frame)
            }
        }
    }

    pub fn release_input(&self) -> bool {
        let next_gen = self.input_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.egress
            .send_p0_control(ControlMessage::StreamInputRelease {
                stream_id: self.stream_id,
                input_generation: next_gen,
            })
    }

    pub fn stop(self) {
        self.egress.send_p0_control(ControlMessage::StreamStop {
            stream_id: self.stream_id,
        });
        self.hub.cleanup_stream(self.stream_id);
    }
}

#[cfg(test)]
impl AgentBridgeHub {
    pub(crate) async fn open_test_stream(
        self: &Arc<Self>,
        codec: Codec,
        settings: StreamSettings,
    ) -> io::Result<TestStreamHandle> {
        let Some(ReadyAgentStream {
            input_generation,
            stream_id,
            ready,
            egress,
            bridge_cancel,
            frames_rx: video_rx,
            controls_rx: control_rx,
            audio,
            ..
        }) = self
            .start_stream(
                &[codec],
                settings,
                CancellationToken::new(),
                BacklogSignal::default(),
            )
            .await?
        else {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "stream cancelled",
            ));
        };

        let (test_audio_tx, test_audio_rx) = mpsc::channel(STREAM_AUDIO_BUFFER);
        let audio_cancel = bridge_cancel.child_token();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = audio_cancel.cancelled() => break,
                    item = audio.next() => {
                        let event = match item {
                            Some(AudioIn::Control(AgentAudioControl::State { state, host_muted })) => {
                                TestAudioEvent::State { state, host_muted }
                            }
                            Some(AudioIn::Control(AgentAudioControl::Reset(reason))) => {
                                TestAudioEvent::Reset(reason)
                            }
                            Some(AudioIn::Frame(packet)) => TestAudioEvent::Frame(packet.frame),
                            None => break,
                        };
                        let sent = tokio::select! {
                            biased;
                            _ = audio_cancel.cancelled() => break,
                            sent = test_audio_tx.send(event) => sent,
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(TestStreamHandle {
            stream_id,
            capture: ready.capture,
            topology: ready.topology,
            video_rx,
            control_rx,
            audio_rx: test_audio_rx,
            input_generation,
            egress,
            hub: Arc::clone(self),
        })
    }
}

#[cfg(test)]
mod generation_state_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn saturation_keeps_bootstrap_and_coalesces_until_new_idr() {
        let signal = BacklogSignal::default();
        let (tx, mut rx) = video_mailbox(signal.clone());
        let push = |sequence, random_access| {
            tx.push(HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: 0,
                random_access,
                data: vec![1],
            }))
        };
        push(1, true);
        for n in 2..=STREAM_FRAME_BUFFER as u64 + 1 {
            push(n, false);
        }
        assert!(signal.take());
        push(99, false);
        assert!(!signal.take());
        assert!(matches!(rx.recv().await, Some(Ok(HostStreamItem::Frame(f))) if f.sequence == 1));
        assert!(signal.take());
        push(100, true);
        assert!(matches!(rx.recv().await, Some(Ok(HostStreamItem::Frame(f))) if f.sequence == 100));
        assert!(!signal.take());
    }

    #[test]
    fn pending_video_requests_keyframe_on_shed_and_retries_until_idr_arrives() {
        let mut pending = PendingVideo::default();
        let t0 = Instant::now();
        let make = |sequence, random_access| {
            HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: 0,
                random_access,
                data: vec![1],
            })
        };
        assert_eq!(pending.push(make(1, true), t0), PushOutcome::default());
        for seq in 2..=STREAM_FRAME_BUFFER as u64 {
            assert_eq!(pending.push(make(seq, false), t0), PushOutcome::default());
        }
        // Overflow triggers shed + immediate keyframe request.
        let shed = pending.push(make(STREAM_FRAME_BUFFER as u64 + 1, false), t0);
        assert!(shed.signal_backlog);
        assert!(shed.request_keyframe);

        // Subsequent P-frame within retry interval does not spam requests.
        let within = pending.push(
            make(STREAM_FRAME_BUFFER as u64 + 2, false),
            t0 + Duration::from_millis(50),
        );
        assert!(!within.signal_backlog);
        assert!(!within.request_keyframe);

        // After retry interval without an IDR, re-requests keyframe to prevent deadlock.
        let retry = pending.push(
            make(STREAM_FRAME_BUFFER as u64 + 3, false),
            t0 + PENDING_VIDEO_KF_RETRY_INTERVAL,
        );
        assert!(!retry.signal_backlog);
        assert!(retry.request_keyframe);

        // Arriving IDR clears waiting state and stops retries.
        assert_eq!(
            pending.push(
                make(STREAM_FRAME_BUFFER as u64 + 4, true),
                t0 + PENDING_VIDEO_KF_RETRY_INTERVAL + Duration::from_millis(10)
            ),
            PushOutcome::default()
        );
        assert!(!pending.waiting);
    }

    #[test]
    fn pending_video_preserves_healthy_pframes_before_seamless_idr() {
        let mut pending = PendingVideo::default();
        let start = Instant::now();
        let p = |sequence: u64| {
            HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: sequence * 8_000,
                random_access: false,
                data: vec![0; 16],
            })
        };
        let idr = |sequence: u64| {
            HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: sequence * 8_000,
                random_access: true,
                data: vec![0; 32],
            })
        };

        assert_eq!(pending.push(p(10), start), PushOutcome::default());
        assert_eq!(pending.push(p(11), start), PushOutcome::default());
        assert_eq!(pending.push(idr(12), start), PushOutcome::default());
        let seqs: Vec<u64> = pending
            .frames
            .iter()
            .filter_map(|(_, item)| match item {
                HostStreamItem::Frame(f) => Some(f.sequence),
                _ => None,
            })
            .collect();
        assert_eq!(seqs, vec![10, 11, 12]);
    }

    #[test]
    fn pending_video_expires_stale_pframes_at_max_age() {
        let mut pending = PendingVideo::default();
        let t0 = Instant::now();
        let make = |sequence, random_access| {
            HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: 0,
                random_access,
                data: vec![1],
            })
        };
        assert_eq!(pending.push(make(1, true), t0), PushOutcome::default());
        assert_eq!(pending.push(make(2, false), t0), PushOutcome::default());
        // Just before 220ms threshold: still fresh, no shed.
        assert_eq!(
            pending.push(make(3, false), t0 + Duration::from_millis(219)),
            PushOutcome::default()
        );
        assert!(!pending.waiting);
        // At 220ms threshold: oldest dependent P-frame expires, sheds dependents and requests IDR.
        let expired = pending.push(make(4, false), t0 + MAX_PENDING_VIDEO_AGE);
        assert!(expired.signal_backlog);
        assert!(expired.request_keyframe);
        assert!(pending.waiting);
        assert_eq!(pending.frames.len(), 1);
    }

    #[tokio::test]
    async fn audio_control_backpressure_reserves_a_reset_and_fails_the_whole_stream_on_overflow() {
        let session = SessionScope { stream_id: 1 };
        let (frames_tx, mut frames_rx) = video_mailbox(BacklogSignal::default());
        for sequence in 1..=STREAM_FRAME_BUFFER as u64 {
            frames_tx.push(HostStreamItem::Frame(crate::desktop_stream_wire::Frame {
                sequence,
                capture_us: 0,
                random_access: sequence == 1,
                data: vec![1],
            }));
        }
        let mut stream = ActiveStreamBridge {
            input_generation: Arc::new(AtomicU64::new(1)),
            latest_reconfigure: Arc::default(),
            inputs: Default::default(),
            session,
            agent_generation: 1,
            ready_tx: None,
            frames_tx,
            displays_tx: watch::channel(None).0,
            cursor_slot: CoalescedCursorSlot::new(),
            host_telemetry_tx: watch::channel(None).0,
            audio: Arc::new(AudioInbox::new(session, 0, 1, 1)),
            media: MediaReceiver::new(MediaWire::Agent, session, EpochScope::default()),
            pending_reconfigure: None,
            cancel: CancellationToken::new(),
        };
        stream.push_audio_control(AgentAudioControl::State {
            state: AudioHostState::Unavailable,
            host_muted: false,
        });
        stream.push_audio_control(AgentAudioControl::Reset(AudioResetReason::DeviceChanged));
        assert_eq!(stream.media.next_audio_epoch(), 2);
        assert!(!stream.cancel.is_cancelled());

        stream.push_audio_control(AgentAudioControl::Reset(AudioResetReason::SendBacklog));
        assert_eq!(stream.media.next_audio_epoch(), 2);
        assert!(stream.cancel.is_cancelled());
        assert!(matches!(frames_rx.recv().await, Some(Err(err))
            if err.to_string() == "Desktop Agent audio control backlog exhausted"));
    }

    #[tokio::test]
    async fn blocked_topology_forwarding_keeps_only_the_latest_update_and_cancels() {
        let (displays_tx, displays_rx) = watch::channel(None);
        let (controls_tx, mut controls_rx) = mpsc::channel(1);
        let blocking_permit = controls_tx.reserve().await.unwrap();
        let cursor = CoalescedCursorSlot::new();
        let (_telemetry_tx, telemetry_rx) = watch::channel(None);
        let cancel = CancellationToken::new();
        let pump = pump_reliable_controls(
            displays_rx,
            cursor,
            telemetry_rx,
            controls_tx.clone(),
            cancel.clone(),
        );
        tokio::pin!(pump);
        let publish = |id| {
            displays_tx.send_replace(Some(DisplayTopology {
                active_display_id: Some(id),
                ..DisplayTopology::default()
            }));
        };
        publish(1);
        // Poll the pump until it is waiting for the downstream slot.
        std::future::poll_fn(|cx| {
            assert!(pump.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        publish(2);
        publish(3);
        drop(blocking_permit);
        std::future::poll_fn(|cx| {
            assert!(pump.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            matches!(controls_rx.try_recv(), Ok(HostControlItem::Displays(topology))
            if topology.active_display_id == Some(3))
        );
        assert!(controls_rx.try_recv().is_err());

        let _blocking_permit = controls_tx.reserve().await.unwrap();
        publish(4);
        std::future::poll_fn(|cx| {
            assert!(pump.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), pump)
            .await
            .expect("cancellation must interrupt a blocked downstream reserve");
    }

    #[test]
    fn stale_frames_and_disconnects_cannot_replace_current_desktop_state() {
        let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let (egress, _receiver) = priority_egress_channel();
        {
            let mut active = hub.active_agent.lock().unwrap();
            active.highest_generation = 2;
            active.current = Some(ActiveAgentHandle {
                generation: 2,
                egress: egress.clone(),
                cancel: CancellationToken::new(),
            });
        }
        let callbacks = Arc::new(AtomicUsize::new(0));
        let callback_count = Arc::clone(&callbacks);
        hub.set_on_agent_disconnect(Arc::new(move || {
            callback_count.fetch_add(1, Ordering::SeqCst);
        }));
        let monitor = Rect::new(0, 0, 100, 100);
        let snapshot = |monitors| {
            IpcFrame::Control(ControlMessage::DesktopInputSnapshot {
                interactive: true,
                monitors,
                cursor: Point::new(5, 6),
                refresh_hz: Vec::new(),
            })
        };
        assert!(!hub.handle_agent_frame(2, 1, &egress, snapshot(vec![monitor])));
        assert!(!hub.handle_agent_frame(1, 1, &egress, snapshot(Vec::new())));
        hub.cleanup_generation(1);
        assert_eq!(
            hub.desktop_input.monitors.lock().unwrap().as_ref(),
            &[monitor]
        );
        assert!(hub.desktop_input.interactive.load(Ordering::Acquire));
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        hub.cleanup_generation(2);
        assert!(hub.desktop_input.monitors.lock().unwrap().is_empty());
        assert!(!hub.desktop_input.interactive.load(Ordering::Acquire));
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unattended_open_failures_retry_with_bounded_backoff() {
        let lease_err = UnattendedOpenError::LeaseContention {
            node_dir: "node".into(),
            detail: "already locked".to_owned(),
        };
        assert!(lease_err.is_retryable());
        assert!(lease_err.to_string().contains("HostLease contention"));

        let open_err = UnattendedOpenError::OpenFailed {
            node_dir: "node".into(),
            detail: "transient io".to_owned(),
        };
        assert!(open_err.is_retryable());
        assert!(open_err.to_string().contains("NativeClient::open failed"));

        // Bounded backoff progresses monotonically and saturates at 30s.
        assert_eq!(unattended_open_retry_delay(0), Duration::from_secs(1));
        assert_eq!(unattended_open_retry_delay(1), Duration::from_secs(2));
        assert_eq!(unattended_open_retry_delay(5), Duration::from_secs(30));
        assert_eq!(unattended_open_retry_delay(99), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn agent_desktop_host_release_preserves_escape_down_and_syncs_focus_generation() {
        let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        })));
        let (egress_tx, mut egress_rx) = priority_egress_channel();
        {
            let mut active = hub.active_agent.lock().unwrap();
            active.highest_generation = 1;
            active.current = Some(ActiveAgentHandle {
                generation: 1,
                egress: egress_tx.clone(),
                cancel: CancellationToken::new(),
            });
        }
        hub.desktop_input
            .focus_generation
            .store(5, Ordering::Release);

        let host = hub.desktop_input_host();
        let esc_down = Input::Key {
            key: PhysicalKey {
                page: 0x07,
                usage: 0x29,
            },
            down: true,
        };
        host.release(esc_down);
        assert_eq!(
            hub.desktop_input.focus_generation.load(Ordering::Acquire),
            6,
            "release must advance Service focus_generation symmetrically"
        );

        let frame = egress_rx.recv().await.expect("P0 release frame");
        let IpcFrame::Binary(bin) = frame else {
            panic!("expected binary DesktopRelease frame");
        };
        assert_eq!(bin.channel, BinaryChannelKind::DesktopInputEvent);
        assert_eq!(
            decode_input_packet(&bin.payload).unwrap(),
            AgentInputPacket::DesktopRelease {
                focus_generation: 6,
                input: esc_down,
            }
        );

        // DesktopInputFocusEnded from Agent must also advance focus_generation.
        let stop = FocusStop::new_for_agent();
        *hub.desktop_input.active_route.lock().unwrap() = Some((6, stop.clone()));
        assert!(!hub.handle_agent_frame(
            1,
            1,
            &egress_tx,
            IpcFrame::Control(ControlMessage::DesktopInputFocusEnded {
                generation: 6,
                reason: DesktopInputEndReason::InputQueueFull,
            }),
        ));
        assert_eq!(
            stop.recorded_reason(),
            Some(DesktopInputEndReason::InputQueueFull)
        );
        assert_eq!(
            hub.desktop_input.focus_generation.load(Ordering::Acquire),
            7
        );
    }
}

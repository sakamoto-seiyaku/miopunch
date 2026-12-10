//! Session N Desktop Agent runner and backend bridge for MIOPUNCH-291.
//!
//! Runs inside the interactive Session N Desktop Agent process (or over
//! `tokio::io::duplex` in cross-platform Linux tests) and connects to the
//! Session 0 Service's `AgentBridgeHub`:
//! - Performs the MCIP v1 `Hello`/`Welcome` handshake and delivers startup
//!   recovery results (`StartupRecoveryReport`) plus initial display/cursor
//!   snapshot (`DesktopInputSnapshot`).
//! - Uses the 4-priority single-writer egress scheduler (`P0` control/release >
//!   `P1` input/cursor > `P2` audio > `P3` video with automatic IDR re-arm on
//!   drop) so video/audio bursts never stall control, input, or release.
//! - On Windows, [`WindowsAgentBackend`] binds the real Session N media/input
//!   subsystems (`spawn_capture_pipeline`, `start_host_audio_with_sink`,
//!   `WindowsInputSession`, `WindowsInput`) with `DesktopSwitchPolicy::service_agent()`
//!   so UAC/Winlogon/lockscreen transitions keep capturing and injecting.
//! - On exit (Service `Shutdown`, pipe EOF, error, or cancellation), always
//!   stops the active stream, restores display mode & host audio mute, and
//!   releases all held `DesktopInput` / `DesktopStream` keys and buttons.

use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    desktop_input::{Input, Point, Rect},
    desktop_stream_experiment::{
        AudioFrame, AudioHostState, AudioResetReason, Codec, CursorUpdate, DisplayTopology,
        Frame as VideoFrame, StreamSettings, TransportSample, ViewerEvent,
    },
    native_desktop_input::{DesktopInputEndReason, HeldInput},
};

use super::{
    agent_protocol::{
        AgentAudioFrame, AgentCursorUpdate, AgentInputPacket, AgentVideoFrame, PriorityEgressTx,
        decode_input_packet, decode_release_input, encode_audio_frame, encode_button,
        encode_input_packet, priority_egress_channel,
    },
    ipc::{
        BinaryChannelKind, ControlMessage, FrameReader, HANDSHAKE_TIMEOUT, IPC_VERSION, IpcFrame,
        PipeRole, WRITE_TIMEOUT, write_control_with_timeout,
    },
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const STREAM_START_CANCEL_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUEUED_DESKTOP_P0_OPS: usize = 128;
const MAX_QUEUED_DESKTOP_RELEASE_OPS: usize = 32;
const MAX_QUEUED_DESKTOP_P1_OPS: usize = 512;

/// Identity and session configuration for one Desktop Agent IPC connection.
#[derive(Debug, Clone)]
pub struct AgentBridgeConfig {
    pub session_id: u32,
    pub pid: u32,
}

/// Snapshot of the interactive desktop geometry and cursor state on the Agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDesktopSnapshot {
    pub interactive: bool,
    pub monitors: Vec<Rect>,
    pub cursor: Point,
}

/// Parameters passed to [`AgentBackend::start_stream`] when the Service starts
/// a `DesktopStream` session on this Agent.
pub struct AgentStreamStartRequest {
    pub stream_id: u64,
    pub settings: StreamSettings,
    pub host_mute_rx: watch::Receiver<bool>,
    pub exclude_pid_rx: watch::Receiver<Option<u32>>,
    pub settings_rx: watch::Receiver<StreamSettings>,
    pub telemetry_rx: watch::Receiver<TransportSample>,
    pub media_backlog_resets: Arc<AtomicU64>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub audio_enabled: Arc<AtomicBool>,
    pub egress: PriorityEgressTx,
    pub cancel: CancellationToken,
}

/// Handle to a running Agent-side `DesktopStream` instance.
pub trait AgentStreamHandle: Send + 'static {
    /// Applies one viewer input event (`Pointer`, `Button`, `Key`, `Wheel`, `ReleaseInput`).
    fn apply_viewer_event(&mut self, event: ViewerEvent) -> io::Result<()>;

    /// Releases all currently held stream inputs (keys/buttons/modifiers).
    fn release_inputs(&mut self) -> io::Result<()>;

    /// Cancels and awaits full teardown (restoring display mode & host audio mute).
    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Cloneable helper passed into [`AgentBackend`] implementations so they can
/// emit typed events over the Agent's 4-priority egress channel.
#[derive(Clone)]
pub struct AgentDesktopEvents {
    egress: PriorityEgressTx,
}

impl AgentDesktopEvents {
    pub fn new(egress: PriorityEgressTx) -> Self {
        Self { egress }
    }

    pub fn egress(&self) -> &PriorityEgressTx {
        &self.egress
    }

    pub fn send_snapshot(&self, snapshot: &AgentDesktopSnapshot) -> bool {
        self.egress
            .send_p0_control(ControlMessage::DesktopInputSnapshot {
                interactive: snapshot.interactive,
                monitors: snapshot.monitors.clone(),
                cursor: snapshot.cursor,
            })
    }

    pub fn send_cursor_echo(&self, motion_seq: u64, point: Point) -> bool {
        self.egress.send_p1_cursor_echo(point, motion_seq)
    }

    pub fn send_held_state(&self, held: &HeldInput) -> bool {
        let keys = held
            .keys
            .iter()
            .map(|k| (k.page, k.usage))
            .collect::<Vec<_>>();
        let buttons = held
            .buttons
            .iter()
            .copied()
            .map(encode_button)
            .collect::<Vec<_>>();
        self.egress
            .send_p0_control(ControlMessage::DesktopInputHeldState {
                keys,
                buttons,
                dragging: held.dragging,
            })
    }

    pub fn send_focus_ended(&self, generation: u64, reason: DesktopInputEndReason) -> bool {
        self.egress
            .send_p0_control(ControlMessage::DesktopInputFocusEnded { generation, reason })
    }

    pub fn send_captured_motion(&self, cursor: Point, delta: Point, left_held: bool) -> bool {
        self.egress
            .send_p1_captured_motion(cursor, delta, left_held)
    }

    pub fn send_captured_event(&self, generation: u64, input: Input) -> bool {
        self.egress.send_p1_reliable(encode_input_packet(
            &AgentInputPacket::DesktopCapturedEvent { generation, input },
        ))
    }

    pub fn send_stream_ready(
        &self,
        stream_id: u64,
        codec: Codec,
        encoder_implementation: String,
        width: u32,
        height: u32,
        topology: DisplayTopology,
    ) -> bool {
        self.egress.send_p0_control(ControlMessage::StreamReady {
            stream_id,
            codec,
            encoder_implementation,
            width,
            height,
            topology,
        })
    }

    pub fn send_stream_failed(&self, stream_id: u64, message: String) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamFailed { stream_id, message })
    }

    pub fn send_stream_reconfigured(
        &self,
        stream_id: u64,
        reconfigure_epoch: u64,
        codec: Codec,
        encoder_implementation: String,
        width: u32,
        height: u32,
        topology: Option<DisplayTopology>,
    ) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamReconfigured {
                stream_id,
                reconfigure_epoch,
                codec,
                encoder_implementation,
                width,
                height,
                topology,
            })
    }

    pub fn send_stream_displays(&self, stream_id: u64, topology: DisplayTopology) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamDisplaysChanged {
                stream_id,
                topology,
            })
    }

    pub fn send_stream_audio_state(
        &self,
        stream_id: u64,
        state: AudioHostState,
        host_muted: bool,
    ) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamAudioState {
                stream_id,
                state,
                host_muted,
            })
    }

    pub fn send_stream_audio_reset(&self, stream_id: u64, reason: AudioResetReason) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamAudioReset { stream_id, reason })
    }

    pub fn send_video_frame(
        &self,
        stream_id: u64,
        frame: &VideoFrame,
        reconfigured: bool,
        reconfig_epoch: u64,
    ) -> bool {
        self.egress
            .send_p3_video_frame(AgentVideoFrame {
                stream_id,
                frame: frame.clone(),
                reconfigured,
                reconfig_epoch,
            })
            .unwrap_or(false)
    }

    pub fn send_audio_frame(&self, stream_id: u64, frame: &AudioFrame) -> bool {
        match encode_audio_frame(&AgentAudioFrame {
            stream_id,
            frame: frame.clone(),
        }) {
            Ok(ipc_frame) => self.egress.send_p2_audio(ipc_frame),
            Err(_) => false,
        }
    }

    pub fn send_cursor_update(&self, stream_id: u64, update: &CursorUpdate) -> bool {
        self.egress.send_p1_cursor_update(AgentCursorUpdate {
            stream_id,
            update: update.clone(),
        })
    }
}

/// Platform-neutral backend trait executed by [`run_agent_bridge_session`].
///
/// On Windows, [`WindowsAgentBackend`] backs this with DXGI capture, WASAPI
/// loopback audio, `WindowsInputSession`, and `WindowsInput`. In cross-platform
/// tests, mock backends implement this trait directly over `tokio::io::duplex`.
pub trait AgentBackend: Send + Sync + 'static {
    fn snapshot(&self) -> AgentDesktopSnapshot;

    fn start_stream(
        &self,
        req: AgentStreamStartRequest,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>;

    fn set_capture(&self, enabled: bool);

    fn route(&self, generation: u64, dragging: bool, events: AgentDesktopEvents) -> bool;

    fn receive_route(&self, generation: u64, events: AgentDesktopEvents) -> bool;

    fn resume_local(&self, generation: u64);

    fn place(&self, point: Point) -> io::Result<Point>;

    fn inject(&self, input: Input) -> io::Result<Option<Point>>;

    fn release(&self, input: Input);

    fn release_all_inputs(&self);

    fn held_input(&self) -> HeldInput;

    fn start_desktop_input_forwarding(&self, events: AgentDesktopEvents, cancel: CancellationToken);

    /// Optional hook invoked whenever the Service updates the UserCompanion PID
    /// excluded from WASAPI process loopback capture.
    fn on_exclude_pid_changed(&self, _pid: Option<u32>) {}
}

struct RunningStream {
    stream_id: u64,
    input_generation: u64,
    cancel: CancellationToken,
    settings_tx: watch::Sender<StreamSettings>,
    telemetry_tx: watch::Sender<TransportSample>,
    media_backlog_resets: Arc<AtomicU64>,
    audio_enabled: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    handle: Option<Box<dyn AgentStreamHandle>>,
}

impl RunningStream {
    async fn stop(mut self, egress: &PriorityEgressTx) {
        self.cancel.cancel();
        egress.bind_idr_rearm_flag(None);
        egress.clear_media_queues();
        if let Some(mut handle) = self.handle.take() {
            let _ = handle.release_inputs();
            handle.shutdown().await;
        }
    }
}

struct StartingStream {
    stream_id: u64,
    cancel: CancellationToken,
    settings_tx: watch::Sender<StreamSettings>,
    telemetry_tx: watch::Sender<TransportSample>,
    media_backlog_resets: Arc<AtomicU64>,
    audio_enabled: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<io::Result<Box<dyn AgentStreamHandle>>>,
}

async fn cancel_and_join_starting(starting: StartingStream, egress_tx: &PriorityEgressTx) {
    starting.cancel.cancel();
    egress_tx.bind_idr_rearm_flag(None);
    egress_tx.clear_media_queues();
    let mut task = starting.task;
    match timeout(STREAM_START_CANCEL_JOIN_TIMEOUT, &mut task).await {
        Ok(Ok(Ok(mut handle))) => {
            let _ = handle.release_inputs();
            handle.shutdown().await;
        }
        Ok(_) => {}
        Err(_) => {
            task.abort();
            let _ = task.await;
        }
    }
}

enum DesktopP0Op {
    SetCapture(bool),
    Route { generation: u64, dragging: bool },
    ReceiveRoute { generation: u64 },
    ResumeLocal { generation: u64 },
    Release { input: Input },
    ReleaseAll,
    ReleaseAllAndStop,
}

enum DesktopP1Op {
    Place {
        focus_generation: u64,
        point: Point,
        motion_seq: u64,
    },
    Inject {
        focus_generation: u64,
        motion_seq: u64,
        input: Input,
    },
}

struct DesktopOpsQueueState {
    p0: VecDeque<DesktopP0Op>,
    p1: VecDeque<DesktopP1Op>,
    snapshot_requested: bool,
    closed: bool,
}

fn is_desktop_release(op: &DesktopP0Op) -> bool {
    matches!(
        op,
        DesktopP0Op::ResumeLocal { .. } | DesktopP0Op::Release { .. } | DesktopP0Op::ReleaseAll
    )
}

fn enqueue_desktop_p0(q: &mut DesktopOpsQueueState, mut op: DesktopP0Op) -> bool {
    if matches!(op, DesktopP0Op::SetCapture(_)) {
        q.p0.retain(|pending| !matches!(pending, DesktopP0Op::SetCapture(_)));
    }
    if let DesktopP0Op::ResumeLocal { generation } = &op {
        q.p0.retain(|pending| {
            !matches!(pending, DesktopP0Op::ResumeLocal { generation: old } if old == generation)
        });
    }
    let release_count =
        q.p0.iter()
            .filter(|pending| is_desktop_release(pending))
            .count();
    if matches!(op, DesktopP0Op::ReleaseAll)
        || (matches!(op, DesktopP0Op::Release { .. })
            && release_count >= MAX_QUEUED_DESKTOP_RELEASE_OPS)
    {
        q.p0.retain(|pending| {
            !matches!(
                pending,
                DesktopP0Op::Release { .. } | DesktopP0Op::ReleaseAll
            )
        });
        op = DesktopP0Op::ReleaseAll;
    }
    let release = is_desktop_release(&op);
    let release_count =
        q.p0.iter()
            .filter(|pending| is_desktop_release(pending))
            .count();
    let room = if release {
        release_count < MAX_QUEUED_DESKTOP_RELEASE_OPS
    } else {
        q.p0.len() - release_count < MAX_QUEUED_DESKTOP_P0_OPS
    };
    if room {
        q.p0.push_back(op);
    } else {
        q.p0.clear();
        q.p1.clear();
        q.p0.push_back(DesktopP0Op::ReleaseAllAndStop);
        q.closed = true;
        return false;
    }
    true
}

fn held_input_eq(a: &HeldInput, b: &HeldInput) -> bool {
    a.dragging == b.dragging && a.keys == b.keys && a.buttons == b.buttons
}

/// Off-runtime single-worker dispatcher for all potentially blocking
/// `AgentBackend` desktop-input & snapshot calls (Win32 `SendInput`,
/// `GetCursorPos`, `EnumDisplayMonitors`, `OpenInputDesktop`), keeping the
/// async IPC read loop non-blocking while strictly preserving P0 > P1 > Snapshot
/// priority and generation fencing.
struct DesktopOpsWorker {
    state: Arc<(Mutex<DesktopOpsQueueState>, Condvar)>,
    events: AgentDesktopEvents,
    focus_generation: Arc<AtomicU64>,
    cancel: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DesktopOpsWorker {
    fn spawn<B: AgentBackend>(
        backend: Arc<B>,
        events: AgentDesktopEvents,
        focus_generation: Arc<AtomicU64>,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        let state = Arc::new((
            Mutex::new(DesktopOpsQueueState {
                p0: VecDeque::new(),
                p1: VecDeque::new(),
                snapshot_requested: true,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        let worker_focus_gen = Arc::clone(&focus_generation);
        let worker_events = events.clone();
        let thread = std::thread::Builder::new()
            .name("miocube-agent-desktop-ops".to_owned())
            .spawn(move || {
                let mut last_snapshot: Option<AgentDesktopSnapshot> = None;
                let mut last_held: Option<HeldInput> = None;
                let sync_held_if_changed =
                    |backend: &B,
                     events: &AgentDesktopEvents,
                     last_held: &mut Option<HeldInput>,
                     force: bool| {
                        let held = backend.held_input();
                        if force
                            || last_held
                                .as_ref()
                                .is_none_or(|prev| !held_input_eq(prev, &held))
                        {
                            events.send_held_state(&held);
                            *last_held = Some(held);
                        }
                    };
                loop {
                    enum NextOp {
                        P0(DesktopP0Op),
                        P1(DesktopP1Op),
                        Snapshot,
                        Exit,
                    }
                    let next = {
                        let (lock, cvar) = &*worker_state;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(op) = q.p0.pop_front() {
                                break NextOp::P0(op);
                            }
                            if q.closed {
                                break NextOp::Exit;
                            }
                            if let Some(op) = q.p1.pop_front() {
                                break NextOp::P1(op);
                            }
                            if q.snapshot_requested {
                                q.snapshot_requested = false;
                                break NextOp::Snapshot;
                            }
                            q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    match next {
                        NextOp::P0(DesktopP0Op::SetCapture(enabled)) => {
                            backend.set_capture(enabled);
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, false);
                        }
                        NextOp::P0(DesktopP0Op::Route {
                            generation,
                            dragging,
                        }) => {
                            if !backend.route(generation, dragging, worker_events.clone()) {
                                worker_events
                                    .send_focus_ended(generation, DesktopInputEndReason::Closed);
                            }
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, false);
                        }
                        NextOp::P0(DesktopP0Op::ReceiveRoute { generation }) => {
                            if !backend.receive_route(generation, worker_events.clone()) {
                                worker_events
                                    .send_focus_ended(generation, DesktopInputEndReason::Closed);
                            }
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, false);
                        }
                        NextOp::P0(DesktopP0Op::ResumeLocal { generation }) => {
                            backend.resume_local(generation);
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, true);
                        }
                        NextOp::P0(DesktopP0Op::Release { input }) => {
                            backend.release(input);
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, true);
                        }
                        NextOp::P0(DesktopP0Op::ReleaseAll) => {
                            backend.release_all_inputs();
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, true);
                        }
                        NextOp::P0(DesktopP0Op::ReleaseAllAndStop) => {
                            backend.release_all_inputs();
                            break;
                        }
                        NextOp::P1(DesktopP1Op::Place {
                            focus_generation: op_gen,
                            point,
                            motion_seq,
                        }) => {
                            if op_gen < worker_focus_gen.load(Ordering::Acquire) {
                                continue;
                            }
                            if let Ok(actual) = backend.place(point) {
                                worker_events.send_cursor_echo(motion_seq, actual);
                            }
                        }
                        NextOp::P1(DesktopP1Op::Inject {
                            focus_generation: op_gen,
                            motion_seq,
                            input,
                        }) => {
                            if op_gen < worker_focus_gen.load(Ordering::Acquire) {
                                continue;
                            }
                            let discrete = matches!(input, Input::Key { .. } | Input::Button { .. });
                            if let Ok(Some(cursor)) = backend.inject(input) {
                                worker_events.send_cursor_echo(motion_seq, cursor);
                            }
                            if discrete {
                                sync_held_if_changed(
                                    &backend,
                                    &worker_events,
                                    &mut last_held,
                                    false,
                                );
                            }
                        }
                        NextOp::Snapshot => {
                            let current = backend.snapshot();
                            if last_snapshot.as_ref() != Some(&current) {
                                worker_events.send_snapshot(&current);
                                last_snapshot = Some(current);
                            }
                            sync_held_if_changed(&backend, &worker_events, &mut last_held, false);
                        }
                        NextOp::Exit => {
                            backend.release_all_inputs();
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            state,
            events,
            focus_generation,
            cancel,
            thread: Some(thread),
        })
    }

    fn push_p0(&self, op: DesktopP0Op) {
        let (lock, cvar) = &*self.state;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if !enqueue_desktop_p0(&mut q, op) {
            let fenced_gen = self.focus_generation.fetch_add(1, Ordering::AcqRel);
            self.events
                .send_focus_ended(fenced_gen, DesktopInputEndReason::InputQueueFull);
            self.cancel.cancel();
        }
        cvar.notify_one();
    }

    fn push_p1(&self, op: DesktopP1Op) {
        let (lock, cvar) = &*self.state;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if q.p1.len() >= MAX_QUEUED_DESKTOP_P1_OPS {
            // Fence stale events, notify Service so active focus routes and
            // generation counters stay synchronized, and schedule a full release.
            let fenced_gen = self.focus_generation.fetch_add(1, Ordering::AcqRel);
            q.p1.clear();
            self.events
                .send_focus_ended(fenced_gen, DesktopInputEndReason::InputQueueFull);
            if !enqueue_desktop_p0(&mut q, DesktopP0Op::ReleaseAll) {
                self.cancel.cancel();
            }
            cvar.notify_one();
            return;
        }
        q.p1.push_back(op);
        cvar.notify_one();
    }

    fn request_snapshot(&self) {
        let (lock, cvar) = &*self.state;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !q.closed {
            q.snapshot_requested = true;
            cvar.notify_one();
        }
    }

    async fn shutdown(mut self) {
        {
            let (lock, cvar) = &*self.state;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.p1.clear();
            q.p0.clear();
            q.p0.push_back(DesktopP0Op::ReleaseAllAndStop);
            q.closed = true;
            cvar.notify_one();
        }
        if let Some(handle) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

/// Runs one Desktop Agent IPC session until the Service sends `Shutdown`, the
/// transport closes, an I/O error occurs, or `cancel` is triggered.
pub async fn run_agent_bridge_session<S, B>(
    io: S,
    config: AgentBridgeConfig,
    backend: Arc<B>,
    recovery_report: Option<ControlMessage>,
    cancel: CancellationToken,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: AgentBackend,
{
    let (mut read_half, mut write_half) = tokio::io::split(io);
    let mut reader = FrameReader::new();

    write_control_with_timeout(
        &mut write_half,
        &ControlMessage::Hello {
            role: PipeRole::Agent,
            pid: config.pid,
            session_id: config.session_id,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .map_err(|err| io::Error::other(format!("Agent Hello write failed: {err}")))?;

    let welcome = timeout(HANDSHAKE_TIMEOUT, reader.read_frame(&mut read_half))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for Service Welcome",
            )
        })?
        .map_err(|err| io::Error::other(format!("Agent Welcome read failed: {err}")))?;
    match welcome {
        IpcFrame::Control(ControlMessage::Welcome {
            protocol_version, ..
        }) => {
            if protocol_version != IPC_VERSION {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Service IPC version mismatch: {protocol_version}"),
                ));
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected Service Welcome, got {other:?}"),
            ));
        }
    }

    let session_cancel = cancel.child_token();
    let (egress_tx, egress_rx) = priority_egress_channel();
    let events = AgentDesktopEvents::new(egress_tx.clone());

    let writer_cancel = session_cancel.child_token();
    let mut writer_task: Option<tokio::task::JoinHandle<Result<(), super::ipc::IpcError>>> =
        Some(tokio::spawn(async move {
            egress_rx
                .run_writer(write_half, WRITE_TIMEOUT, writer_cancel)
                .await
        }));

    if let Some(report) = recovery_report {
        let _ = egress_tx.send_p0_control(report);
    }

    let desktop_focus_generation = Arc::new(AtomicU64::new(0));
    let desktop_ops = DesktopOpsWorker::spawn(
        Arc::clone(&backend),
        events.clone(),
        Arc::clone(&desktop_focus_generation),
        session_cancel.clone(),
    )?;
    backend.start_desktop_input_forwarding(events.clone(), session_cancel.clone());

    // Match docs/specs/services/stream.md default (host auto-mute enabled when unset)
    // until Service pushes the persisted preference via StreamHostMuteChanged / StreamStart.
    let (host_mute_tx, _) = watch::channel(true);
    let (exclude_pid_tx, _) = watch::channel(None::<u32>);

    let mut active_stream: Option<RunningStream> = None;
    let mut starting_stream: Option<StartingStream> = None;
    let mut ping_seq = 0u64;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut snapshot_poll = tokio::time::interval(SNAPSHOT_POLL_INTERVAL);
    snapshot_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    snapshot_poll.tick().await;

    let mut loop_result: io::Result<()> = Ok(());

    loop {
        tokio::select! {
            biased;
            _ = session_cancel.cancelled() => {
                break;
            }
            writer_res = async {
                match writer_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            } => {
                writer_task = None;
                match writer_res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        loop_result = Err(io::Error::other(format!("Agent egress writer failed: {err}")));
                    }
                    Err(err) => {
                        loop_result = Err(io::Error::other(format!("Agent egress writer task failed: {err}")));
                    }
                }
                break;
            }
            ready_res = async {
                match starting_stream.as_mut() {
                    Some(starting) => (&mut starting.task).await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(starting) = starting_stream.take() else {
                    continue;
                };
                match ready_res {
                    Ok(Ok(handle)) => {
                        if starting.cancel.is_cancelled() {
                            let mut h = handle;
                            let _ = h.release_inputs();
                            h.shutdown().await;
                        } else {
                            active_stream = Some(RunningStream {
                                stream_id: starting.stream_id,
                                input_generation: 1,
                                cancel: starting.cancel,
                                settings_tx: starting.settings_tx,
                                telemetry_tx: starting.telemetry_tx,
                                media_backlog_resets: starting.media_backlog_resets,
                                audio_enabled: starting.audio_enabled,
                                keyframe_requested: starting.keyframe_requested,
                                handle: Some(handle),
                            });
                        }
                    }
                    Ok(Err(err)) => {
                        egress_tx.bind_idr_rearm_flag(None);
                        if !starting.cancel.is_cancelled() {
                            events.send_stream_failed(starting.stream_id, err.to_string());
                        }
                    }
                    Err(_) => {
                        egress_tx.bind_idr_rearm_flag(None);
                        if !starting.cancel.is_cancelled() {
                            events.send_stream_failed(
                                starting.stream_id,
                                "stream startup task panicked".to_owned(),
                            );
                        }
                    }
                }
            }
            frame_res = reader.read_frame(&mut read_half) => {
                match frame_res {
                    Ok(IpcFrame::Control(msg)) => {
                        match msg {
                            ControlMessage::Ping { seq } => {
                                let _ = egress_tx.send_p0_control(ControlMessage::Pong { seq });
                            }
                            ControlMessage::Pong { .. } => {}
                            ControlMessage::Shutdown { .. } => {
                                break;
                            }
                            ControlMessage::StreamStart {
                                stream_id,
                                settings,
                                host_mute_enabled,
                            } => {
                                if let Some(prev) = starting_stream.take() {
                                    cancel_and_join_starting(prev, &egress_tx).await;
                                }
                                if let Some(prev) = active_stream.take() {
                                    prev.stop(&egress_tx).await;
                                }
                                let _ = host_mute_tx.send_replace(host_mute_enabled);
                                let (settings_tx, settings_rx) = watch::channel(settings);
                                let (telemetry_tx, telemetry_rx) =
                                    watch::channel(TransportSample::default());
                                let media_backlog_resets = Arc::new(AtomicU64::new(0));
                                let keyframe_requested = Arc::new(AtomicBool::new(false));
                                let audio_flag = Arc::new(AtomicBool::new(true));
                                let stream_cancel = session_cancel.child_token();
                                egress_tx.bind_idr_rearm_flag(Some(Arc::clone(
                                    &keyframe_requested,
                                )));
                                let req = AgentStreamStartRequest {
                                    stream_id,
                                    settings,
                                    host_mute_rx: host_mute_tx.subscribe(),
                                    exclude_pid_rx: exclude_pid_tx.subscribe(),
                                    settings_rx,
                                    telemetry_rx,
                                    media_backlog_resets: Arc::clone(&media_backlog_resets),
                                    keyframe_requested: Arc::clone(&keyframe_requested),
                                    audio_enabled: Arc::clone(&audio_flag),
                                    egress: egress_tx.clone(),
                                    cancel: stream_cancel.clone(),
                                };
                                let backend_ref = Arc::clone(&backend);
                                let task = tokio::spawn(async move {
                                    backend_ref.start_stream(req).await
                                });
                                starting_stream = Some(StartingStream {
                                    stream_id,
                                    cancel: stream_cancel,
                                    settings_tx,
                                    telemetry_tx,
                                    media_backlog_resets,
                                    audio_enabled: audio_flag,
                                    keyframe_requested,
                                    task,
                                });
                            }
                            ControlMessage::StreamStop { stream_id } => {
                                if starting_stream
                                    .as_ref()
                                    .is_some_and(|s| s.stream_id == stream_id)
                                {
                                    if let Some(starting) = starting_stream.take() {
                                        cancel_and_join_starting(starting, &egress_tx).await;
                                    }
                                }
                                if active_stream
                                    .as_ref()
                                    .is_some_and(|s| s.stream_id == stream_id)
                                {
                                    if let Some(active) = active_stream.take() {
                                        active.stop(&egress_tx).await;
                                    }
                                }
                            }
                            ControlMessage::StreamUpdateSettings {
                                stream_id,
                                settings,
                            } => {
                                if let Some(active) = active_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    let _ = active.settings_tx.send(settings);
                                } else if let Some(starting) = starting_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    let _ = starting.settings_tx.send(settings);
                                }
                            }
                            ControlMessage::StreamRequestKeyframe { stream_id, .. } => {
                                if let Some(active) = active_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    active
                                        .keyframe_requested
                                        .store(true, Ordering::Release);
                                } else if let Some(starting) = starting_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    starting
                                        .keyframe_requested
                                        .store(true, Ordering::Release);
                                }
                            }
                            ControlMessage::StreamTelemetry {
                                stream_id,
                                rtt_ms,
                                packet_loss_delta,
                                route,
                                path_id,
                                backlog_resets,
                            } => {
                                let sample = TransportSample {
                                    rtt_ms,
                                    packet_loss_delta,
                                    route,
                                    path_id,
                                };
                                if let Some(active) = active_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    active
                                        .media_backlog_resets
                                        .store(backlog_resets, Ordering::Release);
                                    let _ = active.telemetry_tx.send(sample);
                                } else if let Some(starting) = starting_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    starting
                                        .media_backlog_resets
                                        .store(backlog_resets, Ordering::Release);
                                    let _ = starting.telemetry_tx.send(sample);
                                }
                            }
                            ControlMessage::StreamAudioEnabled { stream_id, enabled } => {
                                if let Some(active) = active_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    active.audio_enabled.store(enabled, Ordering::Release);
                                } else if let Some(starting) = starting_stream
                                    .as_ref()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    starting.audio_enabled.store(enabled, Ordering::Release);
                                }
                            }
                            ControlMessage::StreamHostMuteChanged { host_mute_enabled } => {
                                let _ = host_mute_tx.send_replace(host_mute_enabled);
                            }
                            ControlMessage::StreamAudioExcludePid { pid } => {
                                let _ = exclude_pid_tx.send_replace(pid);
                                backend.on_exclude_pid_changed(pid);
                            }
                            ControlMessage::StreamInputRelease {
                                stream_id,
                                input_generation,
                            } => {
                                let mut failed_stream: Option<String> = None;
                                if let Some(active) = active_stream
                                    .as_mut()
                                    .filter(|s| s.stream_id == stream_id)
                                {
                                    active.input_generation =
                                        active.input_generation.max(input_generation);
                                    if let Some(handle) = active.handle.as_mut()
                                        && let Err(err) = handle.release_inputs()
                                    {
                                        failed_stream =
                                            Some(format!("stream input release failed: {err}"));
                                    }
                                }
                                if let Some(reason) = failed_stream
                                    && let Some(active) = active_stream.take()
                                {
                                    let failed_id = active.stream_id;
                                    warn!(
                                        stream_id = failed_id,
                                        %reason,
                                        "stopping stream after input release failure without tearing down Agent IPC"
                                    );
                                    active.stop(&egress_tx).await;
                                    let _ = events.send_stream_failed(failed_id, reason);
                                }
                            }
                            ControlMessage::DesktopInputCapture { enabled } => {
                                desktop_ops.push_p0(DesktopP0Op::SetCapture(enabled));
                            }
                            ControlMessage::DesktopInputRoute {
                                generation,
                                dragging,
                            } => {
                                desktop_focus_generation.store(generation, Ordering::Release);
                                desktop_ops.push_p0(DesktopP0Op::Route {
                                    generation,
                                    dragging,
                                });
                            }
                            ControlMessage::DesktopInputReceiveRoute { generation } => {
                                desktop_focus_generation.store(generation, Ordering::Release);
                                desktop_ops.push_p0(DesktopP0Op::ReceiveRoute { generation });
                            }
                            ControlMessage::DesktopInputResumeLocal { generation } => {
                                desktop_focus_generation
                                    .fetch_max(generation.saturating_add(1), Ordering::AcqRel);
                                desktop_ops.push_p0(DesktopP0Op::ResumeLocal { generation });
                            }
                            ControlMessage::DesktopInputPlace {
                                focus_generation,
                                point,
                                motion_seq,
                            } => {
                                if focus_generation >= desktop_focus_generation.load(Ordering::Acquire)
                                {
                                    desktop_ops.push_p1(DesktopP1Op::Place {
                                        focus_generation,
                                        point,
                                        motion_seq,
                                    });
                                }
                            }
                            ControlMessage::DesktopInputRelease {
                                focus_generation,
                                kind,
                            } => {
                                desktop_focus_generation
                                    .fetch_max(focus_generation.saturating_add(1), Ordering::AcqRel);
                                if let Ok(input) = decode_release_input(kind) {
                                    desktop_ops.push_p0(DesktopP0Op::Release { input });
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(IpcFrame::Binary(bin)) => {
                        if bin.channel == BinaryChannelKind::DesktopInputEvent {
                            match decode_input_packet(&bin.payload) {
                                Ok(AgentInputPacket::StreamViewer {
                                    stream_id,
                                    input_generation,
                                    event,
                                }) => {
                                    let mut failed_stream: Option<String> = None;
                                    if let Some(active) = active_stream
                                        .as_mut()
                                        .filter(|s| s.stream_id == stream_id)
                                    {
                                        // Generation fence: drop any P1 key/button/pointer event
                                        // that predates a P0 StreamInputRelease!
                                        if input_generation < active.input_generation {
                                            continue;
                                        }
                                        if let Some(handle) = active.handle.as_mut()
                                            && let Err(err) =
                                                handle.apply_viewer_event(event.into_viewer_event())
                                        {
                                            if err.kind() == io::ErrorKind::WouldBlock {
                                                // StreamInputQueue already fenced, dropped stale
                                                // backlog, and triggered release_pending; isolate
                                                // to the stream without tearing down Agent IPC.
                                                warn!(
                                                    stream_id,
                                                    %err,
                                                    "stream input queue saturated; released held inputs and dropped burst"
                                                );
                                            } else {
                                                failed_stream = Some(format!(
                                                    "stream input apply failed: {err}"
                                                ));
                                            }
                                        }
                                    }
                                    if let Some(reason) = failed_stream
                                        && let Some(active) = active_stream.take()
                                    {
                                        let failed_id = active.stream_id;
                                        warn!(
                                            stream_id = failed_id,
                                            %reason,
                                            "stopping stream after input error without tearing down Agent IPC"
                                        );
                                        active.stop(&egress_tx).await;
                                        let _ = events.send_stream_failed(failed_id, reason);
                                    }
                                }
                                Ok(AgentInputPacket::DesktopInject {
                                    focus_generation,
                                    motion_seq,
                                    input,
                                }) => {
                                    if focus_generation
                                        >= desktop_focus_generation.load(Ordering::Acquire)
                                    {
                                        desktop_ops.push_p1(DesktopP1Op::Inject {
                                            focus_generation,
                                            motion_seq,
                                            input,
                                        });
                                    }
                                }
                                Ok(AgentInputPacket::DesktopRelease {
                                    focus_generation,
                                    input,
                                }) => {
                                    desktop_focus_generation
                                        .fetch_max(focus_generation, Ordering::AcqRel);
                                    desktop_ops.push_p0(DesktopP0Op::Release { input });
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(
                                        %err,
                                        "dropping malformed binary DesktopInputEvent packet from Service"
                                    );
                                }
                            }
                        }
                    }
                    Err(super::ipc::IpcError::Io(err))
                        if err.kind() == io::ErrorKind::UnexpectedEof =>
                    {
                        break;
                    }
                    Err(err) => {
                        loop_result = Err(io::Error::other(err.to_string()));
                        break;
                    }
                }
            }
            _ = heartbeat.tick() => {
                ping_seq = ping_seq.wrapping_add(1);
                if !egress_tx.send_p0_control(ControlMessage::Ping { seq: ping_seq }) {
                    break;
                }
            }
            _ = snapshot_poll.tick() => {
                desktop_ops.request_snapshot();
            }
        }
    }

    // Unconditional cleanup on every exit path: await any in-flight startup
    // task so it cannot orphan DXGI/display/audio state, stop active stream
    // (restoring display mode + host audio mute), release all held DesktopInput
    // keys and buttons, and finish the single-writer egress task cleanly.
    if let Some(starting) = starting_stream.take() {
        cancel_and_join_starting(starting, &egress_tx).await;
    }
    if let Some(active) = active_stream.take() {
        active.stop(&egress_tx).await;
    }
    desktop_ops.shutdown().await;
    session_cancel.cancel();
    egress_tx.close();
    if let Some(task) = writer_task.take() {
        let _ = task.await;
    }
    loop_result
}

#[cfg(windows)]
mod windows_backend {
    use std::{
        collections::VecDeque,
        future::Future,
        io,
        path::PathBuf,
        pin::Pin,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use miocube_windows_media::{DesktopCapture, desktop_switch::DesktopSwitchPolicy};
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    use crate::{
        desktop_input::{Input, Point},
        desktop_stream_experiment::{
            AudioFrame, AudioHostSink, AudioHostState, AudioResetReason, BacklogSignal,
            CapturePipelineInputs, CaptureTelemetry, HostAudioWorker, HostControlItem,
            HostStreamItem, SpawnedCapturePipeline, ViewerEvent, WindowsInputSession, WindowsMedia,
            spawn_capture_pipeline, start_host_audio_with_sink,
        },
        native_desktop_input::{
            Capture, CaptureQueue, DesktopHost, DesktopInputEndReason, FocusStop, HeldInput,
        },
        windows_desktop_input::WindowsInput,
    };

    use super::{
        AgentBackend, AgentDesktopEvents, AgentDesktopSnapshot, AgentStreamHandle,
        AgentStreamStartRequest,
    };

    const MAX_QUEUED_STREAM_INPUTS: usize = 512;

    enum StreamInputCmd {
        Apply(u64, ViewerEvent),
        Release,
        Shutdown,
    }

    #[derive(Default)]
    struct StreamInputQueue {
        inputs: VecDeque<(u64, ViewerEvent)>,
        release_pending: bool,
        shutdown: bool,
    }

    impl StreamInputQueue {
        fn enqueue(&mut self, fence: u64, event: ViewerEvent) -> bool {
            if matches!(event, ViewerEvent::Pointer { .. }) {
                if let Some((last_fence, last_event @ ViewerEvent::Pointer { .. })) =
                    self.inputs.back_mut()
                {
                    if *last_fence == fence {
                        *last_event = event;
                        return true;
                    }
                }
            }
            if self.inputs.len() >= MAX_QUEUED_STREAM_INPUTS {
                return false;
            }
            self.inputs.push_back((fence, event));
            true
        }
    }

    type SharedStreamInputQueue = Arc<(Mutex<StreamInputQueue>, Condvar)>;

    fn next_stream_input(queue: &SharedStreamInputQueue) -> StreamInputCmd {
        let (lock, ready) = &**queue;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.release_pending {
                state.release_pending = false;
                return StreamInputCmd::Release;
            }
            if state.shutdown {
                return StreamInputCmd::Shutdown;
            }
            if let Some((generation, event)) = state.inputs.pop_front() {
                return StreamInputCmd::Apply(generation, event);
            }
            state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    struct AgentAudioSink {
        stream_id: u64,
        audio_enabled: Arc<AtomicBool>,
        events: AgentDesktopEvents,
    }

    impl AudioHostSink for AgentAudioSink {
        fn is_enabled(&self) -> bool {
            self.audio_enabled.load(Ordering::Acquire)
        }

        fn enqueue_audio(&self, frame: AudioFrame) {
            let _ = self.events.send_audio_frame(self.stream_id, &frame);
        }

        fn publish_host_state(
            &mut self,
            _rt_handle: &tokio::runtime::Handle,
            state: AudioHostState,
            host_muted: bool,
        ) {
            let _ = self
                .events
                .send_stream_audio_state(self.stream_id, state, host_muted);
        }

        fn publish_reset_epoch(
            &mut self,
            _rt_handle: &tokio::runtime::Handle,
            reason: AudioResetReason,
        ) {
            let _ = self.events.send_stream_audio_reset(self.stream_id, reason);
        }
    }

    /// Real Windows Session N backend powering `--desktop-agent`.
    pub struct WindowsAgentBackend {
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
        media: Arc<WindowsMedia>,
        desktop_policy: DesktopSwitchPolicy,
        capture_queue: Arc<CaptureQueue>,
        input: Arc<WindowsInput>,
        route_cancel: std::sync::Mutex<Option<CancellationToken>>,
        injected_held: Arc<std::sync::Mutex<HeldInput>>,
    }

    impl WindowsAgentBackend {
        pub fn start(data_dir: PathBuf) -> io::Result<Self> {
            let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
                io::Error::other("WindowsAgentBackend::start requires an active Tokio runtime")
            })?;
            let media = Arc::new(WindowsMedia::installed()?);
            let desktop_policy = DesktopSwitchPolicy::service_agent();
            let capture_queue = Arc::new(CaptureQueue::default());
            let input = Arc::new(WindowsInput::start_with_policy(
                Arc::clone(&capture_queue),
                desktop_policy,
            )?);
            Ok(Self {
                data_dir,
                runtime,
                media,
                desktop_policy,
                capture_queue,
                input,
                route_cancel: std::sync::Mutex::new(None),
                injected_held: Arc::new(std::sync::Mutex::new(HeldInput::default())),
            })
        }

        fn replace_route_cancel(&self) -> CancellationToken {
            let next = CancellationToken::new();
            let mut slot = self.route_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = slot.replace(next.clone()) {
                prev.cancel();
            }
            next
        }

        fn cancel_route_waiter(&self) {
            let mut slot = self.route_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = slot.take() {
                prev.cancel();
            }
        }
    }

    struct WindowsAgentStreamHandle {
        cancel: CancellationToken,
        input_fence: Arc<std::sync::atomic::AtomicU64>,
        input_queue: SharedStreamInputQueue,
        input_thread: Option<JoinHandle<()>>,
        audio_worker: Option<HostAudioWorker>,
        forward_task: Option<tokio::task::JoinHandle<()>>,
        worker_done: Option<oneshot::Receiver<io::Result<()>>>,
    }

    impl AgentStreamHandle for WindowsAgentStreamHandle {
        fn apply_viewer_event(&mut self, event: ViewerEvent) -> io::Result<()> {
            let (lock, ready) = &*self.input_queue;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            if queue.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stream input worker closed",
                ));
            }
            let fence = self.input_fence.load(Ordering::Acquire);
            if !queue.enqueue(fence, event) {
                self.input_fence.fetch_add(1, Ordering::AcqRel);
                queue.inputs.clear();
                queue.release_pending = true;
                ready.notify_one();
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "stream input queue full",
                ));
            }
            ready.notify_one();
            Ok(())
        }

        fn release_inputs(&mut self) -> io::Result<()> {
            let (lock, ready) = &*self.input_queue;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            if queue.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stream input worker closed",
                ));
            }
            self.input_fence.fetch_add(1, Ordering::AcqRel);
            queue.inputs.clear();
            queue.release_pending = true;
            ready.notify_one();
            Ok(())
        }

        fn shutdown(mut self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async move {
                self.cancel.cancel();
                self.stop_input_worker();
                if let Some(audio) = self.audio_worker.take() {
                    audio.cancel_now();
                    audio.stop_async().await;
                }
                if let Some(task) = self.forward_task.take() {
                    let _ = task.await;
                }
                if let Some(worker_done) = self.worker_done.take() {
                    let _ = worker_done.await;
                }
                if let Some(handle) = self.input_thread.take() {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    })
                    .await;
                }
            })
        }
    }

    impl WindowsAgentStreamHandle {
        fn stop_input_worker(&self) {
            let (lock, ready) = &*self.input_queue;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            self.input_fence.fetch_add(1, Ordering::AcqRel);
            queue.inputs.clear();
            queue.release_pending = true;
            queue.shutdown = true;
            ready.notify_one();
        }
    }

    impl Drop for WindowsAgentStreamHandle {
        fn drop(&mut self) {
            self.stop_input_worker();
        }
    }

    impl AgentBackend for WindowsAgentBackend {
        fn snapshot(&self) -> AgentDesktopSnapshot {
            AgentDesktopSnapshot {
                interactive: self.input.interactive(),
                monitors: self.input.monitors().unwrap_or_default(),
                cursor: self.input.cursor().unwrap_or(Point::new(0, 0)),
            }
        }

        fn start_stream(
            &self,
            req: AgentStreamStartRequest,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>
        {
            Box::pin(async move {
                let initial_settings = req.settings;
                let backend = self.media.backend();
                let open_backend = Arc::clone(&backend);
                let desktop_policy = self.desktop_policy;
                let stream_cancel = req.cancel.child_token();

                let SpawnedCapturePipeline {
                    ready,
                    mut frames,
                    mut controls,
                    active_monitor,
                    worker_done,
                } = spawn_capture_pipeline(
                    move |capture: &DesktopCapture, parameters| {
                        open_backend.open_encoder(capture, parameters)
                    },
                    CapturePipelineInputs {
                        initial_settings,
                        evidence: None,
                        display_restore: Some(self.data_dir.clone()),
                        desktop_policy,
                        cancel: stream_cancel.clone(),
                        keyframe: Arc::clone(&req.keyframe_requested),
                        backlog: BacklogSignal::default(),
                        media_backlog_resets: Arc::clone(&req.media_backlog_resets),
                        settings_rx: req.settings_rx,
                        telemetry: CaptureTelemetry::Remote(req.telemetry_rx),
                        lease: None,
                    },
                )?;

                let (topology, width, height, implementation) = tokio::select! {
                    _ = stream_cancel.cancelled() => {
                        stream_cancel.cancel();
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            worker_done,
                        )
                        .await;
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "desktop stream startup cancelled",
                        ));
                    }
                    ready_res = ready => {
                        match ready_res {
                            Ok(info) => info,
                            Err(_) => {
                                stream_cancel.cancel();
                                let err = match tokio::time::timeout(
                                    std::time::Duration::from_secs(3),
                                    worker_done,
                                )
                                .await
                                {
                                    Ok(Ok(Err(err))) => err,
                                    _ => io::Error::other(
                                        "desktop capture worker exited before ready",
                                    ),
                                };
                                return Err(err);
                            }
                        }
                    }
                };

                let events = AgentDesktopEvents::new(req.egress.clone());
                let audio_sink = AgentAudioSink {
                    stream_id: req.stream_id,
                    audio_enabled: Arc::clone(&req.audio_enabled),
                    events: events.clone(),
                };
                let audio_worker = start_host_audio_with_sink(
                    backend,
                    self.data_dir.clone(),
                    Some(req.host_mute_rx),
                    Some(req.exclude_pid_rx),
                    audio_sink,
                    stream_cancel.clone(),
                );

                // Dedicated windowless OS thread for Win32 stream input injection
                // with `DesktopSwitchPolicy::service_agent()`.
                let input_fence = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let worker_input_fence = Arc::clone(&input_fence);
                let input_queue: SharedStreamInputQueue =
                    Arc::new((Mutex::new(StreamInputQueue::default()), Condvar::new()));
                let worker_input_queue = Arc::clone(&input_queue);
                let input_thread = match thread::Builder::new()
                    .name("miocube-agent-stream-input".to_owned())
                    .spawn(move || {
                        let mut session = WindowsInputSession::with_monitor_and_policy(
                            active_monitor,
                            desktop_policy,
                        );
                        loop {
                            match next_stream_input(&worker_input_queue) {
                                StreamInputCmd::Apply(gen_id, event) => {
                                    if gen_id < worker_input_fence.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    let _ = session.apply(event);
                                }
                                StreamInputCmd::Release => {
                                    let _ = session.release();
                                }
                                StreamInputCmd::Shutdown => {
                                    let _ = session.release();
                                    break;
                                }
                            }
                        }
                    }) {
                    Ok(handle) => handle,
                    Err(err) => {
                        stream_cancel.cancel();
                        audio_worker.cancel_now();
                        audio_worker.stop_async().await;
                        let _ =
                            tokio::time::timeout(std::time::Duration::from_secs(3), worker_done)
                                .await;
                        return Err(err);
                    }
                };

                events.send_stream_ready(
                    req.stream_id,
                    initial_settings.codec,
                    implementation,
                    width,
                    height,
                    topology,
                );

                let forward_cancel = stream_cancel.clone();
                let forward_events = events.clone();
                let stream_id = req.stream_id;
                let forward_task = tokio::spawn(async move {
                    let mut reconfigure_epoch = 0u64;
                    loop {
                        tokio::select! {
                            biased;
                            _ = forward_cancel.cancelled() => break,
                            control = controls.recv() => {
                                let Some(control) = control else {
                                    break;
                                };
                                match control {
                                    HostControlItem::Displays(topology) => {
                                        let _ = forward_events
                                            .send_stream_displays(stream_id, topology);
                                    }
                                    HostControlItem::Cursor(cursor) => {
                                        let _ = forward_events
                                            .send_cursor_update(stream_id, &cursor);
                                    }
                                }
                            }
                            frame_item = frames.recv() => {
                                let Some(frame_item) = frame_item else {
                                    break;
                                };
                                match frame_item {
                                    Ok(HostStreamItem::Frame(frame)) => {
                                        let _ = forward_events.send_video_frame(
                                            stream_id,
                                            &frame,
                                            false,
                                            reconfigure_epoch,
                                        );
                                    }
                                    Ok(HostStreamItem::Reconfigured {
                                        codec,
                                        encoder_implementation,
                                        width,
                                        height,
                                        first_frame,
                                        topology,
                                        on_epoch_switch,
                                    }) => {
                                        reconfigure_epoch = reconfigure_epoch.saturating_add(1);
                                        if !forward_events.send_stream_reconfigured(
                                            stream_id,
                                            reconfigure_epoch,
                                            codec,
                                            encoder_implementation,
                                            width,
                                            height,
                                            topology,
                                        ) {
                                            break;
                                        }
                                        let _ = forward_events.send_video_frame(
                                            stream_id,
                                            &first_frame,
                                            true,
                                            reconfigure_epoch,
                                        );
                                        if let Some(on_epoch_switch) = on_epoch_switch {
                                            on_epoch_switch();
                                        }
                                    }
                                    Err(err) => {
                                        let _ = forward_events
                                            .send_stream_failed(stream_id, err.to_string());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });

                Ok(Box::new(WindowsAgentStreamHandle {
                    cancel: stream_cancel,
                    input_fence,
                    input_queue,
                    input_thread: Some(input_thread),
                    audio_worker: Some(audio_worker),
                    forward_task: Some(forward_task),
                    worker_done: Some(worker_done),
                }) as Box<dyn AgentStreamHandle>)
            })
        }

        fn set_capture(&self, enabled: bool) {
            self.input.capture(enabled);
        }

        fn route(&self, generation: u64, dragging: bool, events: AgentDesktopEvents) -> bool {
            let stop = FocusStop::new_for_agent();
            if !self.input.route(generation, stop.clone(), dragging) {
                return false;
            }
            let route_cancel = self.replace_route_cancel();
            self.runtime.spawn(async move {
                tokio::select! {
                    biased;
                    _ = route_cancel.cancelled() => {}
                    _ = stop.cancelled() => {
                        let reason = stop
                            .recorded_reason()
                            .unwrap_or(DesktopInputEndReason::Closed);
                        events.send_focus_ended(generation, reason);
                    }
                }
            });
            true
        }

        fn receive_route(&self, generation: u64, events: AgentDesktopEvents) -> bool {
            let stop = FocusStop::new_for_agent();
            if !self.input.receive_route(generation, stop.clone()) {
                return false;
            }
            let route_cancel = self.replace_route_cancel();
            self.runtime.spawn(async move {
                tokio::select! {
                    biased;
                    _ = route_cancel.cancelled() => {}
                    _ = stop.cancelled() => {
                        let reason = stop
                            .recorded_reason()
                            .unwrap_or(DesktopInputEndReason::Closed);
                        events.send_focus_ended(generation, reason);
                    }
                }
            });
            true
        }

        fn resume_local(&self, generation: u64) {
            self.cancel_route_waiter();
            self.input.resume_local(generation);
        }

        fn place(&self, point: Point) -> io::Result<Point> {
            self.input.place(point)?;
            self.input.cursor()
        }

        fn inject(&self, input: Input) -> io::Result<Option<Point>> {
            let needs_cursor_echo = matches!(input, Input::Motion(_));
            self.input.inject(input)?;
            match input {
                Input::Key { key, down: true } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .keys
                        .insert(key);
                }
                Input::Key { key, down: false } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .keys
                        .remove(&key);
                }
                Input::Button { button, down: true } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .buttons
                        .insert(button);
                }
                Input::Button {
                    button,
                    down: false,
                } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .buttons
                        .remove(&button);
                }
                Input::Motion(_) | Input::Wheel { .. } => {}
            }
            if needs_cursor_echo {
                Ok(self.input.cursor().ok())
            } else {
                Ok(None)
            }
        }

        fn release(&self, input: Input) {
            match input {
                Input::Key { key, .. } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .keys
                        .remove(&key);
                }
                Input::Button { button, .. } => {
                    self.injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .buttons
                        .remove(&button);
                }
                Input::Motion(_) | Input::Wheel { .. } => {}
            }
            self.input.release(input);
        }

        fn release_all_inputs(&self) {
            self.cancel_route_waiter();
            self.input.capture(false);
            let mut to_release =
                std::mem::take(&mut *self.injected_held.lock().unwrap_or_else(|e| e.into_inner()));
            let (_, hook_held) = self.input.held_input();
            to_release.keys.extend(hook_held.keys);
            to_release.buttons.extend(hook_held.buttons);
            for key in to_release.keys {
                self.input.release(Input::Key { key, down: false });
            }
            for button in to_release.buttons {
                self.input.release(Input::Button {
                    button,
                    down: false,
                });
            }
        }

        fn held_input(&self) -> HeldInput {
            let mut merged = self
                .injected_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (_, hook_held) = self.input.held_input();
            merged.keys.extend(hook_held.keys);
            merged.buttons.extend(hook_held.buttons);
            merged.dragging |= hook_held.dragging;
            merged
        }

        fn start_desktop_input_forwarding(
            &self,
            events: AgentDesktopEvents,
            cancel: CancellationToken,
        ) {
            let queue = Arc::clone(&self.capture_queue);
            let input = Arc::clone(&self.input);
            let injected_held = Arc::clone(&self.injected_held);
            tokio::spawn(async move {
                let mut last_held: Option<HeldInput> = None;
                let sync_held = |events: &AgentDesktopEvents,
                                 input: &WindowsInput,
                                 injected_held: &std::sync::Mutex<HeldInput>,
                                 last_held: &mut Option<HeldInput>| {
                    let mut merged = injected_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let (_, hook_held) = input.held_input();
                    merged.keys.extend(hook_held.keys);
                    merged.buttons.extend(hook_held.buttons);
                    merged.dragging |= hook_held.dragging;
                    if last_held
                        .as_ref()
                        .is_none_or(|prev| !super::held_input_eq(prev, &merged))
                    {
                        let _ = events.send_held_state(&merged);
                        *last_held = Some(merged);
                    }
                };
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        captured = queue.recv() => {
                            match captured {
                                Capture::Motion {
                                    cursor,
                                    delta,
                                    left_held,
                                } => {
                                    sync_held(&events, &input, &injected_held, &mut last_held);
                                    if !events.send_captured_motion(cursor, delta, left_held) {
                                        cancel.cancel();
                                        break;
                                    }
                                }
                                Capture::Event {
                                    generation, input: captured_input, ..
                                } => {
                                    sync_held(&events, &input, &injected_held, &mut last_held);
                                    if !events.send_captured_event(generation, captured_input) {
                                        cancel.cancel();
                                        break;
                                    }
                                }
                                Capture::FileDrag { .. } => {
                                    // Local file drag initiation is owned by UserCompanion (T5).
                                }
                            }
                        }
                    }
                }
            });
        }
    }

    #[cfg(test)]
    mod stream_input_queue_tests {
        use super::*;
        use crate::desktop_stream_experiment::MouseButton;

        #[test]
        fn pointer_coalescing_stops_at_button_transitions() {
            let mut queue = StreamInputQueue::default();
            assert!(queue.enqueue(1, ViewerEvent::Pointer { x: 1, y: 1 }));
            assert!(queue.enqueue(1, ViewerEvent::Pointer { x: 2, y: 2 }));
            assert!(queue.enqueue(
                1,
                ViewerEvent::Button {
                    button: MouseButton::Left,
                    down: true
                }
            ));
            assert!(queue.enqueue(1, ViewerEvent::Pointer { x: 3, y: 3 }));
            assert_eq!(queue.inputs.len(), 3);
            assert_eq!(queue.inputs[0].1, ViewerEvent::Pointer { x: 2, y: 2 });
            assert!(matches!(
                queue.inputs[1].1,
                ViewerEvent::Button { down: true, .. }
            ));
            assert_eq!(queue.inputs[2].1, ViewerEvent::Pointer { x: 3, y: 3 });
        }

        #[test]
        fn release_has_independent_capacity_and_precedes_shutdown() {
            let mut state = StreamInputQueue::default();
            for usage in 0..MAX_QUEUED_STREAM_INPUTS {
                assert!(state.enqueue(
                    1,
                    ViewerEvent::Key {
                        usage: usage as u16,
                        down: true
                    }
                ));
            }
            assert!(!state.enqueue(
                1,
                ViewerEvent::Key {
                    usage: 1,
                    down: false
                }
            ));
            state.inputs.clear();
            state.release_pending = true;
            state.shutdown = true;
            let queue = Arc::new((Mutex::new(state), Condvar::new()));
            assert!(matches!(next_stream_input(&queue), StreamInputCmd::Release));
            assert!(matches!(
                next_stream_input(&queue),
                StreamInputCmd::Shutdown
            ));
        }
    }
}

#[cfg(windows)]
pub use windows_backend::WindowsAgentBackend;

#[cfg(test)]
mod desktop_queue_tests {
    use super::*;
    use crate::desktop_input::Button;

    fn queue() -> DesktopOpsQueueState {
        DesktopOpsQueueState {
            p0: VecDeque::new(),
            p1: VecDeque::new(),
            snapshot_requested: false,
            closed: false,
        }
    }

    #[test]
    fn release_capacity_is_reserved_and_collapses_to_release_all() {
        let mut q = queue();
        for generation in 0..MAX_QUEUED_DESKTOP_P0_OPS {
            assert!(enqueue_desktop_p0(
                &mut q,
                DesktopP0Op::Route {
                    generation: generation as u64,
                    dragging: false,
                }
            ));
        }
        for _ in 0..MAX_QUEUED_DESKTOP_RELEASE_OPS + 1 {
            assert!(enqueue_desktop_p0(
                &mut q,
                DesktopP0Op::Release {
                    input: Input::Button {
                        button: Button::Left,
                        down: false
                    },
                }
            ));
        }
        assert_eq!(q.p0.len(), MAX_QUEUED_DESKTOP_P0_OPS + 1);
        assert!(matches!(q.p0.back(), Some(DesktopP0Op::ReleaseAll)));
        assert!(!q.closed);
    }

    #[test]
    fn resume_local_uses_reserved_capacity_when_ordinary_queue_is_full() {
        let mut q = queue();
        for generation in 0..MAX_QUEUED_DESKTOP_P0_OPS {
            assert!(enqueue_desktop_p0(
                &mut q,
                DesktopP0Op::Route {
                    generation: generation as u64,
                    dragging: false
                }
            ));
        }
        assert!(enqueue_desktop_p0(
            &mut q,
            DesktopP0Op::ResumeLocal { generation: 200 }
        ));
        assert!(enqueue_desktop_p0(
            &mut q,
            DesktopP0Op::ResumeLocal { generation: 200 }
        ));
        assert_eq!(q.p0.len(), MAX_QUEUED_DESKTOP_P0_OPS + 1);
        assert!(matches!(
            q.p0.back(),
            Some(DesktopP0Op::ResumeLocal { generation: 200 })
        ));
    }

    #[test]
    fn capture_setting_coalesces_and_overflow_schedules_release() {
        let mut q = queue();
        assert!(enqueue_desktop_p0(&mut q, DesktopP0Op::SetCapture(false)));
        assert!(enqueue_desktop_p0(&mut q, DesktopP0Op::SetCapture(true)));
        assert_eq!(q.p0.len(), 1);
        assert!(matches!(q.p0.front(), Some(DesktopP0Op::SetCapture(true))));
        for generation in 1..MAX_QUEUED_DESKTOP_P0_OPS {
            assert!(enqueue_desktop_p0(
                &mut q,
                DesktopP0Op::Route {
                    generation: generation as u64,
                    dragging: false,
                }
            ));
        }
        assert!(!enqueue_desktop_p0(
            &mut q,
            DesktopP0Op::ReceiveRoute { generation: 200 }
        ));
        assert!(q.closed);
        assert!(matches!(q.p0.front(), Some(DesktopP0Op::ReleaseAllAndStop)));
    }

    #[tokio::test]
    async fn desktop_ops_worker_p1_overflow_notifies_service_focus_ended() {
        let (egress_tx, mut egress_rx) = priority_egress_channel();
        let events = AgentDesktopEvents::new(egress_tx);
        let state = Arc::new((Mutex::new(queue()), Condvar::new()));
        let focus_generation = Arc::new(AtomicU64::new(10));
        let worker = DesktopOpsWorker {
            state: Arc::clone(&state),
            events,
            focus_generation: Arc::clone(&focus_generation),
            cancel: CancellationToken::new(),
            thread: None,
        };

        for seq in 0..MAX_QUEUED_DESKTOP_P1_OPS {
            worker.push_p1(DesktopP1Op::Place {
                focus_generation: 10,
                point: Point::new(seq as i32, 0),
                motion_seq: seq as u64,
            });
        }
        assert_eq!(focus_generation.load(Ordering::Acquire), 10);

        // One more P1 op triggers overflow: fence generation, clear P1,
        // schedule ReleaseAll, and notify Service via DesktopInputFocusEnded.
        worker.push_p1(DesktopP1Op::Place {
            focus_generation: 10,
            point: Point::new(999, 999),
            motion_seq: 999,
        });

        assert_eq!(focus_generation.load(Ordering::Acquire), 11);
        {
            let q = state.0.lock().unwrap();
            assert!(q.p1.is_empty());
            assert!(matches!(q.p0.back(), Some(DesktopP0Op::ReleaseAll)));
        }

        let frame = egress_rx.recv().await.expect("DesktopInputFocusEnded frame");
        assert!(matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputFocusEnded {
                generation: 10,
                reason: DesktopInputEndReason::InputQueueFull,
            })
        ));
    }
}

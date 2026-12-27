//! Session N Desktop Agent runner and backend bridge for MIOPUNCH-291.
//!
//! Runs inside the interactive Session N Desktop Agent process (or over
//! `tokio::io::duplex` in cross-platform Linux tests) and connects to the
//! Session 0 Service's `AgentBridgeHub`:
//! - Performs the MCIP v2 `Hello`/`Welcome` handshake and delivers startup
//!   recovery results (`StartupRecoveryReport`) plus initial display/cursor
//!   snapshot (`DesktopInputSnapshot`).
//! - Uses the 4-priority single-writer egress scheduler (`P0` control/release >
//!   `P1` input/cursor > `P2` audio > `P3` video with automatic IDR re-arm on
//!   drop) so video/audio bursts never stall control, input, or release.
//! - On Windows, [`WindowsAgentBackend`] binds the real Session N media/input
//!   subsystems (`spawn_capture_pipeline`, `start_host_audio_with_sink`,
//!   `InputDesktopBinder`, `WindowsInput`) with `DesktopSwitchPolicy::service_agent()`
//!   so UAC/Winlogon/lockscreen transitions keep capturing and injecting.
//! - On exit, releases held input and restores host audio mute. The physical
//!   worker retains exclusive capture through display restoration, even if the
//!   IPC wait times out.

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
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    desktop_input::{Input, Point, Rect},
    desktop_stream::{
        AudioFrame, AudioHostState, AudioResetReason, Codec, CursorUpdate, DisplayTopology,
        Frame as VideoFrame, StreamSettings, TransportSample, VerifiedCapture, ViewerEvent,
        rate_control::StreamObservation,
    },
    native_desktop_input::{DesktopInputEndReason, HeldInput},
};

use super::{
    AgentAudioFrame, AgentVideoFrame,
    agent_protocol::{
        AgentCursorUpdate, AgentInputFeedback, AgentInputPacket, InputFailure, PriorityEgressTx,
        decode_input_packet, decode_release_input, encode_button, encode_input_packet,
        priority_egress_channel,
    },
    ipc::{
        BinaryChannelKind, ControlMessage, FrameReader, HANDSHAKE_TIMEOUT, IPC_VERSION, IpcFrame,
        PipeRole, WRITE_TIMEOUT, write_control_with_timeout,
    },
    media_mux::SessionScope,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CAPTURE_RETIRE_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_START_CANCEL_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUEUED_DESKTOP_P0_OPS: usize = 128;
const MAX_QUEUED_DESKTOP_RELEASE_OPS: usize = 32;
pub(super) const MAX_QUEUED_DESKTOP_P1_OPS: usize = 512;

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
    pub refresh_hz: Vec<Option<u16>>,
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
    fn release_inputs(&mut self, commit_epoch: Option<u64>) -> io::Result<()>;

    /// Waits for the capture worker to exit while the stream is active.
    /// Dropping the wait must leave completion available for the next poll.
    fn wait_for_capture_exit(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(std::future::pending())
    }

    /// Releases input and audio, reporting capture that is still retiring.
    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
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
                refresh_hz: snapshot.refresh_hz.clone(),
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
        capture: VerifiedCapture,
        topology: DisplayTopology,
    ) -> bool {
        let supported_codecs = capture.supported_codecs().to_vec();
        let (codec, width, height, encoder_implementation) = capture.into_agent_parts();
        if !self
            .egress
            .send_input_feedback(AgentInputFeedback::StreamCapabilities {
                stream_id,
                inputs: crate::desktop_stream::InputCapabilities::WINDOWS,
            })
        {
            return false;
        }
        self.egress.send_p0_control(ControlMessage::StreamReady {
            stream_id,
            codec,
            encoder_implementation,
            width,
            height,
            topology,
            supported_codecs,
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
        capture: VerifiedCapture,
        topology: Option<DisplayTopology>,
    ) -> bool {
        let (codec, width, height, encoder_implementation) = capture.into_agent_parts();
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

    pub fn send_stream_host_telemetry(&self, stream_id: u64, encode_us: u64) -> bool {
        self.egress
            .send_p0_control(ControlMessage::StreamHostTelemetry {
                stream_id,
                encode_us,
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
        self.send_owned_video(stream_id, frame.clone(), reconfigured, reconfig_epoch)
    }

    fn send_owned_video(
        &self,
        stream_id: u64,
        frame: VideoFrame,
        reconfigured: bool,
        reconfig_epoch: u64,
    ) -> bool {
        self.egress
            .send_p3_video_frame(AgentVideoFrame {
                stream_id,
                frame,
                reconfigured,
                reconfig_epoch,
            })
            .unwrap_or(false)
    }

    pub fn send_audio_frame(&self, stream_id: u64, frame: &AudioFrame) -> bool {
        self.egress.send_p2_audio(AgentAudioFrame {
            stream_id,
            frame: frame.clone(),
        })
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
/// loopback audio, `InputDesktopBinder`, and `WindowsInput`. In cross-platform
/// tests, mock backends implement this trait directly over `tokio::io::duplex`.
pub trait AgentBackend: Send + Sync + 'static {
    fn snapshot(&self) -> AgentDesktopSnapshot;

    fn start_stream(
        &self,
        req: AgentStreamStartRequest,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>;

    fn start_offered_stream(
        &self,
        req: AgentStreamStartRequest,
        _candidates: Vec<Codec>,
        _observations: watch::Receiver<Option<StreamObservation>>,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>> {
        self.start_stream(req)
    }

    fn set_capture(&self, enabled: bool);

    fn route(&self, generation: u64, dragging: bool, events: AgentDesktopEvents) -> bool;

    fn receive_route(&self, generation: u64, events: AgentDesktopEvents) -> bool;

    fn resume_local(&self, generation: u64);

    fn place(&self, point: Point) -> io::Result<Point>;

    fn inject(&self, input: Input) -> io::Result<Option<Point>>;

    fn release(&self, input: Input) -> io::Result<()>;

    fn release_all_inputs(&self) -> io::Result<()>;

    /// Production probes and binds the active input desktop on the desktop-ops thread.
    fn input_desktop(&self) -> io::Result<Option<String>> {
        Ok(None)
    }

    fn reconcile_inputs(&self) -> io::Result<()> {
        self.release_all_inputs()
    }

    fn held_input(&self) -> HeldInput;

    fn start_desktop_input_forwarding(&self, events: AgentDesktopEvents, cancel: CancellationToken);

    /// Optional hook invoked whenever the Service updates the UserCompanion PID
    /// excluded from WASAPI process loopback capture.
    fn on_exclude_pid_changed(&self, _pid: Option<u32>) {}
}

pub(crate) type CaptureDone = oneshot::Receiver<io::Result<()>>;

/// Only the physical worker owns the permit. Neither dropping its observer
/// nor aborting the task waiting for readiness can release the display.
pub(crate) struct CaptureLease {
    permit: OwnedSemaphorePermit,
    done: oneshot::Sender<io::Result<()>>,
}

impl CaptureLease {
    pub(crate) fn acquire(slot: &Arc<Semaphore>) -> io::Result<(Self, CaptureDone)> {
        let permit = slot.clone().try_acquire_owned().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "desktop capture is active or still retiring; retry later",
            )
        })?;
        let (done, receiver) = oneshot::channel();
        Ok((Self { permit, done }, receiver))
    }

    pub(crate) fn run(self, worker: impl FnOnce() -> io::Result<()>) {
        // All worker locals (including the display controller on early
        // returns/unwind) must be gone before anyone can observe completion.
        let result = worker();
        drop(self.permit);
        let _ = self.done.send(result);
    }
}

fn retirement_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "desktop capture shutdown timed out; worker is still retiring",
    )
}

pub(crate) async fn wait_for_capture_retirement(done: CaptureDone) -> io::Result<()> {
    timeout(CAPTURE_RETIRE_TIMEOUT, done)
        .await
        .map_err(|_| retirement_timeout())?
        .map_err(|_| io::Error::other("desktop capture worker panicked"))?
}

pub(crate) async fn await_capture_ready<T>(
    cancel: &CancellationToken,
    ready: oneshot::Receiver<T>,
    done: CaptureDone,
) -> io::Result<(T, CaptureDone)> {
    let error = tokio::select! {
        biased;
        _ = cancel.cancelled() => io::Error::new(
            io::ErrorKind::Interrupted,
            "desktop stream startup cancelled",
        ),
        result = ready => match result {
            Ok(info) => return Ok((info, done)),
            Err(_) => io::Error::other("desktop capture worker exited before ready"),
        },
    };
    cancel.cancel();
    wait_for_capture_retirement(done).await?;
    Err(error)
}

pub(super) async fn wait_for_capture_worker(
    worker_done: &mut Option<CaptureDone>,
) -> io::Result<()> {
    let result = worker_done
        .as_mut()
        .expect("active capture worker not joined")
        .await;
    // Consume only after completion: other Agent IPC events can win the
    // select without losing the worker's exit notification.
    *worker_done = None;
    result.unwrap_or_else(|_| Err(io::Error::other("desktop capture worker panicked")))
}

type StreamHandle = Box<dyn AgentStreamHandle>;

enum StreamWorker {
    Starting(tokio::task::JoinHandle<io::Result<StreamHandle>>),
    Active(StreamHandle),
}

struct CurrentStream {
    stream_id: u64,
    cancel: CancellationToken,
    settings_tx: watch::Sender<StreamSettings>,
    telemetry_tx: watch::Sender<TransportSample>,
    observations: watch::Sender<Option<StreamObservation>>,
    media_backlog_resets: Arc<AtomicU64>,
    audio_enabled: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    input_generation: u64,
    startup_commit: Option<u64>,
    worker: StreamWorker,
}

enum StreamControl {
    Settings(StreamSettings),
    Keyframe,
    Telemetry(TransportSample, u64),
    Audio(bool),
}

struct RetiredCapture {
    stream_id: u64,
    egress: PriorityEgressTx,
    handle: StreamHandle,
}

impl RetiredCapture {
    async fn shutdown(mut self) {
        let stream_id = self.stream_id;
        if let Err(error) = self.handle.release_inputs(None) {
            warn!(stream_id, %error, "could not schedule release of stream input");
            self.egress.send_input_feedback(AgentInputFeedback::Status {
                stream_id: Some(stream_id),
                desktop: None,
                result: Err(InputFailure::new("schedule stream input release", error)),
            });
        }
        if let Err(error) = self.handle.shutdown().await {
            self.egress.send_p0_control(ControlMessage::StreamFailed {
                stream_id,
                message: error.to_string(),
            });
        }
    }
}

struct DesktopStreamSession<B> {
    backend: Arc<B>,
    events: AgentDesktopEvents,
    connection: CancellationToken,
    host_mute: watch::Sender<bool>,
    exclude_pid: watch::Sender<Option<u32>>,
    current: Option<CurrentStream>,
    retiring: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    replacement: Option<(u64, StreamSettings, bool, Vec<Codec>)>,
}

impl<B: AgentBackend> DesktopStreamSession<B> {
    fn new(backend: Arc<B>, events: AgentDesktopEvents, connection: CancellationToken) -> Self {
        Self {
            backend,
            events,
            connection,
            // Match the host auto-mute default until the Service sends its preference.
            host_mute: watch::channel(true).0,
            exclude_pid: watch::channel(None).0,
            current: None,
            retiring: None,
            replacement: None,
        }
    }

    fn set_host_mute(&self, enabled: bool) {
        let _ = self.host_mute.send_replace(enabled);
    }

    fn set_exclude_pid(&self, pid: Option<u32>) {
        let _ = self.exclude_pid.send_replace(pid);
        self.backend.on_exclude_pid_changed(pid);
    }

    async fn start(
        &mut self,
        stream_id: u64,
        settings: StreamSettings,
        host_mute: bool,
        candidates: Vec<Codec>,
    ) {
        if candidates.first() != Some(&settings.codec)
            || candidates.len() > 3
            || candidates
                .iter()
                .enumerate()
                .any(|(i, c)| candidates[..i].contains(c))
        {
            self.events
                .send_stream_failed(stream_id, "invalid agent codec offer".to_owned());
            return;
        }
        self.stop().await;
        if self.retiring.is_some() {
            if let Some((old, ..)) = self
                .replacement
                .replace((stream_id, settings, host_mute, candidates))
            {
                self.events
                    .send_stream_failed(old, "capture request superseded".to_owned());
            }
            return;
        }
        self.launch(stream_id, settings, host_mute, candidates);
    }

    fn launch(
        &mut self,
        stream_id: u64,
        settings: StreamSettings,
        host_mute: bool,
        candidates: Vec<Codec>,
    ) {
        self.set_host_mute(host_mute);
        let (settings_tx, settings_rx) = watch::channel(settings);
        let (telemetry_tx, telemetry_rx) = watch::channel(TransportSample::default());
        let media_backlog_resets = Arc::new(AtomicU64::new(0));
        let keyframe_requested = Arc::new(AtomicBool::new(false));
        let audio_enabled = Arc::new(AtomicBool::new(settings.audio_enabled));
        let cancel = self.connection.child_token();
        let egress = self.events.egress();
        egress.open_media_session(SessionScope { stream_id });
        egress.bind_idr_rearm_flag(Some(keyframe_requested.clone()));
        let req = AgentStreamStartRequest {
            stream_id,
            settings,
            host_mute_rx: self.host_mute.subscribe(),
            exclude_pid_rx: self.exclude_pid.subscribe(),
            settings_rx,
            telemetry_rx,
            media_backlog_resets: media_backlog_resets.clone(),
            keyframe_requested: keyframe_requested.clone(),
            audio_enabled: audio_enabled.clone(),
            egress: egress.clone(),
            cancel: cancel.clone(),
        };
        let backend = self.backend.clone();
        let (observations, samples) = watch::channel(None);
        let task =
            tokio::spawn(
                async move { backend.start_offered_stream(req, candidates, samples).await },
            );
        self.current = Some(CurrentStream {
            stream_id,
            cancel,
            settings_tx,
            telemetry_tx,
            observations,
            media_backlog_resets,
            audio_enabled,
            keyframe_requested,
            input_generation: 1,
            startup_commit: None,
            worker: StreamWorker::Starting(task),
        });
    }

    fn matching(&mut self, stream_id: u64) -> Option<&mut CurrentStream> {
        self.current.as_mut().filter(|s| s.stream_id == stream_id)
    }

    fn control(&mut self, stream_id: u64, control: StreamControl) {
        if let Some((id, settings, _, candidates)) = &mut self.replacement
            && *id == stream_id
        {
            match control {
                StreamControl::Settings(next) => {
                    if settings.codec != next.codec {
                        *candidates = vec![next.codec];
                    }
                    *settings = next;
                }
                StreamControl::Audio(enabled) => settings.audio_enabled = enabled,
                // A new capture already starts at an IDR with a fresh path baseline.
                _ => {}
            }
            return;
        }
        let Some(stream) = self.matching(stream_id) else {
            return;
        };
        // Both phases share the same watches and flags: promotion cannot lose an update.
        match control {
            StreamControl::Settings(settings) => {
                let _ = stream.settings_tx.send(settings);
            }
            StreamControl::Keyframe => stream.keyframe_requested.store(true, Ordering::Release),
            StreamControl::Telemetry(sample, backlog_resets) => {
                stream
                    .media_backlog_resets
                    .store(backlog_resets, Ordering::Release);
                let _ = stream.telemetry_tx.send(sample);
            }
            StreamControl::Audio(enabled) => stream.audio_enabled.store(enabled, Ordering::Release),
        }
    }

    // Promotion is synchronous after the join. Only return from this cancellable wait
    // when a retired handle needs uninterrupted release and shutdown outside select!.
    async fn wait_for_retired_capture(&mut self) -> RetiredCapture {
        loop {
            // Keep the future in the owner across select cancellation. Only
            // capture replacement depends on display and speaker restoration.
            if let Some(shutdown) = &mut self.retiring {
                shutdown.await;
                self.retiring = None;
                if let Some((id, settings, mute, candidates)) = self.replacement.take() {
                    self.launch(id, settings, mute, candidates);
                }
            }
            let Some(stream) = &mut self.current else {
                return std::future::pending().await;
            };
            let stream_id = stream.stream_id;
            let handle = match &mut stream.worker {
                StreamWorker::Starting(task) => {
                    let result = task
                        .await
                        .unwrap_or_else(|_| Err(io::Error::other("stream startup task panicked")));
                    let cancelled = stream.cancel.is_cancelled();
                    match result {
                        Ok(mut handle) if !cancelled => {
                            // Ready and the first reconfiguration can reach the pipe
                            // before this task is promoted. Never reopen generation 1.
                            if stream.input_generation > 1
                                && let Err(err) =
                                    handle.release_inputs(stream.startup_commit.take())
                            {
                                self.events.send_stream_failed(stream_id, err.to_string());
                                drop(self.retire());
                                return RetiredCapture {
                                    stream_id,
                                    handle,
                                    egress: self.events.egress().clone(),
                                };
                            }
                            stream.worker = StreamWorker::Active(handle);
                            continue;
                        }
                        Ok(handle) => {
                            drop(self.retire());
                            handle
                        }
                        Err(err) => {
                            drop(self.retire());
                            if !cancelled {
                                if err.kind() == io::ErrorKind::Unsupported {
                                    self.events.egress().send_input_feedback(
                                        AgentInputFeedback::UnsupportedCapture {
                                            stream_id,
                                            message: err.to_string(),
                                        },
                                    );
                                } else {
                                    self.events.send_stream_failed(stream_id, err.to_string());
                                }
                            }
                            continue;
                        }
                    }
                }
                StreamWorker::Active(handle) => {
                    let message = match handle.wait_for_capture_exit().await {
                        Ok(()) => "desktop capture worker exited unexpectedly".to_owned(),
                        Err(err) => err.to_string(),
                    };
                    let retired = self.retire().expect("capture belonged to current stream");
                    self.events.send_stream_failed(stream_id, message);
                    let StreamWorker::Active(handle) = retired.worker else {
                        unreachable!("only an active stream can report capture exit");
                    };
                    handle
                }
            };
            return RetiredCapture {
                stream_id,
                egress: self.events.egress().clone(),
                handle,
            };
        }
    }

    async fn release_input(&mut self, stream_id: u64, generation: u64, commit_epoch: Option<u64>) {
        let Some(stream) = self.matching(stream_id) else {
            return;
        };
        if generation <= stream.input_generation {
            return;
        }
        stream.input_generation = generation;
        match &mut stream.worker {
            StreamWorker::Starting(_) => {
                if commit_epoch.is_some() {
                    stream.startup_commit = commit_epoch;
                }
            }
            StreamWorker::Active(handle) => {
                if let Err(err) = handle.release_inputs(commit_epoch) {
                    self.fail_input(stream_id, format!("stream input release failed: {err}"))
                        .await;
                }
            }
        }
    }

    async fn viewer_event(&mut self, stream_id: u64, generation: u64, event: ViewerEvent) {
        #[cfg(windows)]
        if let ViewerEvent::Key { usage, .. } = &event
            && !crate::windows_desktop_input::keymap::supports_stream_key(*usage)
        {
            return;
        }

        if let Some(stream) = self.matching(stream_id)
            && generation == stream.input_generation
            && let StreamWorker::Active(handle) = &mut stream.worker
            && let Err(err) = handle.apply_viewer_event(event)
        {
            self.fail_input(stream_id, format!("stream input apply failed: {err}"))
                .await;
        }
    }

    async fn fail_input(&mut self, stream_id: u64, reason: String) {
        warn!(stream_id, %reason, "stopping stream after input error without tearing down Agent IPC");
        self.stop().await;
        self.events.send_stream_failed(stream_id, reason);
    }

    async fn stop_if_current(&mut self, stream_id: u64) {
        if self
            .replacement
            .as_ref()
            .is_some_and(|(id, ..)| *id == stream_id)
        {
            self.replacement = None;
        }
        if self.matching(stream_id).is_some() {
            self.stop().await;
        }
    }

    fn retire(&mut self) -> Option<CurrentStream> {
        let stream = self.current.take()?;
        stream.cancel.cancel();
        let egress = self.events.egress();
        egress.bind_idr_rearm_flag(None);
        egress.close_media_session(SessionScope {
            stream_id: stream.stream_id,
        });
        Some(stream)
    }

    async fn stop(&mut self) {
        if let Some(stream) = self.retire() {
            self.retiring = Some(Box::pin(Self::shutdown_worker(self.events.clone(), stream)));
        }
    }

    async fn shutdown_worker(events: AgentDesktopEvents, stream: CurrentStream) {
        let handle = match stream.worker {
            StreamWorker::Active(handle) => handle,
            StreamWorker::Starting(mut task) => {
                let result = match timeout(STREAM_START_CANCEL_JOIN_TIMEOUT, &mut task).await {
                    Ok(result) => result,
                    Err(_) => {
                        // Completion can win the race with abort; its handle still needs teardown.
                        task.abort();
                        task.await
                    }
                };
                match result {
                    Ok(Ok(handle)) => handle,
                    Ok(Err(err)) if err.kind() == io::ErrorKind::TimedOut => {
                        events.send_stream_failed(stream.stream_id, err.to_string());
                        return;
                    }
                    Err(err) if err.is_cancelled() => {
                        events
                            .send_stream_failed(stream.stream_id, retirement_timeout().to_string());
                        return;
                    }
                    _ => return,
                }
            }
        };
        RetiredCapture {
            stream_id: stream.stream_id,
            egress: events.egress().clone(),
            handle,
        }
        .shutdown()
        .await;
    }
}

enum DesktopP0Op {
    SetCapture(bool),
    Route { generation: u64, dragging: bool },
    ReceiveRoute { generation: u64 },
    ResumeLocal { generation: u64 },
    Release { input: Input },
    ReleaseAll,
    Recover { generation: u64 },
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
        DesktopP0Op::ResumeLocal { .. }
            | DesktopP0Op::Release { .. }
            | DesktopP0Op::ReleaseAll
            | DesktopP0Op::Recover { .. }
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

impl DesktopP1Op {
    fn fail(self, events: &AgentDesktopEvents, error: InputFailure) {
        let feedback = match self {
            Self::Place {
                focus_generation,
                motion_seq,
                ..
            } => AgentInputFeedback::Place {
                generation: focus_generation,
                motion_seq,
                result: Err(error),
            },
            Self::Inject { motion_seq, .. } if motion_seq != 0 => {
                AgentInputFeedback::MotionFailed { motion_seq, error }
            }
            Self::Inject { .. } => return,
        };
        events.egress().send_input_feedback(feedback);
    }
}

fn input_status(
    events: &AgentDesktopEvents,
    last: &mut Option<AgentInputFeedback>,
    stream_id: Option<u64>,
    desktop: Option<String>,
    result: Result<(), InputFailure>,
) {
    let feedback = AgentInputFeedback::Status {
        stream_id,
        desktop,
        result,
    };
    if last.as_ref() != Some(&feedback) {
        events.egress().send_input_feedback(feedback.clone());
        *last = Some(feedback);
    }
}

fn desktop_changed() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "active input desktop changed")
}

fn held_input_eq(a: &HeldInput, b: &HeldInput) -> bool {
    a.dragging == b.dragging && a.keys == b.keys && a.buttons == b.buttons
}

/// Off-runtime single-worker dispatcher for all potentially blocking
/// `AgentBackend` desktop-input & snapshot calls (Win32 `SendInput`,
/// `GetPhysicalCursorPos`, `EnumDisplayMonitors`, `OpenInputDesktop`), keeping the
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
        reconciled: Arc<AtomicBool>,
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
                let mut last_status = None;
                let mut route: Option<(u64, Option<String>)> = None;
                let mut last_desktop: Option<Option<String>> = None;
                let mut release_pending = false;
                let report = |last: &mut Option<AgentInputFeedback>, desktop, result| {
                    input_status(&worker_events, last, None, desktop, result);
                };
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
                    let probe = |release_pending: bool| {
                        if !reconciled.load(Ordering::Acquire) || release_pending {
                            return Err(io::Error::other("agent input recovery has not completed"));
                        }
                        backend.input_desktop()
                    };
                    match next {
                        NextOp::P0(DesktopP0Op::SetCapture(enabled)) => {
                            backend.set_capture(enabled)
                        }
                        NextOp::P0(
                            op @ (DesktopP0Op::Route { generation, .. }
                            | DesktopP0Op::ReceiveRoute { generation }),
                        ) => {
                            let result = (|| {
                                if generation != worker_focus_gen.load(Ordering::Acquire) {
                                    return Err(io::Error::other("stale focus generation"));
                                }
                                let desktop = probe(release_pending)?;
                                let installed = match op {
                                    DesktopP0Op::Route { dragging, .. } => {
                                        backend.route(generation, dragging, worker_events.clone())
                                    }
                                    _ => backend.receive_route(generation, worker_events.clone()),
                                };
                                if !installed {
                                    return Err(io::Error::other("Win32 rejected the focus route"));
                                }
                                let verified = backend.input_desktop().and_then(|current| {
                                    if generation != worker_focus_gen.load(Ordering::Acquire)
                                        || current != desktop
                                    {
                                        Err(desktop_changed())
                                    } else {
                                        Ok(())
                                    }
                                });
                                if let Err(error) = verified {
                                    backend.resume_local(generation);
                                    return Err(error);
                                }
                                last_desktop = Some(desktop.clone());
                                route = Some((generation, desktop));
                                Ok(())
                            })()
                            .map_err(|error| InputFailure::new("install focus route", error));
                            worker_events
                                .egress()
                                .send_input_feedback(AgentInputFeedback::Route {
                                    generation,
                                    result,
                                });
                        }
                        NextOp::P0(DesktopP0Op::ResumeLocal { generation }) => {
                            backend.resume_local(generation);
                            if route
                                .as_ref()
                                .is_some_and(|(active, _)| *active == generation)
                            {
                                route = None;
                            }
                        }
                        NextOp::P0(DesktopP0Op::Release { input }) => {
                            if let Err(error) = backend.release(input) {
                                release_pending = true;
                                report(
                                    &mut last_status,
                                    None,
                                    Err(InputFailure::new("release input", error)),
                                );
                            }
                        }
                        NextOp::P0(DesktopP0Op::Recover { generation }) => {
                            backend.resume_local(generation);
                            if route
                                .as_ref()
                                .is_some_and(|(active, _)| *active == generation)
                            {
                                route = None;
                            }
                            if let Err(error) = backend.release_all_inputs() {
                                release_pending = true;
                                report(
                                    &mut last_status,
                                    None,
                                    Err(InputFailure::new("release held input", error)),
                                );
                            }
                        }
                        NextOp::P0(DesktopP0Op::ReleaseAll) => {
                            if let Some((generation, _)) = route.take() {
                                backend.resume_local(generation);
                            }
                            if let Err(error) = backend.release_all_inputs() {
                                release_pending = true;
                                report(
                                    &mut last_status,
                                    None,
                                    Err(InputFailure::new("release held input", error)),
                                );
                            }
                        }
                        NextOp::P0(DesktopP0Op::ReleaseAllAndStop) | NextOp::Exit => {
                            if let Some((generation, _)) = route.take() {
                                backend.resume_local(generation);
                            }
                            if let Err(error) = backend.release_all_inputs() {
                                report(
                                    &mut last_status,
                                    None,
                                    Err(InputFailure::new("shutdown release", error)),
                                );
                            }
                            break;
                        }
                        NextOp::P1(op) => {
                            let generation = match &op {
                                DesktopP1Op::Place {
                                    focus_generation, ..
                                }
                                | DesktopP1Op::Inject {
                                    focus_generation, ..
                                } => *focus_generation,
                            };
                            // Old P1 frames can still arrive after a P0 stop or
                            // release. They must not touch the new desktop/focus.
                            if generation < worker_focus_gen.load(Ordering::Acquire) {
                                if matches!(op, DesktopP1Op::Place { .. }) {
                                    op.fail(
                                        &worker_events,
                                        InputFailure::new(
                                            "input fence",
                                            io::Error::other("stale focus generation"),
                                        ),
                                    );
                                }
                                continue;
                            }
                            let mut name = None;
                            let result = (|| {
                                let current = probe(release_pending)?;
                                name = current.clone();
                                if route
                                    .as_ref()
                                    .map(|(_, desktop)| desktop)
                                    .or(last_desktop.as_ref())
                                    .is_some_and(|previous| *previous != current)
                                {
                                    return Err(desktop_changed());
                                }
                                last_desktop = Some(current.clone());
                                let cursor = match &op {
                                    DesktopP1Op::Place { point, .. } => {
                                        backend.place(*point).map(Some)
                                    }
                                    DesktopP1Op::Inject { input, .. } => backend.inject(*input),
                                }?;
                                if backend.input_desktop()? != current {
                                    return Err(desktop_changed());
                                }
                                Ok(cursor)
                            })();
                            if generation < worker_focus_gen.load(Ordering::Acquire) {
                                if matches!(op, DesktopP1Op::Place { .. }) {
                                    op.fail(
                                        &worker_events,
                                        InputFailure::new(
                                            "input fence",
                                            io::Error::other("focus ended during placement"),
                                        ),
                                    );
                                }
                                continue;
                            }
                            match result {
                                Ok(cursor) => {
                                    match (op, cursor) {
                                        (DesktopP1Op::Place { motion_seq, .. }, Some(point)) => {
                                            worker_events.egress().send_input_feedback(
                                                AgentInputFeedback::Place {
                                                    generation,
                                                    motion_seq,
                                                    result: Ok(point),
                                                },
                                            );
                                        }
                                        (DesktopP1Op::Inject { motion_seq, .. }, Some(point))
                                            if motion_seq != 0 =>
                                        {
                                            worker_events.send_cursor_echo(motion_seq, point);
                                            report(&mut last_status, name, Ok(()));
                                            // Motion cannot mutate the journal. Discrete operations
                                            // and independent snapshots publish held changes.
                                            continue;
                                        }
                                        _ => {}
                                    }
                                    report(&mut last_status, name, Ok(()));
                                }
                                Err(error) => {
                                    let operation = match &op {
                                        DesktopP1Op::Place { .. } => "place cursor",
                                        DesktopP1Op::Inject { .. } => "apply desktop input",
                                    };
                                    let error = InputFailure::new(operation, error);
                                    op.fail(&worker_events, error.clone());
                                    report(&mut last_status, name, Err(error));
                                    let active =
                                        route.take().map_or(generation, |(active, _)| active);
                                    worker_focus_gen
                                        .fetch_max(generation.saturating_add(1), Ordering::AcqRel);
                                    backend.resume_local(active);
                                    worker_events
                                        .send_focus_ended(active, DesktopInputEndReason::Closed);
                                    if let Err(error) = backend.release_all_inputs() {
                                        release_pending = true;
                                        report(
                                            &mut last_status,
                                            None,
                                            Err(InputFailure::new(
                                                "release after input failure",
                                                error,
                                            )),
                                        );
                                    }
                                    // A failing command is never replayed on the new desktop.
                                    // Refresh the baseline before accepting a new operation.
                                    let (lock, _) = &*worker_state;
                                    lock.lock().unwrap().snapshot_requested = true;
                                }
                            }
                        }
                        NextOp::Snapshot => {
                            let recovering = !reconciled.load(Ordering::Acquire);
                            if recovering {
                                match backend.reconcile_inputs() {
                                    Ok(()) => reconciled.store(true, Ordering::Release),
                                    Err(error) => report(
                                        &mut last_status,
                                        None,
                                        Err(InputFailure::new("reconcile agent inputs", error)),
                                    ),
                                }
                            }
                            if release_pending && reconciled.load(Ordering::Acquire) {
                                match backend.release_all_inputs() {
                                    Ok(()) => release_pending = false,
                                    Err(error) => report(
                                        &mut last_status,
                                        None,
                                        Err(InputFailure::new("retry held input release", error)),
                                    ),
                                }
                            }
                            let desktop = probe(release_pending);
                            let mut current = backend.snapshot();
                            if let Some((active, expected)) = &route
                                && desktop.as_ref().ok() != Some(expected)
                            {
                                let active = *active;
                                route = None;
                                worker_focus_gen
                                    .fetch_max(active.saturating_add(1), Ordering::AcqRel);
                                backend.resume_local(active);
                                worker_events
                                    .send_focus_ended(active, DesktopInputEndReason::Disconnected);
                                if let Err(error) = backend.release_all_inputs() {
                                    release_pending = true;
                                    report(
                                        &mut last_status,
                                        None,
                                        Err(InputFailure::new(
                                            "release after desktop switch",
                                            error,
                                        )),
                                    );
                                }
                            }
                            match desktop {
                                Ok(desktop) if current.interactive && !release_pending => {
                                    last_desktop = Some(desktop.clone());
                                    report(&mut last_status, desktop, Ok(()));
                                }
                                Ok(_) => report(
                                    &mut last_status,
                                    None,
                                    Err(InputFailure::new(
                                        "probe input desktop",
                                        io::Error::other("interactive desktop unavailable"),
                                    )),
                                ),
                                Err(error) => {
                                    if reconciled.load(Ordering::Acquire) {
                                        report(
                                            &mut last_status,
                                            None,
                                            Err(InputFailure::new("bind input desktop", error)),
                                        );
                                    }
                                    current.interactive = false;
                                }
                            }
                            current.interactive &= !release_pending;
                            if last_snapshot.as_ref() != Some(&current) {
                                worker_events.send_snapshot(&current);
                                last_snapshot = Some(current);
                            }
                        }
                    }
                    sync_held_if_changed(&backend, &worker_events, &mut last_held, false);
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
        if matches!(
            op,
            DesktopP0Op::Route { .. } | DesktopP0Op::ReceiveRoute { .. }
        ) {
            q.p1.clear();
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
            // One generation-end notification fences the whole burst.
            // Per-frame P0 failures would overflow the control lane as well.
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
    let input_reconciled = Arc::new(AtomicBool::new(false));
    let desktop_ops = DesktopOpsWorker::spawn(
        Arc::clone(&backend),
        events.clone(),
        Arc::clone(&desktop_focus_generation),
        session_cancel.clone(),
        input_reconciled.clone(),
    )?;
    backend.start_desktop_input_forwarding(events.clone(), session_cancel.clone());

    let mut stream = DesktopStreamSession::new(backend, events, session_cancel.clone());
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
            retired = stream.wait_for_retired_capture() => stream.retiring = Some(Box::pin(retired.shutdown())),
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
                                stream.start(stream_id, settings, host_mute_enabled, vec![settings.codec]).await;
                            }
                            ControlMessage::StreamStartOffer { stream_id, settings, host_mute_enabled, candidates } => {
                                stream.start(stream_id, settings, host_mute_enabled, candidates).await;
                            }
                            ControlMessage::StreamStop { stream_id } => {
                                stream.stop_if_current(stream_id).await;
                            }
                            ControlMessage::StreamUpdateSettings { stream_id, settings } => {
                                stream.control(stream_id, StreamControl::Settings(settings));
                            }
                            ControlMessage::StreamRequestKeyframe { stream_id, .. } => {
                                stream.control(stream_id, StreamControl::Keyframe);
                            }
                            ControlMessage::StreamObservation {
                                stream_id, path_generation, sample_ms, rtt_ms,
                                packet_loss_total, delivered_total, route, path_id, backlog_resets,
                            } => {
                                if let Some(active) = stream.matching(stream_id) {
                                    active.media_backlog_resets.fetch_max(backlog_resets, Ordering::Release);
                                    active.observations.send_replace(Some(StreamObservation {
                                        path_generation, sample_ms, rtt_ms, packet_loss_total,
                                        delivered_total, route, path_id,
                                    }));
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
                                stream.control(stream_id, StreamControl::Telemetry(sample, backlog_resets));
                            }
                            ControlMessage::StreamAudioEnabled { stream_id, enabled } => {
                                stream.control(stream_id, StreamControl::Audio(enabled));
                            }
                            ControlMessage::StreamHostMuteChanged { host_mute_enabled } => {
                                if let Some((_, _, pending, _)) = &mut stream.replacement {
                                    *pending = host_mute_enabled;
                                }
                                stream.set_host_mute(host_mute_enabled);
                            }
                            ControlMessage::StreamAudioExcludePid { pid } => stream.set_exclude_pid(pid),
                            ControlMessage::StreamInputRelease { stream_id, input_generation } => {
                                stream.release_input(stream_id, input_generation, None).await;
                            }
                            ControlMessage::StreamInputCommit { stream_id, reconfigure_epoch, input_generation } => {
                                stream.release_input(stream_id, input_generation, Some(reconfigure_epoch)).await;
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
                                desktop_ops.push_p1(DesktopP1Op::Place {
                                    focus_generation,
                                    point,
                                    motion_seq,
                                });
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
                                    if input_reconciled.load(Ordering::Acquire) {
                                        stream.viewer_event(
                                            stream_id,
                                            input_generation,
                                            event.into_viewer_event(),
                                        ).await;
                                    }
                                }
                                Ok(AgentInputPacket::DesktopInject {
                                    focus_generation,
                                    motion_seq,
                                    input,
                                }) => {
                                    desktop_ops.push_p1(DesktopP1Op::Inject {
                                        focus_generation,
                                        motion_seq,
                                        input,
                                    });
                                }
                                Ok(AgentInputPacket::DesktopRelease {
                                    focus_generation,
                                    input,
                                }) => {
                                    desktop_focus_generation
                                        .fetch_max(focus_generation, Ordering::AcqRel);
                                    desktop_ops.push_p0(DesktopP0Op::Release { input });
                                }
                                Ok(AgentInputPacket::DesktopRecover { focus_generation }) => {
                                    desktop_focus_generation.fetch_max(
                                        focus_generation.saturating_add(1), Ordering::AcqRel,
                                    );
                                    desktop_ops.push_p0(DesktopP0Op::Recover { generation: focus_generation });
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

    // Stop input and audio even when capture outlives the bounded IPC wait.
    // The capture thread retains exclusive ownership through restoration.
    stream.stop().await;
    if let Some(shutdown) = stream.retiring.take() {
        shutdown.await;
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
        io::{self, Read, Seek, SeekFrom, Write},
        path::{Path, PathBuf},
        pin::Pin,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use miocube_windows_media::{
        DesktopCapture,
        desktop_switch::{DesktopSwitchPolicy, InputDesktopBinder},
    };
    use tokio_util::sync::CancellationToken;

    use crate::{
        desktop_input::{Input, PhysicalKey, Point, Rect},
        desktop_stream::{
            AudioFrame, AudioHostSink, AudioHostState, AudioResetReason, BacklogSignal,
            CapturePipelineInputs, CaptureTelemetry, HostAudioWorker, HostControlItem,
            HostStreamItem, SpawnedCapturePipeline, ViewerEvent, WindowsMedia,
            display_routing::DesktopRect,
            spawn_offered_pipeline, start_host_audio_with_sink,
            windows_stream_injector::{self, StreamInjector},
        },
        native_desktop_input::{
            Capture, CaptureQueue, DesktopHost, DesktopInputEndReason, FocusStop, HeldInput,
        },
        windows_desktop_input::{
            PhysicalPixels, WindowsInput, inject_desktop_point, inject_event, monitor_rects,
        },
        windows_service::config::open_input_ledger,
    };

    use super::{
        AgentBackend, AgentDesktopEvents, AgentDesktopSnapshot, AgentStreamHandle,
        AgentStreamStartRequest, CaptureDone, InputFailure, await_capture_ready, desktop_changed,
        held_input_eq, input_status, wait_for_capture_retirement, wait_for_capture_worker,
    };

    const MAX_QUEUED_STREAM_INPUTS: usize = 512;

    // One binder per windowless input thread. A successful probe means this
    // thread can bind; it does not certify that a later SendInput succeeded.
    thread_local! {
        static INPUT_BINDER: std::cell::RefCell<InputDesktopBinder> =
            std::cell::RefCell::new(InputDesktopBinder::new(DesktopSwitchPolicy::service_agent()));
    }

    fn bound_desktop() -> io::Result<String> {
        INPUT_BINDER.with(|binder| {
            binder
                .borrow()
                .current_name()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("input thread is not bound to a desktop"))
        })
    }

    fn ensure_active_desktop(expected: &str) -> io::Result<()> {
        let (_, active) = InputDesktopBinder::query_active_desktop()?;
        if active != expected {
            return Err(desktop_changed());
        }
        Ok(())
    }

    fn physical_cursor(expected: &str) -> io::Result<Point> {
        use windows_sys::Win32::{
            Foundation::POINT, UI::WindowsAndMessaging::GetPhysicalCursorPos,
        };
        ensure_active_desktop(expected)?;
        let _dpi = PhysicalPixels::enter()?;
        let mut point = POINT::default();
        // SAFETY: point lives for the duration of this synchronous Win32 call.
        if unsafe { GetPhysicalCursorPos(&mut point) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Point::new(point.x, point.y))
    }

    fn bind_input_desktop() -> io::Result<String> {
        INPUT_BINDER.with(|binder| binder.borrow_mut().sync().map(|bound| bound.desktop_name))
    }

    /// Write ahead of SendInput, and remove a hold only after an acknowledged
    /// up. A replacement can recover even if the old agent died between
    /// SendInput and its next pipe message. Desktop and stream holds have
    /// separate ownership; an ordinary desktop focus reset cannot release a
    /// running stream's inputs.
    struct InputJournal {
        file: std::fs::File,
        generation: u64,
        held: HeldInput,
        buffer: Vec<u8>,
    }

    // Alternate disjoint, sector-aligned slots. A torn new record cannot
    // destroy the last committed set. Only write the used prefix of a slot.
    const HOLD_SLOT: usize = 64 * 1024;

    fn decode_hold(slot: &[u8]) -> Option<(u64, HeldInput)> {
        if slot.get(..4)? != b"MIH1" {
            return None;
        }
        let generation = u64::from_le_bytes(slot.get(4..12)?.try_into().ok()?);
        let len = u32::from_le_bytes(slot.get(12..16)?.try_into().ok()?) as usize;
        let end = 16usize.checked_add(len)?;
        let record = slot.get(..end)?;
        if slot.get(end..end + 32)? != blake3::hash(record).as_bytes() {
            return None;
        }
        Some((generation, serde_json::from_slice(&record[16..]).ok()?))
    }

    fn encode_hold(bytes: &mut Vec<u8>, generation: u64, held: &HeldInput) -> io::Result<()> {
        bytes.clear();
        bytes.extend_from_slice(b"MIH1");
        bytes.extend_from_slice(&generation.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        serde_json::to_writer(&mut *bytes, held).map_err(io::Error::other)?;
        if bytes.len() + 32 > HOLD_SLOT {
            return Err(io::Error::other("input recovery slot exhausted"));
        }
        let size = (bytes.len() - 16) as u32;
        bytes[12..16].copy_from_slice(&size.to_le_bytes());
        let checksum = blake3::hash(bytes);
        bytes.extend_from_slice(checksum.as_bytes());
        Ok(())
    }

    fn recover_hold(bytes: &[u8]) -> io::Result<(u64, HeldInput)> {
        if let Some(record) = bytes
            .chunks(HOLD_SLOT)
            .filter_map(decode_hold)
            .max_by_key(|(generation, _)| *generation)
        {
            return Ok(record);
        }
        // Generation one is always written into the second slot, leaving
        // the original protected JSON intact through migration or a crash.
        let first = &bytes[..bytes.len().min(HOLD_SLOT)];
        let legacy = first.split(|b| *b == 0).next().unwrap_or_default();
        if legacy.is_empty() && first.iter().all(|b| *b == 0) {
            return Ok((0, HeldInput::default()));
        }
        Ok((0, serde_json::from_slice(legacy).map_err(io::Error::other)?))
    }

    impl InputJournal {
        fn open(path: PathBuf) -> io::Result<Self> {
            let mut file = open_input_ledger(&path)?;
            if file.metadata()?.len() > (2 * HOLD_SLOT) as u64 {
                return Err(io::Error::other("invalid input recovery ledger length"));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let (generation, held) = recover_hold(&bytes)?;
            file.set_len((2 * HOLD_SLOT) as u64)?;
            Ok(Self {
                file,
                held,
                generation,
                buffer: Vec::new(),
            })
        }

        fn save(&mut self, held: HeldInput) -> io::Result<()> {
            if held_input_eq(&self.held, &held) {
                return Ok(());
            }
            let generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("input generation exhausted"))?;
            encode_hold(&mut self.buffer, generation, &held)?;
            self.file
                .seek(SeekFrom::Start((generation % 2) * HOLD_SLOT as u64))?;
            self.file.write_all(&self.buffer)?;
            self.file.sync_data()?;
            self.generation = generation;
            self.held = held;
            Ok(())
        }

        fn apply(
            &mut self,
            event: Input,
            do_input: impl FnOnce(Input) -> io::Result<()>,
        ) -> io::Result<()> {
            if !matches!(event, Input::Key { .. } | Input::Button { .. }) {
                return do_input(event);
            }
            let mut next = self.held.clone();
            let down = match event {
                Input::Key { key, down } => {
                    if down {
                        next.keys.insert(key);
                    } else {
                        next.keys.remove(&key);
                    }
                    down
                }
                Input::Button { button, down } => {
                    if down {
                        next.buttons.insert(button);
                    } else {
                        next.buttons.remove(&button);
                    }
                    down
                }
                _ => unreachable!("only journal transitions reach this point"),
            };
            if down {
                let previous = self.held.clone();
                self.save(next)?;
                if let Err(error) = do_input(event) {
                    self.save(previous)?;
                    return Err(error);
                }
            } else {
                do_input(event)?;
                self.save(next)?;
            }
            Ok(())
        }

        fn release_all(
            &mut self,
            mut inject: impl FnMut(Input) -> io::Result<()>,
        ) -> io::Result<()> {
            let held = self.held.clone();
            let mut failure = None;
            let releases = held
                .keys
                .into_iter()
                .map(|key| Input::Key { key, down: false })
                .chain(held.buttons.into_iter().map(|button| Input::Button {
                    button,
                    down: false,
                }));
            for release in releases {
                if let Err(error) = self.apply(release, &mut inject) {
                    failure.get_or_insert(error);
                }
            }
            failure.map_or(Ok(()), Err)
        }
    }

    #[test]
    fn torn_hold_slot_preserves_legacy_then_last_commit() {
        let mut bytes = vec![0; 2 * HOLD_SLOT];
        let legacy = serde_json::to_vec(&HeldInput::default()).unwrap();
        bytes[..legacy.len()].copy_from_slice(&legacy);
        let mut pressed = HeldInput::default();
        pressed.keys.insert(PhysicalKey { page: 7, usage: 4 });
        let mut record = Vec::new();
        encode_hold(&mut record, 1, &pressed).unwrap();
        bytes[HOLD_SLOT..HOLD_SLOT + 12].copy_from_slice(&record[..12]);
        assert_eq!(recover_hold(&bytes).unwrap().0, 0);
        bytes[HOLD_SLOT..HOLD_SLOT + record.len()].copy_from_slice(&record);
        encode_hold(&mut record, 2, &HeldInput::default()).unwrap();
        bytes[..record.len()].copy_from_slice(&record);
        assert_eq!(recover_hold(&bytes).unwrap().0, 2);
        bytes[16] ^= 1;
        let (generation, held) = recover_hold(&bytes).unwrap();
        assert_eq!(generation, 1);
        assert!(held_input_eq(&held, &pressed));
    }

    fn journal_path(data_dir: &Path, session_id: u32, owner: &str) -> PathBuf {
        data_dir.join(format!("agent-{session_id}-{owner}-held-input.json"))
    }

    fn stream_input(
        desktop: &str,
        marker: usize,
        event: ViewerEvent,
        display: Option<DesktopRect>,
        journal: &mut InputJournal,
        injector: &mut StreamInjector,
        dispatch_press: impl FnOnce(Input) -> io::Result<()>,
    ) -> io::Result<()> {
        let input = match event {
            ViewerEvent::Pointer { x, y } => {
                let display =
                    display.ok_or_else(|| io::Error::other("stream display is unavailable"))?;
                let (px, py) = display
                    .map_pointer(x, y)
                    .ok_or_else(|| io::Error::other("invalid stream display bounds"))?;
                let (right, bottom) = display.edges().expect("mapped display has valid edges");
                let bounds = windows_stream_injector::point_bounds(Rect::new(
                    display.x, display.y, right, bottom,
                ))?
                .ok_or_else(|| {
                    io::Error::other("stream display changed before pointer dispatch")
                })?;
                ensure_active_desktop(desktop)?;
                return inject_desktop_point(marker, Point::new(px, py), bounds);
            }
            ViewerEvent::Key { usage, down } => {
                let key = PhysicalKey { page: 7, usage };
                if !down && !journal.held.keys.contains(&key) {
                    return Ok(());
                }
                Input::Key { key, down }
            }
            ViewerEvent::Button { button, down } => {
                let button = windows_stream_injector::button(button);
                if journal.held.buttons.contains(&button) == down {
                    return Ok(());
                }
                Input::Button { button, down }
            }
            ViewerEvent::Wheel { .. }
            | ViewerEvent::RelativePointer { .. }
            | ViewerEvent::TouchFrame(_)
            | ViewerEvent::TextCommit(_) => {
                ensure_active_desktop(desktop)?;
                return injector.apply(marker, &event, display);
            }
            ViewerEvent::ReleaseInput => {
                let cancel = injector.release();
                let release = journal.release_all(|input| {
                    ensure_active_desktop(desktop)?;
                    inject_event(marker, input)
                });
                return cancel.and(release);
            }
            _ => return Ok(()),
        };
        journal.apply(input, |input| {
            if matches!(
                input,
                Input::Key { down: true, .. } | Input::Button { down: true, .. }
            ) {
                return dispatch_press(input);
            }
            ensure_active_desktop(desktop)?;
            inject_event(marker, input)
        })
    }

    enum StreamInputCmd {
        Poll,
        Apply(u64, ViewerEvent),
        Release,
        Shutdown,
    }

    #[derive(Default)]
    struct StreamInputQueue {
        inputs: VecDeque<(u64, ViewerEvent)>,
        reconfigure_epoch: u64,
        candidate: Option<Box<dyn FnOnce() + Send + Sync>>,
        commit_pending: bool,
        release_pending: bool,
        shutdown: bool,
    }

    impl StreamInputQueue {
        fn begin_switch(&mut self, epoch: u64, candidate: Option<Box<dyn FnOnce() + Send + Sync>>) {
            self.reconfigure_epoch = epoch;
            self.commit_pending = false;
            // A codec-only change can overtake a pending display IDR.
            if candidate.is_some() {
                self.candidate = candidate;
            }
        }

        fn release(&mut self, commit_epoch: Option<u64>) {
            self.inputs.clear();
            self.release_pending = true;
            if commit_epoch == Some(self.reconfigure_epoch) {
                self.commit_pending = true;
            }
        }

        // Called only on the injection thread after successful held-state cleanup.
        fn commit(&mut self) {
            if !self.shutdown
                && !self.release_pending
                && std::mem::take(&mut self.commit_pending)
                && let Some(commit) = self.candidate.take()
            {
                commit();
            }
        }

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

    fn next_stream_input(queue: &SharedStreamInputQueue, refresh: bool) -> StreamInputCmd {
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
            if !refresh {
                state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let (next, timeout) = ready
                .wait_timeout(state, std::time::Duration::from_millis(40))
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            if timeout.timed_out() {
                return StreamInputCmd::Poll;
            }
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
        _display_recovery: Option<crate::desktop_stream::DisplayRecovery>,
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
        media: Arc<WindowsMedia>,
        desktop_policy: DesktopSwitchPolicy,
        capture_queue: Arc<CaptureQueue>,
        input: Arc<WindowsInput>,
        route_cancel: std::sync::Mutex<Option<(u64, CancellationToken)>>,
        desktop_holds: Arc<Mutex<InputJournal>>,
        stream_holds: Arc<Mutex<InputJournal>>,
        input_marker: usize,
    }

    impl WindowsAgentBackend {
        pub fn start(data_dir: PathBuf, session_id: u32) -> io::Result<Self> {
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
                desktop_holds: Arc::new(Mutex::new(InputJournal::open(journal_path(
                    &data_dir, session_id, "desktop",
                ))?)),
                stream_holds: Arc::new(Mutex::new(InputJournal::open(journal_path(
                    &data_dir, session_id, "stream",
                ))?)),
                // Match WindowsInput's hook marker so agent-injected controls
                // cannot cancel an incoming route or be recaptured as local input.
                input_marker: 0x4d69_6f43 ^ std::process::id() as usize,
                _display_recovery: (session_id != 0)
                    .then(|| crate::desktop_stream::DisplayRecovery::start(&data_dir))
                    .transpose()?,
                data_dir,
                runtime,
                media,
                desktop_policy,
                capture_queue,
                input,
                route_cancel: std::sync::Mutex::new(None),
            })
        }

        fn replace_route_cancel(&self, generation: u64) -> CancellationToken {
            let next = CancellationToken::new();
            let mut slot = self.route_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, prev)) = slot.replace((generation, next.clone())) {
                prev.cancel();
            }
            next
        }

        fn cancel_route_waiter(&self, generation: u64) {
            let mut slot = self.route_cancel.lock().unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|(active, _)| *active == generation)
                && let Some((_, prev)) = slot.take()
            {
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
        worker_done: Option<CaptureDone>,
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

        fn release_inputs(&mut self, commit_epoch: Option<u64>) -> io::Result<()> {
            let (lock, ready) = &*self.input_queue;
            let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
            if queue.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stream input worker closed",
                ));
            }
            self.input_fence.fetch_add(1, Ordering::AcqRel);
            queue.release(commit_epoch);
            ready.notify_one();
            Ok(())
        }

        fn wait_for_capture_exit(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(wait_for_capture_worker(&mut self.worker_done))
        }

        fn shutdown(mut self: Box<Self>) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> {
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
                if let Some(handle) = self.input_thread.take() {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    })
                    .await;
                }
                if let Some(done) = self.worker_done.take() {
                    wait_for_capture_retirement(done).await?;
                }
                Ok(())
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
            self.cancel.cancel();
            self.stop_input_worker();
        }
    }

    impl AgentBackend for WindowsAgentBackend {
        fn snapshot(&self) -> AgentDesktopSnapshot {
            let cursor = bound_desktop().and_then(|desktop| physical_cursor(&desktop));
            let monitors = monitor_rects().unwrap_or_default();
            let refresh_hz =
                crate::desktop_stream::WindowsCaptureHost::query_display_refresh_hz_for_rects(
                    &monitors,
                );
            AgentDesktopSnapshot {
                interactive: self.input.interactive() && cursor.is_ok(),
                monitors,
                cursor: cursor.unwrap_or_default(),
                refresh_hz,
            }
        }

        fn start_stream(
            &self,
            req: AgentStreamStartRequest,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>
        {
            let codec = req.settings.codec;
            self.start_offered_stream(req, vec![codec], tokio::sync::watch::channel(None).1)
        }

        fn start_offered_stream(
            &self,
            req: AgentStreamStartRequest,
            candidates: Vec<super::Codec>,
            observations: tokio::sync::watch::Receiver<Option<super::StreamObservation>>,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>
        {
            Box::pin(async move {
                let initial_settings = req.settings;
                let backend = self.media.backend();
                let factory = |local: bool| {
                    let backend = Arc::clone(&backend);
                    move |capture: &DesktopCapture, parameters| {
                        if local {
                            backend.open_same_adapter_encoder(capture, parameters)
                        } else {
                            backend.open_encoder(capture, parameters)
                        }
                    }
                };
                let desktop_policy = self.desktop_policy;
                let stream_cancel = req.cancel.child_token();
                let stop_on_abort = stream_cancel.clone().drop_guard();

                let SpawnedCapturePipeline {
                    ready,
                    mut frames,
                    mut controls,
                    active_monitor,
                    worker_done,
                } = spawn_offered_pipeline(
                    factory(false),
                    Some(factory(true)),
                    candidates
                        .into_iter()
                        .map(|codec| {
                            crate::desktop_stream::VideoProfile::from(
                                crate::desktop_stream::StreamSettings {
                                    codec,
                                    ..initial_settings
                                },
                            )
                        })
                        .collect(),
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
                        telemetry: CaptureTelemetry::Observed(observations, req.telemetry_rx),
                        session_lease: None,
                    },
                )?;

                let ((topology, capture, _profile), worker_done) =
                    await_capture_ready(&stream_cancel, ready, worker_done).await?;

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
                let forward_queue = input_queue.clone();
                let worker_holds = Arc::clone(&self.stream_holds);
                let input_events = events.clone();
                let stream_id = req.stream_id;
                let marker = self.input_marker;
                let input_thread = match thread::Builder::new()
                    .name("miocube-agent-stream-input".to_owned())
                    .spawn(move || {
                        let mut last_status = None;
                        let mut desktop: Option<String> = None;
                        let mut release_pending = false;
                        let mut injector = StreamInjector::default();
                        let mut cmd = StreamInputCmd::Poll;
                        loop {
                            if !matches!(cmd, StreamInputCmd::Apply(generation, _) if generation < worker_input_fence.load(Ordering::Acquire)) {
                                let mut name = None;
                                let mut operation = "bind stream input desktop";
                                let result = (|| {
                                    let current = bind_input_desktop()?;
                                    let changed = desktop.as_deref().is_some_and(|old| old != current);
                                    desktop = Some(current.clone());
                                    name = Some(current.clone());
                                    let mut holds = worker_holds.lock().unwrap();
                                    if changed || release_pending || matches!(cmd, StreamInputCmd::Release | StreamInputCmd::Shutdown) {
                                        operation = "release stream input";
                                        let cancel = injector.release();
                                        holds.release_all(|input| {
                                            ensure_active_desktop(&current)?;
                                            inject_event(marker, input)
                                        })?;
                                        cancel?;
                                        release_pending = false;
                                        worker_input_queue.0.lock().unwrap().commit();
                                    }
                                    if changed {
                                        return Err(desktop_changed());
                                    }
                                    injector.refresh(active_monitor.get())?;
                                    if let StreamInputCmd::Apply(generation, ref event) = cmd {
                                        if generation != worker_input_fence.load(Ordering::Acquire) {
                                            return Ok(());
                                        }
                                        operation = "apply stream input";
                                        if matches!(event, ViewerEvent::Key { .. } | ViewerEvent::Button { .. } | ViewerEvent::ReleaseInput) {
                                            let display_generation = active_monitor.press_generation();
                                            stream_input(&current, marker, event.clone(), None, &mut holds, &mut injector, |input| {
                                                let target = display_generation.ok_or_else(|| io::Error::other("no active display for press"))?;
                                                active_monitor.dispatch_press(target, || {
                                                    if generation != worker_input_fence.load(Ordering::Acquire) {
                                                        return Err(io::Error::other("stream input revoked"));
                                                    }
                                                    ensure_active_desktop(&current)?;
                                                    inject_event(marker, input)
                                                })
                                            })?;
                                        } else {
                                            active_monitor.dispatch(event.clone(), |event, target| {
                                                stream_input(&current, marker, event, target, &mut holds, &mut injector,
                                                    |_| Err(io::Error::other("invalid stream press")))
                                            })?;
                                        }
                                    }
                                    Ok(())
                                })();
                                if result.is_err() {
                                    let _ = injector.release();
                                    // Never replay a queued press/click across
                                    // a switch. Retry only ups that we own.
                                    let (lock, _) = &*worker_input_queue;
                                    let mut queue = lock.lock().unwrap();
                                    worker_input_fence.fetch_add(1, Ordering::AcqRel);
                                    queue.inputs.clear();
                                    release_pending = true;
                                }
                                input_status(
                                    &input_events, &mut last_status, Some(stream_id), name,
                                    result.map_err(|error| InputFailure::new(operation, error)),
                                );
                            }
                            if matches!(cmd, StreamInputCmd::Shutdown) { break; }
                            let refresh = {
                                let holds = worker_holds.lock().unwrap();
                                release_pending || injector.needs_refresh()
                                    || !holds.held.keys.is_empty() || !holds.held.buttons.is_empty()
                            };
                            cmd = next_stream_input(&worker_input_queue, refresh);
                        }
                    })
                {
                    Ok(handle) => handle,
                    Err(err) => {
                        stream_cancel.cancel();
                        audio_worker.cancel_now();
                        audio_worker.stop_async().await;
                        wait_for_capture_retirement(worker_done).await?;
                        return Err(err);
                    }
                };

                events.send_stream_ready(req.stream_id, capture, topology);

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
                                    HostControlItem::Telemetry { encode_us } => {
                                        let _ = forward_events
                                            .send_stream_host_telemetry(stream_id, encode_us);
                                    }
                                }
                            }
                            frame_item = frames.recv() => {
                                let Some(frame_item) = frame_item else {
                                    break;
                                };
                                match frame_item {
                                    Ok(HostStreamItem::Frame(frame)) => {
                                        let _ = forward_events.send_owned_video(
                                            stream_id,
                                            frame,
                                            false,
                                            reconfigure_epoch,
                                        );
                                    }
                                    Ok(HostStreamItem::Reconfigured {
                                        capture,
                                        first_frame,
                                        topology,
                                        on_epoch_switch,
                                    }) => {
                                        reconfigure_epoch = reconfigure_epoch.saturating_add(1);
                                        forward_queue.0.lock().unwrap().begin_switch(reconfigure_epoch, on_epoch_switch);
                                        if !forward_events.send_stream_reconfigured(
                                            stream_id,
                                            reconfigure_epoch,
                                            capture,
                                            topology,
                                        ) {
                                            break;
                                        }
                                        let _ = forward_events.send_owned_video(
                                            stream_id,
                                            first_frame,
                                            true,
                                            reconfigure_epoch,
                                        );
                                    }
                                    Err(_) => break, // The session monitors worker_done.
                                }
                            }
                        }
                    }
                });

                Ok(Box::new(WindowsAgentStreamHandle {
                    cancel: stop_on_abort.disarm(),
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
            let route_cancel = self.replace_route_cancel(generation);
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
            let route_cancel = self.replace_route_cancel(generation);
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
            self.cancel_route_waiter(generation);
            self.input.resume_local(generation);
        }

        fn place(&self, point: Point) -> io::Result<Point> {
            let desktop = bound_desktop()?;
            let bounds = Rect::bounds(&monitor_rects()?)
                .ok_or_else(|| io::Error::other("no desktop monitor"))?;
            ensure_active_desktop(&desktop)?;
            inject_desktop_point(self.input_marker, point, bounds)?;
            physical_cursor(&desktop)
        }

        fn inject(&self, input: Input) -> io::Result<Option<Point>> {
            let desktop = bound_desktop()?;
            self.desktop_holds.lock().unwrap().apply(input, |event| {
                ensure_active_desktop(&desktop)?;
                inject_event(self.input_marker, event)
            })?;
            if matches!(input, Input::Motion(_)) {
                physical_cursor(&desktop).map(Some)
            } else {
                Ok(None)
            }
        }

        fn release(&self, input: Input) -> io::Result<()> {
            let desktop = bind_input_desktop()?;
            self.desktop_holds.lock().unwrap().apply(input, |event| {
                ensure_active_desktop(&desktop)?;
                inject_event(self.input_marker, event)
            })
        }

        fn release_all_inputs(&self) -> io::Result<()> {
            self.desktop_holds.lock().unwrap().release_all(|event| {
                let desktop = bind_input_desktop()?;
                ensure_active_desktop(&desktop)?;
                inject_event(self.input_marker, event)
            })
        }

        fn input_desktop(&self) -> io::Result<Option<String>> {
            bind_input_desktop().map(Some)
        }

        fn reconcile_inputs(&self) -> io::Result<()> {
            let desktop = self.release_all_inputs();
            let stream = self.stream_holds.lock().unwrap().release_all(|event| {
                let desktop = bind_input_desktop()?;
                ensure_active_desktop(&desktop)?;
                inject_event(self.input_marker, event)
            });
            desktop.and(stream)
        }

        fn held_input(&self) -> HeldInput {
            let mut merged = self.desktop_holds.lock().unwrap().held.clone();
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
            let desktop_holds = Arc::clone(&self.desktop_holds);
            tokio::spawn(async move {
                let mut last_held: Option<HeldInput> = None;
                let mut previous_drag = None;
                let sync_held =
                    |events: &AgentDesktopEvents,
                     input: &WindowsInput,
                     desktop_holds: &Mutex<InputJournal>,
                     last_held: &mut Option<HeldInput>| {
                        let mut merged = desktop_holds.lock().unwrap().held.clone();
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
                                    if previous_drag.replace(left_held) != Some(left_held) {
                                        sync_held(&events, &input, &desktop_holds, &mut last_held);
                                    }
                                    if !events.send_captured_motion(cursor, delta, left_held) {
                                        cancel.cancel();
                                        break;
                                    }
                                }
                                Capture::Event {
                                    generation, input: captured_input, ..
                                } => {
                                    sync_held(&events, &input, &desktop_holds, &mut last_held);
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
        use crate::desktop_stream::MouseButton;

        #[test]
        fn commit_waits_for_cleanup_and_never_promotes_a_superseded_target() {
            let queue = Arc::new((Mutex::new(StreamInputQueue::default()), Condvar::new()));
            let target = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let candidate = |id| {
                let target = target.clone();
                Some(Box::new(move || target.store(id, Ordering::Release))
                    as Box<dyn FnOnce() + Send + Sync>)
            };
            let cleanup = || {
                assert!(matches!(
                    next_stream_input(&queue, false),
                    StreamInputCmd::Release
                ));
                queue.0.lock().unwrap().commit();
            };
            let pointer = ViewerEvent::Pointer { x: 1, y: 2 };
            let button = ViewerEvent::Button {
                button: MouseButton::Left,
                down: true,
            };
            {
                let mut q = queue.0.lock().unwrap();
                q.begin_switch(2, candidate(2));
                assert!(q.enqueue(1, pointer.clone()));
                assert!(q.enqueue(1, button.clone()));
                q.release(None);
                assert!(q.inputs.is_empty());
            }
            cleanup();
            assert_eq!(target.load(Ordering::Acquire), 0);
            {
                let mut q = queue.0.lock().unwrap();
                q.begin_switch(3, candidate(3));
                q.release(Some(2));
            }
            cleanup();
            assert_eq!(target.load(Ordering::Acquire), 0);
            {
                let mut q = queue.0.lock().unwrap();
                q.release(Some(3));
                q.commit();
                assert_eq!(target.load(Ordering::Acquire), 0);
                assert!(q.enqueue(4, pointer.clone()));
                assert!(q.enqueue(4, button.clone()));
            }
            cleanup();
            assert_eq!(target.load(Ordering::Acquire), 3);
            assert!(
                matches!(next_stream_input(&queue, false),StreamInputCmd::Apply(4,event) if event==pointer)
            );
            assert!(
                matches!(next_stream_input(&queue, false),StreamInputCmd::Apply(4,event) if event==button)
            );
        }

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
            assert!(matches!(
                next_stream_input(&queue, false),
                StreamInputCmd::Release
            ));
            assert!(matches!(
                next_stream_input(&queue, false),
                StreamInputCmd::Shutdown
            ));
        }
    }
}

#[cfg(windows)]
pub use windows_backend::WindowsAgentBackend;

#[cfg(test)]
mod capture_exit_tests {
    use super::*;
    use tokio::{io::DuplexStream, sync::oneshot};

    struct CaptureHandle {
        done: Option<oneshot::Receiver<io::Result<()>>>,
        released: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    impl AgentStreamHandle for CaptureHandle {
        fn apply_viewer_event(&mut self, _: ViewerEvent) -> io::Result<()> {
            Ok(())
        }

        fn release_inputs(&mut self, _: Option<u64>) -> io::Result<()> {
            self.released.store(true, Ordering::Release);
            Ok(())
        }

        fn wait_for_capture_exit(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(wait_for_capture_worker(&mut self.done))
        }

        fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> {
            Box::pin(async move {
                self.stopped.store(true, Ordering::Release);
                Ok(())
            })
        }
    }

    struct CaptureBackend(Mutex<Option<CaptureHandle>>);

    impl AgentBackend for CaptureBackend {
        fn snapshot(&self) -> AgentDesktopSnapshot {
            AgentDesktopSnapshot {
                interactive: true,
                monitors: vec![],
                cursor: Point::default(),
                refresh_hz: vec![],
            }
        }

        fn start_stream(
            &self,
            req: AgentStreamStartRequest,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>
        {
            Box::pin(async move {
                let handle = self.0.lock().unwrap().take().expect("single capture");
                AgentDesktopEvents::new(req.egress).send_stream_ready(
                    req.stream_id,
                    VerifiedCapture::fixture(req.settings.codec, 1280, 720, Some("test-encoder")),
                    DisplayTopology::default(),
                );
                Ok(Box::new(handle) as Box<dyn AgentStreamHandle>)
            })
        }

        fn set_capture(&self, _: bool) {}
        fn route(&self, _: u64, _: bool, _: AgentDesktopEvents) -> bool {
            false
        }
        fn receive_route(&self, _: u64, _: AgentDesktopEvents) -> bool {
            false
        }
        fn resume_local(&self, _: u64) {}
        fn place(&self, point: Point) -> io::Result<Point> {
            Ok(point)
        }
        fn inject(&self, _: Input) -> io::Result<Option<Point>> {
            Ok(None)
        }
        fn release(&self, _: Input) -> io::Result<()> {
            Ok(())
        }
        fn release_all_inputs(&self) -> io::Result<()> {
            Ok(())
        }
        fn held_input(&self) -> HeldInput {
            HeldInput::default()
        }
        fn start_desktop_input_forwarding(&self, _: AgentDesktopEvents, _: CancellationToken) {}
    }

    async fn read_control_matching(
        service: &mut DuplexStream,
        reader: &mut FrameReader,
        matches: impl Fn(&ControlMessage) -> bool,
    ) -> ControlMessage {
        timeout(Duration::from_secs(2), async {
            loop {
                if let IpcFrame::Control(msg) = reader.read_frame(service).await.unwrap()
                    && matches(&msg)
                {
                    return msg;
                }
            }
        })
        .await
        .expect("expected Agent control")
    }

    #[tokio::test]
    async fn online_capture_exit_notifies_service_and_tears_down_only_the_stream() {
        for (result, expected) in [
            (Some(Ok(())), "desktop capture worker exited unexpectedly"),
            (
                Some(Err(io::Error::other("secure desktop capture lost"))),
                "secure desktop capture lost",
            ),
            (None, "desktop capture worker panicked"),
        ] {
            let (done_tx, done_rx) = oneshot::channel();
            let released = Arc::new(AtomicBool::new(false));
            let stopped = Arc::new(AtomicBool::new(false));
            let backend = Arc::new(CaptureBackend(Mutex::new(Some(CaptureHandle {
                done: Some(done_rx),
                released: released.clone(),
                stopped: stopped.clone(),
            }))));
            let (mut service, agent) = tokio::io::duplex(16 * 1024);
            let cancel = CancellationToken::new();
            let task = tokio::spawn(run_agent_bridge_session(
                agent,
                AgentBridgeConfig {
                    session_id: 1,
                    pid: 42,
                },
                backend,
                None,
                cancel.clone(),
            ));

            let mut reader = FrameReader::new();
            read_control_matching(&mut service, &mut reader, |msg| {
                matches!(msg, ControlMessage::Hello { .. })
            })
            .await;
            write_control_with_timeout(
                &mut service,
                &ControlMessage::Welcome {
                    service_name: "MioCubeHostTest".to_owned(),
                    service_pid: 1,
                    active_console_session: Some(1),
                    protocol_version: IPC_VERSION,
                },
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            write_control_with_timeout(
                &mut service,
                &ControlMessage::StreamStart {
                    stream_id: 7,
                    settings: StreamSettings::default(),
                    host_mute_enabled: true,
                },
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            read_control_matching(&mut service, &mut reader, |msg| {
                matches!(msg, ControlMessage::StreamReady { stream_id: 7, .. })
            })
            .await;
            write_control_with_timeout(
                &mut service,
                &ControlMessage::Ping { seq: 1 },
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            read_control_matching(&mut service, &mut reader, |msg| {
                matches!(msg, ControlMessage::Pong { seq: 1 })
            })
            .await;

            if let Some(result) = result {
                done_tx.send(result).unwrap();
            } else {
                drop(done_tx);
            }
            let failure = read_control_matching(&mut service, &mut reader, |msg| {
                matches!(msg, ControlMessage::StreamFailed { .. })
            })
            .await;
            assert!(
                matches!(failure, ControlMessage::StreamFailed { stream_id: 7, message } if message == expected)
            );
            write_control_with_timeout(
                &mut service,
                &ControlMessage::Ping { seq: 2 },
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            read_control_matching(&mut service, &mut reader, |msg| {
                matches!(msg, ControlMessage::Pong { seq: 2 })
            })
            .await;
            assert!(released.load(Ordering::Acquire));
            assert!(stopped.load(Ordering::Acquire));

            cancel.cancel();
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
}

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

        let frame = egress_rx
            .recv()
            .await
            .expect("DesktopInputFocusEnded frame");
        assert!(matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputFocusEnded {
                generation: 10,
                reason: DesktopInputEndReason::InputQueueFull,
            })
        ));
    }
}

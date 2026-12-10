//! Persistent-authorization, four-channel low-latency desktop stream over the
//! admitted member QUIC connection.
//!
//! Channels:
//! 1. Control stream (`MemberService::DesktopStream`, QUIC priority 2): versioned
//!    handshake, `Presented`, `RequestKeyframe`, `MediaReset`, `AudioReset`,
//!    `AudioState`, reliable discrete inputs, `PointerFallback`, `ReleaseInput`,
//!    `KeepAlive`, `Error`.
//! 2. Pointer-motion `DATAGRAM` (`b"DS"`): 18-byte binary packets with monotonic
//!    `motion_seq`, stale drop, active `session_id` + `input_ready` gate, and
//!    automatic control-stream fallback.
//! 3. Resettable audio stream (`MemberService::DesktopStreamAudio`, QUIC
//!    priority 1): host-opened per `audio_epoch` stream carrying 16-byte header
//!    + framed Opus packets / silence heartbeats; reset on send backlog (`150 ms`)
//!    independently from video `media_epoch`.
//! 4. Resettable video media stream (`MemberService::DesktopStreamMedia`, QUIC
//!    priority 0): host-opened per `media_epoch` stream carrying 26-byte header
//!    + framed access units; reset on send backlog (`~200 ms`) or keyframe
//!    request while keeping the control and audio streams alive.
pub use miocube_types::desktop_stream::ViewerEvent;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant as IssueTime},
};

use bytes::Bytes;
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{MemberConnection, MemberStreamLease, ReadError, WriteError},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Notify, mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    data_stream::{DataReader, DataStream, DataWriter},
    desktop_stream_wire::{
        self as wire, ClientHello, HostControl, HostHandshake, HostReady, MEDIA_RESET_BACKLOG,
        MEDIA_RESET_KEYFRAME, MEDIA_RESET_SETTINGS, MEDIA_RESET_STOPPED, MediaHeader,
        POINTER_DATAGRAM_BYTES, ViewerControl,
    },
    native_client::{ClientError, NativeClient},
    native_member_services::{MemberService, ServiceDatagramSender, ServiceTransport},
    native_services::NativeServices,
    path_selection::MemberPathKind,
    service_policy::{Service, ServiceAccess, ServiceAction, ServiceRule},
};

pub use crate::desktop_stream_wire::{
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_SILENCE_HEARTBEAT, AUDIO_RESET_BACKLOG,
    AUDIO_RESET_DEVICE_CHANGED, AUDIO_RESET_DISABLED, AUDIO_RESET_STOPPED, AudioFrame,
    AudioHostState, AudioResetReason, AudioStreamHeader, Codec, CtrlAltDelOutcome,
    DisplayDescriptor, DisplayTopology, EncodeResolutionCap, EncoderBackend, Frame,
    HostDisplayMode, KeyframeReason, MAX_AUDIO_FRAME_BYTES, MaxBitrate, MediaResetReason,
    MouseButton, PROTOCOL_VERSION, PointerDatagram, StreamIssue, StreamSettings, TargetFps,
    encode_dimensions_for_cap,
};

pub mod audio_engine;
pub mod audio_session;
pub use audio_session::{
    AudioSendOutcome, AudioStreamReceiver, AudioStreamSender, AudioTelemetryBridge,
    DEFAULT_AUDIO_BACKLOG_BUDGET, ViewerAudioEvent,
};
pub mod cursor_sync;
pub use cursor_sync::CursorUpdate;
pub mod display_routing;
pub mod immersive_keys;
pub mod rate_control;
pub use rate_control::{
    CongestionRateController, RateAction, TransportSample, effective_ceiling_kbps,
    tight_vbv_buffer_bits,
};

pub mod viewer_overlay;
pub mod viewer_prefs;
pub use viewer_overlay::{
    ButtonTone, OverlayAction, OverlayButton, OverlayDisplay, OverlayHit, OverlayLabel,
    OverlayLayout, OverlayState, PixelRect, PresentParams, apply_overlay_hit,
    format_overlay_telemetry, letterbox_rect, normalize_video_point, overlay_hit_patch,
    present_params, source_crop_rect,
};
pub use viewer_prefs::{
    AUDIO_VOLUME_STEPS, VIEWER_PREFS_FILE_NAME, ViewerPrefs, ViewerPrefsPatch, ViewerPrefsStore,
    clamp_audio_volume_percent,
};

mod playback_status;
#[cfg(test)]
mod presentation;
#[cfg(test)]
mod session_tests;
mod viewer_input;
pub use playback_status::{PlaybackSnapshot, PlaybackStatus};
pub(crate) use viewer_input::HeldControls;
#[cfg(windows)]
mod windows_audio_host;
#[cfg(windows)]
mod windows_audio_player;
#[cfg(windows)]
mod windows_capture_host;
#[cfg(windows)]
mod windows_control;
#[cfg(windows)]
mod windows_evidence;
#[cfg(windows)]
mod windows_media;
#[cfg(windows)]
mod windows_player;
#[cfg(windows)]
pub mod windows_view;
#[cfg(windows)]
pub use windows_audio_host::recover_host_audio_mute;
#[cfg(windows)]
pub(crate) use windows_audio_host::{AudioHostSink, HostAudioWorker, start_host_audio_with_sink};
#[cfg(not(windows))]
pub fn recover_host_audio_mute(_directory: &std::path::Path) -> io::Result<bool> {
    Ok(false)
}
#[cfg(windows)]
pub(crate) use windows_capture_host::{
    CapturePipelineInputs, CaptureTelemetry, SpawnedCapturePipeline, spawn_capture_pipeline,
};
#[cfg(windows)]
pub use windows_capture_host::{
    StandaloneSasDispatcher, WindowsCaptureHost, WindowsVideoEncoder, recover_display_modes,
};
#[cfg(windows)]
pub use windows_control::WindowsInputSession;
#[cfg(windows)]
pub use windows_media::{CaptureHostOptions, WindowsMedia};
#[cfg(windows)]
pub use windows_player::{
    DecodedPicture, PresentedPicture, ViewerCommand, WindowsVideoDecoder, WindowsVideoPresenter,
    WindowsZeroCopyDecoder, play_windows_view,
};

const CLOSE_BUDGET: Duration = Duration::from_secs(5);
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_BACKLOG_BUDGET: Duration = Duration::from_millis(200);
const CONTROL_IDLE: Duration = Duration::from_secs(6);
const VIDEO_IDLE: Duration = Duration::from_secs(6);
const CONTROL_HEARTBEAT: Duration = Duration::from_millis(1000);
const DEFAULT_DESKTOP_SIZE: (u32, u32) = (1920, 1080);

const STOP_DENIED: u32 = 2;
const STOP_BUSY: u32 = 3;
const STOP_HOST_ERROR: u32 = 4;
const STOP_RESTART: u32 = 5;
const STOP_HARDWARE: u32 = 6;
const STOP_INVALID_MEDIA: u32 = 7;
const STOP_NO_DISPLAY: u32 = 8;

pub fn stream_issue_from_error(error: &ClientError) -> StreamIssue {
    error
        .downcast_ref::<RemoteIssue>()
        .map(|issue| issue.0)
        .or_else(|| {
            error
                .downcast_ref::<RemoteIssueOwned>()
                .map(|issue| issue.0)
        })
        .or_else(|| error.downcast_ref::<io::Error>().map(stream_issue_from_io))
        .unwrap_or(if error.is::<tokio::time::error::Elapsed>() {
            StreamIssue::Interrupted
        } else {
            StreamIssue::Connection
        })
}

fn stream_issue_from_io(error: &io::Error) -> StreamIssue {
    if let Some(issue) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<RemoteIssue>())
    {
        return issue.0;
    }
    if let Some(issue) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<RemoteIssueOwned>())
    {
        return issue.0;
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => StreamIssue::Denied,
        io::ErrorKind::WouldBlock => StreamIssue::Busy,
        io::ErrorKind::InvalidData => StreamIssue::InvalidMedia,
        io::ErrorKind::Unsupported => StreamIssue::Hardware,
        io::ErrorKind::NotFound => StreamIssue::NoDisplay,
        io::ErrorKind::TimedOut
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::Interrupted
        | io::ErrorKind::NotConnected => StreamIssue::Interrupted,
        _ => StreamIssue::Connection,
    }
}

#[derive(Debug)]
struct RemoteIssue(StreamIssue, &'static str);
impl std::fmt::Display for RemoteIssue {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.1)
    }
}
impl std::error::Error for RemoteIssue {}

#[derive(Debug)]
struct RemoteIssueOwned(StreamIssue, String);
impl std::fmt::Display for RemoteIssueOwned {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.1)
    }
}
impl std::error::Error for RemoteIssueOwned {}

fn issue_to_io(issue: StreamIssue, detail: String) -> io::Error {
    let kind = match issue {
        StreamIssue::Denied => io::ErrorKind::PermissionDenied,
        StreamIssue::Busy => io::ErrorKind::WouldBlock,
        StreamIssue::Hardware => io::ErrorKind::Unsupported,
        StreamIssue::NoDisplay => io::ErrorKind::NotFound,
        StreamIssue::InvalidMedia => io::ErrorKind::InvalidData,
        StreamIssue::Interrupted => io::ErrorKind::TimedOut,
        StreamIssue::HostFailed | StreamIssue::Connection | StreamIssue::Window => {
            io::ErrorKind::Other
        }
    };
    io::Error::new(kind, RemoteIssueOwned(issue, detail))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ViewerPhase {
    #[default]
    Closed,
    Connecting,
    WaitingForKeyframe,
    Live,
    Reconnecting,
    Switching,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CtrlAltDelFeedback {
    pub outcome: CtrlAltDelOutcome,
    pub detail: Option<String>,
    pub at: IssueTime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewerStatus {
    pub phase: ViewerPhase,
    pub codec: Option<Codec>,
    pub encoder: Option<Codec>,
    pub encoder_backend: Option<EncoderBackend>,
    pub decoder: Option<Codec>,
    pub fps: usize,
    pub kbps: usize,
    pub decode_present_ms: Option<u64>,
    pub route: Option<MemberPathKind>,
    pub rtt_ms: Option<u64>,
    pub last_issue: Option<StreamIssue>,
    pub last_issue_at: Option<IssueTime>,
    /// Host displays advertised by the connected session (empty when not connected).
    pub displays: DisplayTopology,
    /// Media-stream resets caused by `SendBacklog` or `KeyframeRequested`
    /// received in the current session (each one drops frames until the next IDR).
    pub media_resets: u64,
    /// Host audio capability / live state reported via `HostReady` / `HostControl::AudioState`.
    pub audio_state: AudioHostState,
    /// Rolling 1-second received audio payload bitrate (kbps).
    pub audio_bitrate_kbps: u32,
    /// Estimated audio jitter buffer jitter in milliseconds.
    pub audio_jitter_ms: u32,
    /// Real current audio playback jitter-buffer fill in milliseconds.
    pub audio_buffer_ms: u16,
    /// Cumulative decoded non-silent 20 ms PCM frames rendered on the viewer.
    pub audio_non_silent_frames: u64,
    /// Local viewer audio playback degradation reason, strictly independent of
    /// remote host `audio_state` so video and input stay uninterrupted.
    pub audio_playback_error: Option<String>,
    /// Cumulative audio jitter buffer underrun frame count.
    pub audio_underruns: u64,
    /// Cumulative independent audio stream epoch resets.
    pub audio_resets: u64,
    /// Whether the host currently has its local speaker muted.
    pub host_muted: bool,
    /// Viewer local audio enabled preference.
    pub audio_enabled: bool,
    /// Viewer local playback volume clamped to `{25, 50, 75, 100}`.
    pub audio_volume_percent: u8,
    /// Latest non-fatal host response to a viewer `SendCtrlAltDel` request.
    pub ctrl_alt_del_feedback: Option<CtrlAltDelFeedback>,
}

impl Default for ViewerStatus {
    fn default() -> Self {
        Self {
            phase: ViewerPhase::default(),
            codec: None,
            encoder: None,
            encoder_backend: None,
            decoder: None,
            fps: 0,
            kbps: 0,
            decode_present_ms: None,
            route: None,
            rtt_ms: None,
            last_issue: None,
            last_issue_at: None,
            displays: DisplayTopology::default(),
            media_resets: 0,
            audio_state: AudioHostState::Unavailable,
            audio_bitrate_kbps: 0,
            audio_jitter_ms: 0,
            audio_buffer_ms: 0,
            audio_non_silent_frames: 0,
            audio_playback_error: None,
            audio_underruns: 0,
            audio_resets: 0,
            host_muted: false,
            audio_enabled: true,
            audio_volume_percent: 100,
            ctrl_alt_del_feedback: None,
        }
    }
}

impl ViewerStatus {
    pub fn encoder_name(&self) -> Option<&'static str> {
        Some(self.encoder_backend?.implementation_name(self.encoder?))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopStreamStatus {
    /// Persisted host master toggle (`Service::DesktopStream` declaration).
    pub enabled: bool,
    /// Whether the local capture provider is actively attached and accepting peers.
    pub host_ready: bool,
    /// Persisted per-member allowlist (preserved even while master toggle is OFF).
    pub allowed: BTreeSet<VerifyingKey>,
    pub viewer: Option<VerifyingKey>,
    pub encoder: Option<Codec>,
    pub encoder_backend: Option<EncoderBackend>,
    pub route: Option<MemberPathKind>,
    /// Active host audio capture state while a viewer session is running.
    pub audio_state: Option<AudioHostState>,
    /// Whether MioCube currently has the host's default speaker muted.
    pub host_muted: bool,
    pub last_issue: Option<StreamIssue>,
    pub last_issue_at: Option<IssueTime>,
}

impl DesktopStreamStatus {
    pub fn encoder_name(&self) -> Option<&'static str> {
        Some(self.encoder_backend?.implementation_name(self.encoder?))
    }
}

fn remote_stream_error(error: io::Error) -> io::Error {
    let Some(cause) = error.get_ref() else {
        return error;
    };
    let code = match cause.downcast_ref::<ReadError>() {
        Some(ReadError::Reset(code)) => Some(*code),
        _ => match cause.downcast_ref::<WriteError>() {
            Some(WriteError::Stopped(code)) => Some(*code),
            _ => None,
        },
    };
    match code.and_then(|code| u32::try_from(code.into_inner()).ok()) {
        Some(STOP_DENIED) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            RemoteIssue(
                StreamIssue::Denied,
                "desktop sharing is not available to this viewer",
            ),
        ),
        Some(STOP_BUSY) => io::Error::new(
            io::ErrorKind::WouldBlock,
            RemoteIssue(
                StreamIssue::Busy,
                "desktop sharing already has an active viewer",
            ),
        ),
        Some(STOP_HOST_ERROR) => io::Error::other(RemoteIssue(
            StreamIssue::HostFailed,
            "Windows desktop sharing stopped at the host; see the host diagnostics",
        )),
        Some(STOP_HARDWARE) => io::Error::new(
            io::ErrorKind::Unsupported,
            RemoteIssue(
                StreamIssue::Hardware,
                "the controlled device cannot open the requested hardware encoder",
            ),
        ),
        Some(STOP_INVALID_MEDIA) => io::Error::new(
            io::ErrorKind::InvalidData,
            RemoteIssue(
                StreamIssue::InvalidMedia,
                "desktop stream did not produce the requested codec's initial keyframe with headers",
            ),
        ),
        Some(STOP_NO_DISPLAY) => io::Error::new(
            io::ErrorKind::NotFound,
            RemoteIssue(StreamIssue::NoDisplay, "被控端当前没有可用的活动显示器"),
        ),
        Some(STOP_RESTART) => io::Error::new(
            io::ErrorKind::TimedOut,
            "desktop stream expired; a fresh keyframe is required",
        ),
        _ => error,
    }
}

#[cfg(any(windows, test))]
fn retry_open(error: &ClientError) -> bool {
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(interrupted)
        || error
            .downcast_ref::<WriteError>()
            .is_some_and(|error| matches!(error, WriteError::ConnectionLost(_)))
}

#[cfg(any(windows, test))]
fn interrupted(error: &io::Error) -> bool {
    let cause = error.get_ref();
    if cause.is_some_and(|cause| cause.is::<RemoteIssue>() || cause.is::<RemoteIssueOwned>()) {
        return false;
    }
    if let Some(inner) = cause.and_then(|cause| cause.downcast_ref::<io::Error>()) {
        return interrupted(inner);
    }
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::Other
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
    )
}

#[derive(Debug, Eq, PartialEq)]
pub enum ViewerMediaEvent {
    Frame {
        media_epoch: u64,
        frame: Frame,
    },
    EpochReset {
        media_epoch: u64,
        reason: Option<MediaResetReason>,
        codec: Codec,
        backend: EncoderBackend,
        width: u32,
        height: u32,
    },
    SequenceGap {
        media_epoch: u64,
        expected: u64,
        got: u64,
    },
    /// Host display topology, active display or host display-mode notice changed.
    DisplaysUpdated {
        displays: Vec<DisplayDescriptor>,
        active_display_id: Option<u32>,
        mode_notice: Option<String>,
    },
    /// Host pointer visibility and, when it changed, the hardware pointer shape.
    Cursor(CursorUpdate),
    /// Non-fatal result of a viewer `SendCtrlAltDel` request.
    CtrlAltDelResult {
        outcome: CtrlAltDelOutcome,
        detail: Option<String>,
    },
}

/// Host-side handler for remote `Ctrl+Alt+Del` (Windows Secure Attention Sequence) requests.
pub trait SasDispatcher: Send + Sync {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>);
}

struct HostSasAdapter(Arc<dyn DesktopStreamHost>);

impl SasDispatcher for HostSasAdapter {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        self.0.send_ctrl_alt_del()
    }
}

pub trait DesktopStreamHost: Send + Sync {
    fn serve(
        &self,
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>;

    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        (
            CtrlAltDelOutcome::Unavailable,
            Some("当前被控端不支持远程发送 Ctrl+Alt+Del".into()),
        )
    }
}

struct MotionFenceState {
    peer_bytes: [u8; 32],
    session_id: u64,
    current_epoch: u64,
    first_frame_sent: bool,
    input_ready: bool,
    last_motion_seq: u32,
    motion_tx: mpsc::Sender<(u16, u16)>,
}

struct MotionFence {
    inner: Mutex<MotionFenceState>,
}

#[inline]
fn is_motion_seq_newer(seq: u32, last: u32) -> bool {
    if last == 0 {
        return seq != 0;
    }
    // Viewer pointer sequence wraps u32::MAX -> 1 (skipping 0); advance by 1
    // across the skipped 0 slot when computing RFC-1982 half-space distance.
    let delta = if seq < last {
        seq.wrapping_sub(last).wrapping_sub(1)
    } else {
        seq.wrapping_sub(last)
    };
    delta > 0 && delta < (1u32 << 31)
}

impl MotionFence {
    fn new(peer_bytes: [u8; 32], session_id: u64, motion_tx: mpsc::Sender<(u16, u16)>) -> Self {
        Self {
            inner: Mutex::new(MotionFenceState {
                peer_bytes,
                session_id,
                current_epoch: 1,
                first_frame_sent: false,
                input_ready: false,
                last_motion_seq: 0,
                motion_tx,
            }),
        }
    }

    fn on_datagram(&self, peer_bytes: [u8; 32], packet: PointerDatagram) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.peer_bytes != peer_bytes
            || state.session_id != packet.session_id
            || !state.input_ready
            || packet.motion_seq == 0
            || !is_motion_seq_newer(packet.motion_seq, state.last_motion_seq)
        {
            return false;
        }
        state.last_motion_seq = packet.motion_seq;
        let _ = state.motion_tx.try_send((packet.x, packet.y));
        true
    }

    fn mark_first_frame_sent(&self, epoch: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.current_epoch == epoch {
            state.first_frame_sent = true;
        }
    }

    fn mark_presented(&self, epoch: u64) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.current_epoch == epoch && state.first_frame_sent {
            state.input_ready = true;
            true
        } else {
            false
        }
    }

    fn begin_reset(&self, new_epoch: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.current_epoch = new_epoch;
        state.first_frame_sent = false;
        state.input_ready = false;
    }

    fn is_input_ready(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_ready
    }
}

/// Non-blocking signal shared between the capture/encode producer and
/// `HostSession`'s media loop to trigger an immediate backlog media reset
/// without ever stalling desktop capture.
#[derive(Clone, Default)]
pub struct BacklogSignal {
    pending: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl BacklogSignal {
    pub fn signal(&self) {
        self.pending.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }

    pub async fn notified(&self) {
        if self.pending.load(Ordering::Acquire) {
            return;
        }
        self.notify.notified().await;
    }
}

/// Live QUIC transport telemetry snapshotter for host-side congestion control.
pub struct ConnectionTelemetry {
    connection: MemberConnection,
    last_path_id: Option<u32>,
    last_lost_packets: u64,
    last_congestion_events: u64,
    initialized: bool,
}

impl ConnectionTelemetry {
    fn new(connection: MemberConnection) -> Self {
        Self {
            connection,
            last_path_id: None,
            last_lost_packets: 0,
            last_congestion_events: 0,
            initialized: false,
        }
    }

    pub fn route(&self) -> Option<MemberPathKind> {
        self.connection
            .paths()
            .into_iter()
            .find(|path| path.is_selected())
            .map(|path| {
                if path.is_relay() {
                    MemberPathKind::Relay
                } else {
                    MemberPathKind::Direct
                }
            })
    }

    pub fn sample(&mut self) -> TransportSample {
        let paths = self.connection.paths();
        let Some(selected) = paths.into_iter().find(|path| path.is_selected()) else {
            return TransportSample::default();
        };
        let path_id = selected.id().as_u32();
        let stats = selected.stats();
        let rtt_ms = u64::try_from(selected.rtt().as_millis()).ok();
        let route = Some(if selected.is_relay() {
            MemberPathKind::Relay
        } else {
            MemberPathKind::Direct
        });
        let lost = stats.lost_packets;
        let ce = stats.congestion_events;
        let path_changed = self.last_path_id != Some(path_id);
        let delta = if self.initialized && !path_changed {
            lost.saturating_sub(self.last_lost_packets)
                .saturating_add(ce.saturating_sub(self.last_congestion_events))
        } else {
            self.initialized = true;
            0
        };
        self.last_path_id = Some(path_id);
        self.last_lost_packets = lost;
        self.last_congestion_events = ce;
        TransportSample {
            rtt_ms,
            packet_loss_delta: delta,
            route,
            path_id: Some(path_id),
        }
    }
}

/// Item produced by a desktop host encoder stream for `HostSession`.
pub enum HostStreamItem {
    Frame(Frame),
    /// In-session encoder reconfiguration (codec, encode resolution cap, FPS,
    /// or AMD AMF bitrate reopen). `HostSession` validates the hardware
    /// implementation and first keyframe, resets only the media stream
    /// (`media_epoch += 1`), and publishes updated stream metadata without
    /// tearing down the control session.
    Reconfigured {
        codec: Codec,
        encoder_implementation: String,
        width: u32,
        height: u32,
        first_frame: Frame,
        /// Display topology to publish (`HostControl::DisplaysUpdated`) right
        /// after the `MediaReset`; set when the captured display changed.
        topology: Option<DisplayTopology>,
        /// Invoked only after `HostSession` completes `reset_media` / epoch switch,
        /// so active monitor / capture state is never published ahead of the new media epoch.
        on_epoch_switch: Option<Box<dyn FnOnce() + Send + Sync>>,
    },
}

/// Low-rate host control item that travels on its own bounded channel beside
/// the video queue, so cursor and display updates never occupy video slots
/// (and can never make a video `try_send` report `Full`).
pub enum HostControlItem {
    /// Display topology or host display-mode notice changed without a media reset.
    Displays(DisplayTopology),
    /// Host pointer visibility or shape changed. Pending updates may be
    /// merged with [`CursorUpdate::merge`].
    Cursor(CursorUpdate),
}

/// Waits for the next control item; pends forever once there is no control
/// channel (or it closed), so a `select!` arm never busy-loops.
async fn recv_control(
    controls: &mut Option<mpsc::Receiver<HostControlItem>>,
) -> Option<HostControlItem> {
    match controls {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

enum FrameSource {
    Frames(mpsc::Receiver<io::Result<Frame>>),
    Stream(mpsc::Receiver<io::Result<HostStreamItem>>),
}

impl FrameSource {
    async fn recv(&mut self) -> Option<io::Result<HostStreamItem>> {
        match self {
            Self::Frames(rx) => rx.recv().await.map(|item| item.map(HostStreamItem::Frame)),
            Self::Stream(rx) => rx.recv().await,
        }
    }
}

pub struct HostSession {
    control_tx: DataWriter,
    control_out_tx: audio_session::HostControlSender,
    control_out_rx: mpsc::Receiver<HostControl>,
    control_rx: DataReader,
    connection: MemberConnection,
    session_id: u64,
    codec: Codec,
    initial_settings: StreamSettings,
    settings_tx: watch::Sender<StreamSettings>,
    cancel: CancellationToken,
    session_done: CancellationToken,
    ready_tx: watch::Sender<bool>,
    encoder: Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
    motion_fence: Arc<MotionFence>,
    motion_rx: mpsc::Receiver<(u16, u16)>,
    keyframe_requested: Arc<AtomicBool>,
    backlog_signal: BacklogSignal,
    media_backlog_resets: Arc<AtomicU64>,
    backlog_budget: Duration,
    topology: DisplayTopology,
    initial_audio_state: AudioHostState,
    initial_host_muted: bool,
    audio_status: Arc<Mutex<Option<(AudioHostState, bool)>>>,
    sas_dispatcher: Option<Arc<dyn SasDispatcher>>,
    #[cfg(windows)]
    lease: Arc<SessionLease>,
}

impl HostSession {
    /// Display topology advertised in `HostReady` for this session.
    pub fn set_displays(&mut self, topology: DisplayTopology) {
        self.topology = topology;
    }

    /// Initial host audio capability and local-mute state advertised in `HostReady`.
    pub fn set_initial_audio_state(&mut self, state: AudioHostState, host_muted: bool) {
        self.initial_audio_state = state;
        self.initial_host_muted = host_muted;
        *self.audio_status.lock().unwrap_or_else(|e| e.into_inner()) = Some((state, host_muted));
    }

    /// Creates a decoupled resettable [`AudioStreamSender`] bound to this session's
    /// `(session_id, audio_epoch)` on the shared member QUIC connection (`priority = 1`).
    /// Must be called before consuming `self` in `serve_*`.
    pub fn audio_sender(&self) -> AudioStreamSender {
        let initial_epoch = if self.initial_audio_state != AudioHostState::Unavailable
            && self.initial_settings.audio_enabled
        {
            1
        } else {
            0
        };
        AudioStreamSender::new(
            self.connection.clone(),
            self.session_id,
            initial_epoch,
            self.initial_audio_state,
            self.initial_host_muted,
            self.audio_status.clone(),
            self.session_done.clone(),
            self.ready_tx.subscribe(),
            self.settings_tx.subscribe(),
            self.control_out_tx.clone(),
        )
    }

    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn initial_settings(&self) -> StreamSettings {
        self.initial_settings
    }

    /// Receive live viewer `UpdateSettings` changes over the active control stream.
    pub fn settings_updates(&self) -> watch::Receiver<StreamSettings> {
        self.settings_tx.subscribe()
    }

    /// Shared flag raised whenever the transport requires a forced IDR from the
    /// encoder (backlog media-stream reset or viewer `RequestKeyframe`).
    pub fn keyframe_request(&self) -> Arc<AtomicBool> {
        self.keyframe_requested.clone()
    }

    /// Non-blocking backlog signal shared with the capture/encode worker.
    pub fn backlog_signal(&self) -> BacklogSignal {
        self.backlog_signal.clone()
    }

    /// Monotonic counter incremented whenever the transport media writer itself
    /// hits a send timeout or write error (`MediaResetReason::SendBacklog`), so
    /// the host rate controller can step down on real network send stalls.
    pub fn media_backlog_resets(&self) -> Arc<AtomicU64> {
        self.media_backlog_resets.clone()
    }

    /// Live QUIC path telemetry (RTT, packet loss, direct/relay) for rate control.
    pub fn telemetry(&self) -> ConnectionTelemetry {
        ConnectionTelemetry::new(self.connection.clone())
    }

    pub fn set_backlog_budget(&mut self, budget: Duration) {
        self.backlog_budget = budget;
    }

    /// Serve validated hardware frames over the resettable media stream while
    /// concurrently handling reliable controls and `b"DS"` pointer datagrams.
    pub async fn serve_hardware_frames(
        self,
        encoder_implementation: &str,
        width: u32,
        height: u32,
        frames: mpsc::Receiver<io::Result<Frame>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let ready =
            wire::validate_hardware_encoder(self.codec, encoder_implementation, width, height)?;
        self.serve_validated(ready, FrameSource::Frames(frames), None, None, input)
            .await
    }

    /// Serve a hardware stream supporting live in-session encoder reconfigurations
    /// (`HostStreamItem::Reconfigured`) in addition to regular video frames.
    pub async fn serve_hardware_stream(
        self,
        encoder_implementation: &str,
        width: u32,
        height: u32,
        items: mpsc::Receiver<io::Result<HostStreamItem>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let ready =
            wire::validate_hardware_encoder(self.codec, encoder_implementation, width, height)?;
        self.serve_validated(ready, FrameSource::Stream(items), None, None, input)
            .await
    }

    /// [`Self::serve_hardware_stream`] with a separate bounded control channel
    /// for cursor and display updates that must not share video queue slots.
    pub async fn serve_hardware_stream_with_controls(
        self,
        encoder_implementation: &str,
        width: u32,
        height: u32,
        items: mpsc::Receiver<io::Result<HostStreamItem>>,
        controls: mpsc::Receiver<HostControlItem>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let ready =
            wire::validate_hardware_encoder(self.codec, encoder_implementation, width, height)?;
        self.serve_validated(
            ready,
            FrameSource::Stream(items),
            Some(controls),
            None,
            input,
        )
        .await
    }

    /// [`Self::serve_hardware_stream_with_controls`] with an explicit
    /// [`SasDispatcher`] override for remote `Ctrl+Alt+Del` requests.
    pub async fn serve_hardware_stream_with_controls_and_sas(
        self,
        encoder_implementation: &str,
        width: u32,
        height: u32,
        items: mpsc::Receiver<io::Result<HostStreamItem>>,
        controls: mpsc::Receiver<HostControlItem>,
        sas_dispatcher: Option<Arc<dyn SasDispatcher>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let ready =
            wire::validate_hardware_encoder(self.codec, encoder_implementation, width, height)?;
        self.serve_validated(
            ready,
            FrameSource::Stream(items),
            Some(controls),
            sas_dispatcher,
            input,
        )
        .await
    }

    /// Convenience helper for tests using default AMF backend at 1920x1080.
    pub async fn serve_frames(
        self,
        frames: mpsc::Receiver<io::Result<Frame>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let implementation = self.codec.hardware_encoder_name();
        self.serve_hardware_frames(
            implementation,
            DEFAULT_DESKTOP_SIZE.0,
            DEFAULT_DESKTOP_SIZE.1,
            frames,
            input,
        )
        .await
    }

    async fn serve_validated(
        mut self,
        initial_ready: wire::ReadySession,
        mut frames: FrameSource,
        mut controls: Option<mpsc::Receiver<HostControlItem>>,
        sas_override: Option<Arc<dyn SasDispatcher>>,
        mut input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let _session_done_guard = self.session_done.clone().drop_guard();
        *self.encoder.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((self.codec, Some(initial_ready.backend)));
        let mut topology = std::mem::take(&mut self.topology);
        let mut pending_cursor: Option<CursorUpdate> = None;
        let first_frame_deadline = Instant::now() + OPEN_TIMEOUT;
        let first_item = loop {
            let item = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep_until(first_frame_deadline) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "desktop encoder timed out before producing a keyframe",
                    ));
                }
                received = frames.recv() => match received {
                    Some(Ok(item)) => item,
                    Some(Err(error)) => return Err(error),
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "desktop encoder stopped before producing a keyframe",
                        ));
                    }
                },
                control = recv_control(&mut controls) => {
                    match control {
                        Some(HostControlItem::Displays(next)) => topology = next,
                        Some(HostControlItem::Cursor(update)) => match pending_cursor.as_mut() {
                            Some(pending) => pending.merge(update),
                            None => pending_cursor = Some(update),
                        },
                        None => controls = None,
                    }
                    continue;
                }
            };
            break item;
        };
        let (mut active_codec, mut active_ready, first_frame, mut on_initial_epoch_switch) =
            match first_item {
                HostStreamItem::Frame(frame) => (self.codec, initial_ready, frame, None),
                HostStreamItem::Reconfigured {
                    codec,
                    encoder_implementation,
                    width,
                    height,
                    first_frame,
                    topology: reconfigured_topology,
                    on_epoch_switch,
                } => {
                    if let Some(next) = reconfigured_topology {
                        topology = next;
                    }
                    let ready = wire::validate_hardware_encoder(
                        codec,
                        &encoder_implementation,
                        width,
                        height,
                    )?;
                    *self.encoder.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((codec, Some(ready.backend)));
                    (codec, ready, first_frame, on_epoch_switch)
                }
            };
        wire::validate_first(active_codec, &first_frame)?;

        let (ready_audio_state, ready_audio_epoch, ready_host_muted) =
            if self.initial_audio_state == AudioHostState::Unavailable {
                (AudioHostState::Unavailable, 0, self.initial_host_muted)
            } else if !self.initial_settings.audio_enabled {
                // Report actual host mute state honestly even when viewer starts with audio disabled.
                (AudioHostState::DisabledByViewer, 0, self.initial_host_muted)
            } else {
                (self.initial_audio_state, 1, self.initial_host_muted)
            };
        let handshake = HostHandshake::Ready(HostReady {
            version: PROTOCOL_VERSION,
            session_id: self.session_id,
            media_epoch: 1,
            codec: active_codec,
            backend: active_ready.backend,
            width: active_ready.width,
            height: active_ready.height,
            displays: topology.displays,
            active_display_id: topology.active_display_id,
            mode_notice: topology.mode_notice,
            audio_state: ready_audio_state,
            audio_epoch: ready_audio_epoch,
            host_muted: ready_host_muted,
        });
        let session_done = self.session_done.clone();
        let mut raw_control_tx = self.control_tx;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Ok(()),
            written = tokio::time::timeout(
                OPEN_TIMEOUT,
                raw_control_tx.write_control_limited(&handshake, wire::HOST_CONTROL_BYTES),
            ) => {
                written.map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "desktop stream ready timed out")
                })??;
            }
        }
        if let Some(update) = pending_cursor.take() {
            let cursor_control = HostControl::cursor(update);
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Ok(()),
                written = tokio::time::timeout(
                    OPEN_TIMEOUT,
                    raw_control_tx.write_control_limited(
                        &cursor_control,
                        wire::HOST_CONTROL_BYTES,
                    ),
                ) => {
                    written.map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "initial cursor update timed out")
                    })??;
                }
            }
        }
        self.ready_tx.send_replace(true);

        let initial_header = MediaHeader {
            session_id: self.session_id,
            media_epoch: 1,
            codec: active_codec,
            backend: active_ready.backend,
            width: active_ready.width,
            height: active_ready.height,
        };
        let Some(mut initial_writer) = open_media_stream_cancellable(
            &self.connection,
            &initial_header,
            &self.cancel,
            &session_done,
        )
        .await?
        else {
            return Ok(());
        };
        let initial_written = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                initial_writer.reset(MEDIA_RESET_STOPPED);
                return Ok(());
            }
            written = tokio::time::timeout(
                OPEN_TIMEOUT,
                wire::write_media_frame(&mut initial_writer.writer, &first_frame),
            ) => written,
        };
        match initial_written {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                initial_writer.reset(MEDIA_RESET_STOPPED);
                return Err(err);
            }
            Err(_) => {
                initial_writer.reset(MEDIA_RESET_STOPPED);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "initial desktop frame timed out",
                ));
            }
        }
        if self.cancel.is_cancelled() {
            initial_writer.reset(MEDIA_RESET_STOPPED);
            return Ok(());
        }
        if let Some(cb) = on_initial_epoch_switch.take() {
            cb();
        }
        self.motion_fence.mark_first_frame_sent(1);

        let (reset_tx, mut reset_rx) = mpsc::channel::<(u64, MediaResetReason)>(8);
        let release_notify = Arc::new(tokio::sync::Notify::new());

        let control_cancel = self.cancel.clone();
        let control_done = session_done.clone();
        let control_fence = self.motion_fence.clone();
        let control_release = release_notify.clone();
        let sas_result_slot = Arc::new(SasResultSlot::default());
        let control_sas_slot = sas_result_slot.clone();
        let sas_gate = Arc::new(SasDispatchGate::new(SAS_COOLDOWN));
        let sas_dispatcher = sas_override.or(self.sas_dispatcher);
        let settings_tx = self.settings_tx;
        let mut current_settings = self.initial_settings;
        let mut control_rx = self.control_rx;
        let mut motion_rx = self.motion_rx;

        fn apply_input<H: FnMut(ViewerEvent) -> io::Result<()>>(
            input: &mut H,
            event: ViewerEvent,
        ) -> io::Result<()> {
            match input(event) {
                Ok(()) => Ok(()),
                // Transient desktop-switch unavailability must not terminate the QUIC stream.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(error) => Err(error),
            }
        }

        let control_loop = async {
            let mut deadline = Instant::now() + CONTROL_IDLE;
            let result: io::Result<()> = loop {
                tokio::select! {
                    biased;
                    _ = control_cancel.cancelled() => break Ok(()),
                    _ = control_done.cancelled() => break Ok(()),
                    _ = control_release.notified() => {
                        if let Err(error) = apply_input(&mut input, ViewerEvent::ReleaseInput) {
                            break Err(error);
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        break Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "desktop viewer control stream timed out",
                        ));
                    }
                    incoming = control_rx.read_control_or_end::<ViewerControl>() => match incoming {
                        Ok(None) => break Ok(()),
                        Ok(Some(ViewerControl::Presented { media_epoch, .. })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            let _ = control_fence.mark_presented(media_epoch);
                        }
                        Ok(Some(ViewerControl::RequestKeyframe { media_epoch, .. })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            let _ = reset_tx.try_send((media_epoch, MediaResetReason::KeyframeRequested));
                        }
                        Ok(Some(ViewerControl::UpdateSettings {
                            codec,
                            resolution_cap,
                            target_fps,
                            max_bitrate,
                            host_display_mode,
                            display_id,
                            client_monitor_size,
                            constant_fps,
                            audio_enabled,
                        })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if let Some(codec) = codec {
                                current_settings.codec = codec;
                            }
                            if let Some(resolution_cap) = resolution_cap {
                                current_settings.resolution_cap = resolution_cap;
                            }
                            if let Some(target_fps) = target_fps {
                                current_settings.target_fps = target_fps;
                            }
                            if let Some(max_bitrate) = max_bitrate {
                                current_settings.max_bitrate = max_bitrate;
                            }
                            if let Some(host_display_mode) = host_display_mode {
                                current_settings.host_display_mode = host_display_mode;
                            }
                            if let Some(display_id) = display_id {
                                current_settings.display_id = Some(display_id);
                            }
                            if let Some(client_monitor_size) = client_monitor_size {
                                current_settings.client_monitor_size = Some(client_monitor_size);
                            }
                            if let Some(constant_fps) = constant_fps {
                                current_settings.constant_fps = constant_fps;
                            }
                            if let Some(audio_enabled) = audio_enabled {
                                current_settings.audio_enabled = audio_enabled;
                            }
                            settings_tx.send_replace(current_settings);
                        }
                        Ok(Some(ViewerControl::PointerFallback { x, y })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if control_fence.is_input_ready() {
                                if let Err(error) =
                                    apply_input(&mut input, ViewerEvent::Pointer { x, y })
                                {
                                    break Err(error);
                                }
                            }
                        }
                        Ok(Some(ViewerControl::Button { button, down })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if !down || control_fence.is_input_ready() {
                                if let Err(error) =
                                    apply_input(&mut input, ViewerEvent::Button { button, down })
                                {
                                    break Err(error);
                                }
                            }
                        }
                        Ok(Some(ViewerControl::Key { usage, down })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if !down || control_fence.is_input_ready() {
                                if let Err(error) =
                                    apply_input(&mut input, ViewerEvent::Key { usage, down })
                                {
                                    break Err(error);
                                }
                            }
                        }
                        Ok(Some(ViewerControl::Wheel { delta })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if control_fence.is_input_ready() {
                                if let Err(error) =
                                    apply_input(&mut input, ViewerEvent::Wheel { delta })
                                {
                                    break Err(error);
                                }
                            }
                        }
                        Ok(Some(ViewerControl::ReleaseInput)) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if let Err(error) = apply_input(&mut input, ViewerEvent::ReleaseInput) {
                                break Err(error);
                            }
                        }
                        Ok(Some(ViewerControl::SendCtrlAltDel)) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            // Enforce single in-flight SAS dispatch + 500ms cooldown per session
                            // so rapid repeats cannot spawn unbounded blocking work.
                            if let Some(guard) = sas_gate.try_acquire(Instant::now()) {
                                let dispatcher = sas_dispatcher.clone();
                                let slot = control_sas_slot.clone();
                                let task_cancel = control_cancel.clone();
                                let task_done = control_done.clone();
                                tokio::spawn(async move {
                                    let _guard = guard;
                                    let blocking_cancel = task_cancel.clone();
                                    let blocking_done = task_done.clone();
                                    let work = async {
                                        match dispatcher {
                                            Some(dispatcher) => tokio::task::spawn_blocking(
                                                move || {
                                                    if blocking_cancel.is_cancelled()
                                                        || blocking_done.is_cancelled()
                                                    {
                                                        return (
                                                            CtrlAltDelOutcome::Unavailable,
                                                            None,
                                                        );
                                                    }
                                                    dispatcher.send_ctrl_alt_del()
                                                },
                                            )
                                            .await
                                            .unwrap_or_else(|_| {
                                                (
                                                    CtrlAltDelOutcome::Unavailable,
                                                    Some("发送 Ctrl+Alt+Del 任务中断".into()),
                                                )
                                            }),
                                            None => (
                                                CtrlAltDelOutcome::Unavailable,
                                                Some("当前被控端不支持远程发送 Ctrl+Alt+Del".into()),
                                            ),
                                        }
                                    };
                                    tokio::select! {
                                        biased;
                                        _ = task_cancel.cancelled() => {}
                                        _ = task_done.cancelled() => {}
                                        (outcome, detail) = work => {
                                            if !task_cancel.is_cancelled() && !task_done.is_cancelled() {
                                                slot.put(HostControl::CtrlAltDelResult {
                                                    outcome,
                                                    detail,
                                                });
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        Ok(Some(ViewerControl::KeepAlive)) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                        }
                        Err(error) => break Err(remote_stream_error(error)),
                    },
                    motion = motion_rx.recv() => match motion {
                        Some((x, y)) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if control_fence.is_input_ready() {
                                if let Err(error) =
                                    apply_input(&mut input, ViewerEvent::Pointer { x, y })
                                {
                                    break Err(error);
                                }
                            }
                        }
                        None => break Ok(()),
                    },
                }
            };
            control_done.cancel();
            result
        };

        let media_cancel = self.cancel.clone();
        let media_done = session_done.clone();
        let media_fence = self.motion_fence.clone();
        let media_release = release_notify;
        let keyframe_requested = self.keyframe_requested.clone();
        let backlog_signal = self.backlog_signal.clone();
        let media_backlog_resets = self.media_backlog_resets.clone();
        let encoder_status = self.encoder.clone();
        let connection = self.connection;
        let session_id = self.session_id;
        let backlog_budget = self.backlog_budget;
        let control_tx = self.control_out_tx;
        let writer_cancel = self.cancel.clone();
        let writer_done = session_done.clone();
        let writer_sas_slot = sas_result_slot;
        let mut control_out_rx = self.control_out_rx;

        // Dedicated single-writer task for the priority=2 control stream:
        // every HostControl record writes atomically until completion or fatal session abort.
        let control_writer_loop = async move {
            let result: io::Result<()> = loop {
                let msg = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break Ok(()),
                    _ = writer_done.cancelled() => break Ok(()),
                    msg = writer_sas_slot.recv() => msg,
                    msg = control_out_rx.recv() => match msg {
                        Some(msg) => msg,
                        None => break Ok(()),
                    },
                };
                let written = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => {
                        raw_control_tx.reset(MEDIA_RESET_STOPPED);
                        break Ok(());
                    }
                    _ = writer_done.cancelled() => {
                        raw_control_tx.reset(MEDIA_RESET_STOPPED);
                        break Ok(());
                    }
                    res = tokio::time::timeout(
                        CONTROL_IDLE,
                        raw_control_tx.write_control_limited(&msg, wire::HOST_CONTROL_BYTES),
                    ) => res,
                };
                match written {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        raw_control_tx.reset(MEDIA_RESET_STOPPED);
                        break Err(remote_stream_error(error));
                    }
                    Err(_) => {
                        raw_control_tx.reset(MEDIA_RESET_STOPPED);
                        break Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "desktop host control write timed out",
                        ));
                    }
                }
            };
            writer_done.cancel();
            result
        };

        let media_loop = async {
            let mut media_writer: Option<MediaStreamWriter> = Some(initial_writer);
            let mut media_epoch: u64 = 1;
            let mut first_frame_deadline: Option<Instant> = None;
            let mut last_sent_sequence: Option<u64> = Some(first_frame.sequence);
            let mut heartbeat = tokio::time::interval(CONTROL_HEARTBEAT);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let reset_media = |writer: &mut Option<MediaStreamWriter>,
                               epoch: &mut u64,
                               deadline: &mut Option<Instant>,
                               last_seq: &mut Option<u64>,
                               code: u32,
                               request_keyframe: bool| {
                if let Some(mut old) = writer.take() {
                    old.reset(code);
                }
                *epoch = epoch.saturating_add(1);
                media_fence.begin_reset(*epoch);
                media_release.notify_one();
                if request_keyframe {
                    keyframe_requested.store(true, Ordering::Release);
                }
                *deadline = request_keyframe.then(|| Instant::now() + OPEN_TIMEOUT);
                *last_seq = None;
                *epoch
            };

            let result: io::Result<()> = loop {
                tokio::select! {
                    biased;
                    _ = media_cancel.cancelled() => break Ok(()),
                    _ = media_done.cancelled() => break Ok(()),
                    _ = tokio::time::sleep_until(first_frame_deadline.unwrap_or_else(Instant::now)),
                        if first_frame_deadline.is_some() =>
                    {
                        break Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "desktop encoder timed out before producing a keyframe",
                        ));
                    }
                    _ = heartbeat.tick() => {
                        match write_host_control(
                            &control_tx,
                            &media_cancel,
                            &media_done,
                            &HostControl::KeepAlive,
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => break Ok(()),
                            Err(error) => break Err(error),
                        }
                    }
                    _ = backlog_signal.notified(), if first_frame_deadline.is_none() => {
                        if backlog_signal.take() {
                            let new_epoch = reset_media(
                                &mut media_writer,
                                &mut media_epoch,
                                &mut first_frame_deadline,
                                &mut last_sent_sequence,
                                MEDIA_RESET_BACKLOG,
                                true,
                            );
                            match write_host_control(
                                &control_tx,
                                &media_cancel,
                                &media_done,
                                &HostControl::MediaReset {
                                    media_epoch: new_epoch,
                                    reason: MediaResetReason::SendBacklog,
                                    codec: Some(active_codec),
                                    backend: Some(active_ready.backend),
                                    width: Some(active_ready.width),
                                    height: Some(active_ready.height),
                                },
                            )
                            .await
                            {
                                Ok(true) => {}
                                Ok(false) => break Ok(()),
                                Err(error) => break Err(error),
                            }
                        }
                    }
                    reset = reset_rx.recv() => {
                        if let Some((req_epoch, reason)) = reset
                            && req_epoch == media_epoch
                            && first_frame_deadline.is_none()
                        {
                            let new_epoch = reset_media(
                                &mut media_writer,
                                &mut media_epoch,
                                &mut first_frame_deadline,
                                &mut last_sent_sequence,
                                MEDIA_RESET_KEYFRAME,
                                true,
                            );
                            match write_host_control(
                                &control_tx,
                                &media_cancel,
                                &media_done,
                                &HostControl::MediaReset {
                                    media_epoch: new_epoch,
                                    reason,
                                    codec: Some(active_codec),
                                    backend: Some(active_ready.backend),
                                    width: Some(active_ready.width),
                                    height: Some(active_ready.height),
                                },
                            )
                            .await
                            {
                                Ok(true) => {}
                                Ok(false) => break Ok(()),
                                Err(error) => break Err(error),
                            }
                        }
                    }
                    control = recv_control(&mut controls) => {
                        let message = match control {
                            Some(HostControlItem::Cursor(update)) => HostControl::cursor(update),
                            Some(HostControlItem::Displays(topology)) => displays_control(&topology),
                            None => {
                                controls = None;
                                continue;
                            }
                        };
                        match write_host_control(
                            &control_tx,
                            &media_cancel,
                            &media_done,
                            &message,
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => break Ok(()),
                            Err(error) => break Err(error),
                        }
                    }
                    next = frames.recv() => {
                        let item = match next {
                            Some(Ok(item)) => item,
                            Some(Err(error)) => break Err(error),
                            None => break Ok(()),
                        };
                        match item {
                            HostStreamItem::Reconfigured {
                                codec,
                                encoder_implementation,
                                width,
                                height,
                                first_frame,
                                topology: reconfigured_topology,
                                on_epoch_switch,
                            } => {
                                let next_ready = match wire::validate_hardware_encoder(
                                    codec,
                                    &encoder_implementation,
                                    width,
                                    height,
                                ) {
                                    Ok(ready) => ready,
                                    Err(error) => break Err(error),
                                };
                                if let Err(error) = wire::validate_first(codec, &first_frame) {
                                    break Err(error);
                                }
                                active_codec = codec;
                                active_ready = next_ready;
                                *encoder_status.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((active_codec, Some(active_ready.backend)));
                                let _ = backlog_signal.take();
                                let new_epoch = reset_media(
                                    &mut media_writer,
                                    &mut media_epoch,
                                    &mut first_frame_deadline,
                                    &mut last_sent_sequence,
                                    MEDIA_RESET_SETTINGS,
                                    false,
                                );
                                match write_host_control(
                                    &control_tx,
                                    &media_cancel,
                                    &media_done,
                                    &HostControl::MediaReset {
                                        media_epoch: new_epoch,
                                        reason: MediaResetReason::SettingsChanged,
                                        codec: Some(active_codec),
                                        backend: Some(active_ready.backend),
                                        width: Some(active_ready.width),
                                        height: Some(active_ready.height),
                                    },
                                )
                                .await
                                {
                                    Ok(true) => {
                                        if let Some(cb) = on_epoch_switch {
                                            cb();
                                        }
                                    }
                                    Ok(false) => break Ok(()),
                                    Err(error) => break Err(error),
                                }
                                if let Some(topology) = &reconfigured_topology {
                                    match write_host_control(
                                        &control_tx,
                                        &media_cancel,
                                        &media_done,
                                        &displays_control(topology),
                                    )
                                    .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => break Ok(()),
                                        Err(error) => break Err(error),
                                    }
                                }
                                let header = MediaHeader {
                                    session_id,
                                    media_epoch: new_epoch,
                                    codec: active_codec,
                                    backend: active_ready.backend,
                                    width: active_ready.width,
                                    height: active_ready.height,
                                };
                                let mut fresh = match open_media_stream_cancellable(
                                    &connection,
                                    &header,
                                    &media_cancel,
                                    &media_done,
                                )
                                .await
                                {
                                    Ok(Some(writer)) => writer,
                                    Ok(None) => break Ok(()),
                                    Err(error) => break Err(error),
                                };
                                let write_ok = tokio::select! {
                                    biased;
                                    _ = media_cancel.cancelled() => {
                                        fresh.reset(MEDIA_RESET_STOPPED);
                                        break Ok(());
                                    }
                                    _ = media_done.cancelled() => {
                                        fresh.reset(MEDIA_RESET_STOPPED);
                                        break Ok(());
                                    }
                                    outcome = tokio::time::timeout(
                                        backlog_budget.max(Duration::from_secs(2)),
                                        wire::write_media_frame(&mut fresh.writer, &first_frame),
                                    ) => matches!(outcome, Ok(Ok(()))),
                                };
                                if write_ok {
                                    media_writer = Some(fresh);
                                    first_frame_deadline = None;
                                    last_sent_sequence = Some(first_frame.sequence);
                                    media_fence.mark_first_frame_sent(media_epoch);
                                } else {
                                    fresh.reset(MEDIA_RESET_BACKLOG);
                                    media_backlog_resets.fetch_add(1, Ordering::Release);
                                    let retry_epoch = reset_media(
                                        &mut media_writer,
                                        &mut media_epoch,
                                        &mut first_frame_deadline,
                                        &mut last_sent_sequence,
                                        MEDIA_RESET_BACKLOG,
                                        true,
                                    );
                                    match write_host_control(
                                        &control_tx,
                                        &media_cancel,
                                        &media_done,
                                        &HostControl::MediaReset {
                                            media_epoch: retry_epoch,
                                            reason: MediaResetReason::SendBacklog,
                                            codec: Some(active_codec),
                                            backend: Some(active_ready.backend),
                                            width: Some(active_ready.width),
                                            height: Some(active_ready.height),
                                        },
                                    )
                                    .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => break Ok(()),
                                        Err(error) => break Err(error),
                                    }
                                }
                            }
                            HostStreamItem::Frame(frame) => {
                                if first_frame_deadline.is_none()
                                    && let Some(prev) = last_sent_sequence
                                    && frame.sequence > prev.saturating_add(1)
                                {
                                    // Producer dropped queued frames before reaching the writer.
                                    let _ = backlog_signal.take();
                                    let new_epoch = reset_media(
                                        &mut media_writer,
                                        &mut media_epoch,
                                        &mut first_frame_deadline,
                                        &mut last_sent_sequence,
                                        MEDIA_RESET_BACKLOG,
                                        true,
                                    );
                                    match write_host_control(
                                        &control_tx,
                                        &media_cancel,
                                        &media_done,
                                        &HostControl::MediaReset {
                                            media_epoch: new_epoch,
                                            reason: MediaResetReason::SendBacklog,
                                            codec: Some(active_codec),
                                            backend: Some(active_ready.backend),
                                            width: Some(active_ready.width),
                                            height: Some(active_ready.height),
                                        },
                                    )
                                    .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => break Ok(()),
                                        Err(error) => break Err(error),
                                    }
                                }
                                if first_frame_deadline.is_some() {
                                    if !frame.random_access {
                                        continue;
                                    }
                                    if let Err(error) = wire::validate_first(active_codec, &frame) {
                                        break Err(error);
                                    }
                                    let header = MediaHeader {
                                        session_id,
                                        media_epoch,
                                        codec: active_codec,
                                        backend: active_ready.backend,
                                        width: active_ready.width,
                                        height: active_ready.height,
                                    };
                                    let mut fresh = match open_media_stream_cancellable(
                                        &connection,
                                        &header,
                                        &media_cancel,
                                        &media_done,
                                    )
                                    .await
                                    {
                                        Ok(Some(writer)) => writer,
                                        Ok(None) => break Ok(()),
                                        Err(error) => break Err(error),
                                    };
                                    let write_ok = tokio::select! {
                                        biased;
                                        _ = media_cancel.cancelled() => {
                                            fresh.reset(MEDIA_RESET_STOPPED);
                                            break Ok(());
                                        }
                                        _ = media_done.cancelled() => {
                                            fresh.reset(MEDIA_RESET_STOPPED);
                                            break Ok(());
                                        }
                                        outcome = tokio::time::timeout(
                                            backlog_budget,
                                            wire::write_media_frame(&mut fresh.writer, &frame),
                                        ) => matches!(outcome, Ok(Ok(()))),
                                    };
                                    if write_ok {
                                        let _ = backlog_signal.take();
                                        media_writer = Some(fresh);
                                        first_frame_deadline = None;
                                        last_sent_sequence = Some(frame.sequence);
                                        media_fence.mark_first_frame_sent(media_epoch);
                                    } else {
                                        fresh.reset(MEDIA_RESET_BACKLOG);
                                        media_backlog_resets.fetch_add(1, Ordering::Release);
                                        let new_epoch = reset_media(
                                            &mut media_writer,
                                            &mut media_epoch,
                                            &mut first_frame_deadline,
                                            &mut last_sent_sequence,
                                            MEDIA_RESET_BACKLOG,
                                            true,
                                        );
                                        match write_host_control(
                                            &control_tx,
                                            &media_cancel,
                                            &media_done,
                                            &HostControl::MediaReset {
                                                media_epoch: new_epoch,
                                                reason: MediaResetReason::SendBacklog,
                                                codec: Some(active_codec),
                                                backend: Some(active_ready.backend),
                                                width: Some(active_ready.width),
                                                height: Some(active_ready.height),
                                            },
                                        )
                                        .await
                                        {
                                            Ok(true) => {}
                                            Ok(false) => break Ok(()),
                                            Err(error) => break Err(error),
                                        }
                                    }
                                    continue;
                                }

                                let Some(writer) = media_writer.as_mut() else {
                                    continue;
                                };
                                enum WriteOutcome {
                                    Written,
                                    ProducerBacklog,
                                    NetworkBacklog,
                                    KeyframeReset,
                                    Cancelled,
                                }
                                let outcome = tokio::select! {
                                    biased;
                                    _ = media_cancel.cancelled() => WriteOutcome::Cancelled,
                                    _ = media_done.cancelled() => WriteOutcome::Cancelled,
                                    reset = async {
                                        loop {
                                            match reset_rx.recv().await {
                                                Some((req_epoch, _)) if req_epoch == media_epoch => {
                                                    break true;
                                                }
                                                Some(_) => continue,
                                                None => break false,
                                            }
                                        }
                                    } => if reset {
                                        WriteOutcome::KeyframeReset
                                    } else {
                                        WriteOutcome::Cancelled
                                    },
                                    _ = backlog_signal.notified() => WriteOutcome::ProducerBacklog,
                                    _ = tokio::time::sleep(backlog_budget) => WriteOutcome::NetworkBacklog,
                                    written = wire::write_media_frame(&mut writer.writer, &frame) => match written {
                                        Ok(()) => WriteOutcome::Written,
                                        Err(_) => WriteOutcome::NetworkBacklog,
                                    },
                                };
                                match outcome {
                                    WriteOutcome::Written => {
                                        last_sent_sequence = Some(frame.sequence);
                                    }
                                    WriteOutcome::ProducerBacklog | WriteOutcome::NetworkBacklog => {
                                        if matches!(outcome, WriteOutcome::NetworkBacklog) {
                                            media_backlog_resets.fetch_add(1, Ordering::Release);
                                        }
                                        let _ = backlog_signal.take();
                                        let new_epoch = reset_media(
                                            &mut media_writer,
                                            &mut media_epoch,
                                            &mut first_frame_deadline,
                                            &mut last_sent_sequence,
                                            MEDIA_RESET_BACKLOG,
                                            true,
                                        );
                                        match write_host_control(
                                            &control_tx,
                                            &media_cancel,
                                            &media_done,
                                            &HostControl::MediaReset {
                                                media_epoch: new_epoch,
                                                reason: MediaResetReason::SendBacklog,
                                                codec: Some(active_codec),
                                                backend: Some(active_ready.backend),
                                                width: Some(active_ready.width),
                                                height: Some(active_ready.height),
                                            },
                                        )
                                        .await
                                        {
                                            Ok(true) => {}
                                            Ok(false) => break Ok(()),
                                            Err(error) => break Err(error),
                                        }
                                    }
                                    WriteOutcome::KeyframeReset => {
                                        let new_epoch = reset_media(
                                            &mut media_writer,
                                            &mut media_epoch,
                                            &mut first_frame_deadline,
                                            &mut last_sent_sequence,
                                            MEDIA_RESET_KEYFRAME,
                                            true,
                                        );
                                        match write_host_control(
                                            &control_tx,
                                            &media_cancel,
                                            &media_done,
                                            &HostControl::MediaReset {
                                                media_epoch: new_epoch,
                                                reason: MediaResetReason::KeyframeRequested,
                                                codec: Some(active_codec),
                                                backend: Some(active_ready.backend),
                                                width: Some(active_ready.width),
                                                height: Some(active_ready.height),
                                            },
                                        )
                                        .await
                                        {
                                            Ok(true) => {}
                                            Ok(false) => break Ok(()),
                                            Err(error) => break Err(error),
                                        }
                                    }
                                    WriteOutcome::Cancelled => break Ok(()),
                                }
                            }
                        }
                    }
                }
            };
            if let Some(mut writer) = media_writer.take() {
                writer.reset(MEDIA_RESET_STOPPED);
            }
            media_done.cancel();
            result
        };

        let (writer_result, control_result, media_result) =
            tokio::join!(control_writer_loop, control_loop, media_loop);
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        media_result.and(control_result).and(writer_result)
    }
}

struct MediaStreamWriter {
    writer: DataWriter,
    _lease: MemberStreamLease,
}

impl MediaStreamWriter {
    fn reset(&mut self, code: u32) {
        self.writer.reset(code);
    }
}

fn displays_control(topology: &DisplayTopology) -> HostControl {
    HostControl::DisplaysUpdated {
        displays: topology.displays.clone(),
        active_display_id: topology.active_display_id,
        mode_notice: topology.mode_notice.clone(),
    }
}

async fn write_host_control(
    control_tx: &audio_session::HostControlSender,
    cancel: &CancellationToken,
    done: &CancellationToken,
    message: &HostControl,
) -> io::Result<bool> {
    control_tx.send(cancel, done, message.clone()).await
}

async fn open_media_stream_cancellable(
    connection: &MemberConnection,
    header: &MediaHeader,
    cancel: &CancellationToken,
    done: &CancellationToken,
) -> io::Result<Option<MediaStreamWriter>> {
    let opened = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        _ = done.cancelled() => return Ok(None),
        stream = tokio::time::timeout(
            OPEN_TIMEOUT,
            MemberService::DesktopStreamMedia.open(connection),
        ) => stream.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "opening desktop media stream timed out",
            )
        })??,
    };
    let (send, recv, lease) = opened.into_parts();
    let (mut writer, _reader) = DataStream::from_parts(send, recv).split();
    if cancel.is_cancelled() || done.is_cancelled() {
        writer.reset(MEDIA_RESET_STOPPED);
        return Ok(None);
    }
    let header_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            writer.reset(MEDIA_RESET_STOPPED);
            return Ok(None);
        }
        _ = done.cancelled() => {
            writer.reset(MEDIA_RESET_STOPPED);
            return Ok(None);
        }
        written = tokio::time::timeout(OPEN_TIMEOUT, wire::write_media_header(&mut writer, header)) => {
            written.map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "writing desktop media header timed out",
                )
            })
        }
    };
    match header_result {
        Ok(Ok(())) => {
            if cancel.is_cancelled() || done.is_cancelled() {
                writer.reset(MEDIA_RESET_STOPPED);
                return Ok(None);
            }
            Ok(Some(MediaStreamWriter {
                writer,
                _lease: lease,
            }))
        }
        Ok(Err(err)) | Err(err) => {
            writer.reset(MEDIA_RESET_STOPPED);
            Err(err)
        }
    }
}

struct IncomingMedia {
    header: MediaHeader,
    reader: DataReader,
    _transport: ServiceTransport,
}

pub(super) struct ViewerRegistration {
    provider: Arc<Provider>,
    key: (VerifyingKey, u64),
}

impl Drop for ViewerRegistration {
    fn drop(&mut self) {
        self.provider.unregister_viewer(self.key);
    }
}

/// Cancellation-safe reader for `[len: u32 BE, sequence: u64 BE, capture_us: u64 BE, random_access: u8] + payload`.
struct MediaStreamReader {
    reader: DataReader,
    _transport: ServiceTransport,
    header: [u8; 21],
    header_read: usize,
    payload: Option<Vec<u8>>,
    payload_read: usize,
}

impl MediaStreamReader {
    fn new(reader: DataReader, transport: ServiceTransport) -> Self {
        Self {
            reader,
            _transport: transport,
            header: [0u8; 21],
            header_read: 0,
            payload: None,
            payload_read: 0,
        }
    }

    fn stop(&mut self, code: u32) {
        self.reader.stop(code);
    }

    async fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        while self.header_read < self.header.len() {
            let n = self
                .reader
                .read_raw(&mut self.header[self.header_read..])
                .await?;
            if n == 0 {
                return if self.header_read == 0 {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            self.header_read += n;
        }
        if self.payload.is_none() {
            let length = u32::from_be_bytes(self.header[..4].try_into().unwrap()) as usize;
            if !(1..=wire::MAX_MEDIA_FRAME_BYTES).contains(&length) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "desktop frame length out of range",
                ));
            }
            if self.header[20] > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid desktop frame header",
                ));
            }
            self.payload = Some(vec![0u8; length]);
        }
        let payload = self.payload.as_mut().expect("payload initialized");
        while self.payload_read < payload.len() {
            let n = self
                .reader
                .read_raw(&mut payload[self.payload_read..])
                .await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.payload_read += n;
        }
        let data = self.payload.take().expect("payload complete");
        let frame = Frame {
            sequence: u64::from_be_bytes(self.header[4..12].try_into().unwrap()),
            capture_us: u64::from_be_bytes(self.header[12..20].try_into().unwrap()),
            random_access: self.header[20] != 0,
            data,
        };
        self.header_read = 0;
        self.payload_read = 0;
        Ok(Some(frame))
    }
}

pub struct Viewer {
    session_id: u64,
    media_epoch: u64,
    audio_epoch: u64,
    audio_state: AudioHostState,
    host_muted: bool,
    codec: Codec,
    video: ViewerVideo,
    input: ViewerInput,
    audio: Option<AudioStreamReceiver>,
    transport: ServiceTransport,
    encoder_backend: EncoderBackend,
    frame_size: (u32, u32),
    displays: DisplayTopology,
}

impl Viewer {
    /// Host displays advertised in `HostReady` (live updates arrive as
    /// `ViewerMediaEvent::DisplaysUpdated`).
    pub fn displays(&self) -> &DisplayTopology {
        &self.displays
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn initial_media_epoch(&self) -> u64 {
        self.media_epoch
    }

    pub fn initial_audio_epoch(&self) -> u64 {
        self.audio_epoch
    }

    pub fn audio_state(&self) -> AudioHostState {
        self.audio_state
    }

    pub fn host_muted(&self) -> bool {
        self.host_muted
    }

    pub fn media_epoch(&self) -> u64 {
        self.video.current_media_epoch()
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn encoder_backend(&self) -> Option<EncoderBackend> {
        Some(self.encoder_backend)
    }

    pub fn frame_size(&self) -> (u32, u32) {
        self.frame_size
    }

    pub(crate) fn member_connection(&self) -> Option<iroh::endpoint::MemberConnection> {
        self.transport.member_connection()
    }

    pub fn route(&self) -> Option<(MemberPathKind, Option<u64>)> {
        let connection = self.transport.member_connection()?;
        let paths = connection.paths();
        let selected = paths.into_iter().find(|path| path.is_selected())?;
        let rtt = u64::try_from(selected.rtt().as_millis()).ok();
        let kind = if selected.is_relay() {
            MemberPathKind::Relay
        } else {
            MemberPathKind::Direct
        };
        Some((kind, rtt))
    }

    pub fn take_audio(&mut self) -> Option<AudioStreamReceiver> {
        self.audio.take()
    }

    pub fn parts(&mut self) -> (&mut ViewerVideo, &mut ViewerInput) {
        (&mut self.video, &mut self.input)
    }

    pub fn into_parts(self) -> (ViewerVideo, ViewerInput) {
        (self.video, self.input)
    }

    /// If audio was already taken, the returned receiver is closed and does
    /// not own or affect the live audio stream.
    pub fn into_parts_with_audio(self) -> (ViewerVideo, ViewerInput, AudioStreamReceiver) {
        let audio = self.audio.unwrap_or_else(|| {
            let cancel = CancellationToken::new();
            cancel.cancel();
            let (_, enabled) = watch::channel(false);
            AudioStreamReceiver::new(
                self.session_id,
                self.audio_epoch,
                self.audio_state,
                self.host_muted,
                Arc::new(audio_session::LatestAudioSlot::new()),
                Arc::new(audio_session::AudioControlMailbox::default()),
                enabled,
                cancel,
                Arc::new(Mutex::new(None)),
                self.transport,
                self.video._session_guard.clone(),
                self.video._registration.clone(),
            )
        });
        (self.video, self.input, audio)
    }

    pub async fn next(&mut self) -> io::Result<Frame> {
        self.video.next().await
    }

    pub async fn next_event(&mut self) -> io::Result<ViewerMediaEvent> {
        self.video.next_event().await
    }

    pub async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        self.input.send(event).await
    }

    pub async fn update_settings(&mut self, settings: StreamSettings) -> io::Result<()> {
        self.input.update_settings(settings).await
    }
}

#[derive(Default)]
struct VideoControlMailboxState {
    activity: bool,
    media_reset: Option<HostControl>,
    displays: Option<HostControl>,
    cursor: Option<CursorUpdate>,
    ctrl_alt_del_result: Option<HostControl>,
    terminal_error: Option<io::Error>,
    closed: bool,
}

/// Bounded O(1), non-blocking coalescing mailbox from `viewer_control_demux`
/// to `ViewerVideo`. Never blocks audio control demultiplexing and never drops
/// `DisplaysUpdated`, `MediaReset`, `CursorUpdate`, or terminal errors even
/// when `ViewerVideo` is unpolled for long stretches.
struct VideoControlMailbox {
    state: Mutex<VideoControlMailboxState>,
    notify: Notify,
}

impl VideoControlMailbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(VideoControlMailboxState::default()),
            notify: Notify::new(),
        })
    }

    fn note_activity(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.activity = true;
        drop(guard);
        self.notify.notify_one();
    }

    fn push_control(&self, control: HostControl) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.activity = true;
        match control {
            HostControl::KeepAlive
            | HostControl::AudioReset { .. }
            | HostControl::AudioState { .. } => {}
            msg @ HostControl::MediaReset { media_epoch, .. } => {
                let keep = match guard.media_reset {
                    Some(HostControl::MediaReset {
                        media_epoch: prev, ..
                    }) => media_epoch >= prev,
                    _ => true,
                };
                if keep {
                    guard.media_reset = Some(msg);
                }
            }
            msg @ HostControl::DisplaysUpdated { .. } => {
                guard.displays = Some(msg);
            }
            HostControl::CursorUpdate {
                visible,
                shape,
                clear_shape,
            } => {
                let mut update = CursorUpdate {
                    visible,
                    shape,
                    clear_shape,
                };
                if update.validate().is_err() {
                    update.shape = None;
                    update.clear_shape = true;
                }
                if let Some(pending) = &mut guard.cursor {
                    pending.merge(update);
                } else {
                    guard.cursor = Some(update);
                }
            }
            msg @ HostControl::CtrlAltDelResult { .. } => {
                guard.ctrl_alt_del_result = Some(msg);
            }
            HostControl::Error { issue, detail } => {
                if guard.terminal_error.is_none() {
                    guard.terminal_error = Some(issue_to_io(issue, detail));
                }
                guard.closed = true;
            }
        }
        drop(guard);
        self.notify.notify_one();
    }

    fn push_error(&self, error: io::Error) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal_error.is_none() {
            guard.terminal_error = Some(error);
        }
        guard.closed = true;
        drop(guard);
        self.notify.notify_one();
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        drop(guard);
        self.notify.notify_waiters();
    }

    async fn recv(&self) -> Option<io::Result<HostControl>> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(msg) = guard.media_reset.take() {
                    guard.activity = false;
                    return Some(Ok(msg));
                }
                if let Some(msg) = guard.displays.take() {
                    guard.activity = false;
                    return Some(Ok(msg));
                }
                if let Some(msg) = guard.cursor.take() {
                    guard.activity = false;
                    return Some(Ok(HostControl::cursor(msg)));
                }
                if let Some(msg) = guard.ctrl_alt_del_result.take() {
                    guard.activity = false;
                    return Some(Ok(msg));
                }
                if let Some(err) = guard.terminal_error.take() {
                    return Some(Err(err));
                }
                if guard.activity {
                    guard.activity = false;
                    return Some(Ok(HostControl::KeepAlive));
                }
                if guard.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

struct VideoFrameChain {
    last_sequence: Option<u64>,
    pending_keyframe: Option<Frame>,
    first_frame_deadline: Option<Instant>,
}

impl VideoFrameChain {
    fn new(now: Instant) -> Self {
        Self {
            last_sequence: None,
            pending_keyframe: None,
            first_frame_deadline: Some(now + VIDEO_IDLE),
        }
    }

    fn invalidate(&mut self) {
        self.last_sequence = None;
        self.pending_keyframe = None;
    }

    fn push(
        &mut self,
        codec: Codec,
        media_epoch: u64,
        frame: Frame,
    ) -> io::Result<Option<ViewerMediaEvent>> {
        if let Some(previous) = self.last_sequence {
            let expected = previous.saturating_add(1);
            if frame.sequence != expected {
                self.last_sequence = None;
                let got = frame.sequence;
                if frame.random_access {
                    self.pending_keyframe = Some(frame);
                }
                return Ok(Some(ViewerMediaEvent::SequenceGap {
                    media_epoch,
                    expected,
                    got,
                }));
            }
        } else {
            if !frame.random_access {
                return Ok(None);
            }
            wire::validate_first(codec, &frame)?;
        }
        self.last_sequence = Some(frame.sequence);
        self.first_frame_deadline = None;
        Ok(Some(ViewerMediaEvent::Frame { media_epoch, frame }))
    }
}

pub struct ViewerVideo {
    control_mailbox: Arc<VideoControlMailbox>,
    media_rx: mpsc::Receiver<IncomingMedia>,
    audio_cancel_error: Arc<Mutex<Option<io::ErrorKind>>>,
    current_media: Option<MediaStreamReader>,
    active_epoch: u64,
    emitted_reset_epoch: u64,
    codec: Codec,
    backend: EncoderBackend,
    width: u32,
    height: u32,
    frame_chain: VideoFrameChain,
    displays: DisplayTopology,
    _session_guard: Arc<tokio_util::sync::DropGuard>,
    _registration: Arc<ViewerRegistration>,
    _transport: ServiceTransport,
}

impl ViewerVideo {
    /// Latest host display topology known to this viewer.
    pub fn displays(&self) -> &DisplayTopology {
        &self.displays
    }

    pub fn current_media_epoch(&self) -> u64 {
        self.active_epoch
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn frame_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn encoder_backend(&self) -> Option<EncoderBackend> {
        Some(self.backend)
    }

    /// Reads the next desktop media event: a video frame, a host-driven media
    /// epoch reset (carrying the new epoch metadata without tearing down the
    /// control session), or a detected sequence gap.
    pub async fn next_event(&mut self) -> io::Result<ViewerMediaEvent> {
        let mut deadline = Instant::now() + VIDEO_IDLE;
        loop {
            let wait_until = self.frame_chain.first_frame_deadline.unwrap_or(deadline);
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(wait_until) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "desktop video stream timed out",
                    ));
                }
                control = self.control_mailbox.recv() => {
                    let Some(control) = control else {
                        let kind = self
                            .audio_cancel_error
                            .lock()
                            .ok()
                            .and_then(|guard| *guard)
                            .unwrap_or(io::ErrorKind::BrokenPipe);
                        return Err(io::Error::new(kind, "desktop control stream closed"));
                    };
                    match control {
                        Ok(HostControl::MediaReset {
                            media_epoch,
                            reason,
                            codec,
                            backend,
                            width,
                            height,
                        }) => {
                            deadline = Instant::now() + VIDEO_IDLE;
                            if media_epoch > self.active_epoch {
                                if let Some(mut old) = self.current_media.take() {
                                    old.stop(MEDIA_RESET_STOPPED);
                                }
                                self.active_epoch = media_epoch;
                                if let Some(codec) = codec {
                                    self.codec = codec;
                                }
                                if let Some(backend) = backend {
                                    self.backend = backend;
                                }
                                if let (Some(width), Some(height)) = (width, height)
                                    && wire::validate_stream_size(width, height).is_ok()
                                {
                                    self.width = width;
                                    self.height = height;
                                }
                                self.frame_chain = VideoFrameChain::new(Instant::now());
                                if media_epoch > self.emitted_reset_epoch {
                                    self.emitted_reset_epoch = media_epoch;
                                    return Ok(ViewerMediaEvent::EpochReset {
                                        media_epoch,
                                        reason: Some(reason),
                                        codec: self.codec,
                                        backend: self.backend,
                                        width: self.width,
                                        height: self.height,
                                    });
                                }
                            }
                        }
                        Ok(HostControl::KeepAlive)
                        | Ok(HostControl::AudioReset { .. })
                        | Ok(HostControl::AudioState { .. }) => {
                            deadline = Instant::now() + VIDEO_IDLE;
                        }
                        Ok(HostControl::CursorUpdate {
                            visible,
                            shape,
                            clear_shape,
                        }) => {
                            return Ok(ViewerMediaEvent::Cursor(CursorUpdate { visible, shape, clear_shape }));
                        }
                        Ok(HostControl::DisplaysUpdated {
                            displays,
                            active_display_id,
                            mode_notice,
                        }) => {
                            self.displays = DisplayTopology {
                                displays: displays.clone(),
                                active_display_id,
                                mode_notice: mode_notice.clone(),
                            };
                            return Ok(ViewerMediaEvent::DisplaysUpdated {
                                displays,
                                active_display_id,
                                mode_notice,
                            });
                        }
                        Ok(HostControl::CtrlAltDelResult { outcome, detail }) => {
                            return Ok(ViewerMediaEvent::CtrlAltDelResult { outcome, detail });
                        }
                        Ok(HostControl::Error { issue, detail }) => {
                            return Err(issue_to_io(issue, detail));
                        }
                        Err(error) => {
                            return Err(error);
                        }
                    }
                }
                incoming = self.media_rx.recv() => {
                    let Some(mut incoming) = incoming else {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "desktop media receiver closed",
                        ));
                    };
                    deadline = Instant::now() + VIDEO_IDLE;
                    if incoming.header.media_epoch < self.active_epoch {
                        incoming.reader.stop(MEDIA_RESET_STOPPED);
                        continue;
                    }
                    if incoming.header.media_epoch > self.active_epoch {
                        if let Some(mut old) = self.current_media.take() {
                            old.stop(MEDIA_RESET_STOPPED);
                        }
                        self.active_epoch = incoming.header.media_epoch;
                        self.codec = incoming.header.codec;
                        self.backend = incoming.header.backend;
                        self.width = incoming.header.width;
                        self.height = incoming.header.height;
                        self.current_media = Some(MediaStreamReader::new(
                            incoming.reader,
                            incoming._transport,
                        ));
                        self.frame_chain = VideoFrameChain::new(Instant::now());
                        if self.active_epoch > self.emitted_reset_epoch {
                            self.emitted_reset_epoch = self.active_epoch;
                            return Ok(ViewerMediaEvent::EpochReset {
                                media_epoch: self.active_epoch,
                                reason: None,
                                codec: self.codec,
                                backend: self.backend,
                                width: self.width,
                                height: self.height,
                            });
                        }
                    } else if self.current_media.is_none() {
                        let metadata_changed = (
                            incoming.header.codec,
                            incoming.header.backend,
                            incoming.header.width,
                            incoming.header.height,
                        ) != (self.codec, self.backend, self.width, self.height);
                        self.codec = incoming.header.codec;
                        self.backend = incoming.header.backend;
                        self.width = incoming.header.width;
                        self.height = incoming.header.height;
                        self.current_media = Some(MediaStreamReader::new(
                            incoming.reader,
                            incoming._transport,
                        ));
                        if metadata_changed {
                            return Ok(ViewerMediaEvent::EpochReset {
                                media_epoch: self.active_epoch,
                                reason: None,
                                codec: self.codec,
                                backend: self.backend,
                                width: self.width,
                                height: self.height,
                            });
                        }
                    } else {
                        incoming.reader.stop(MEDIA_RESET_STOPPED);
                    }
                }
                frame = async { self.frame_chain.pending_keyframe.take() },
                    if self.frame_chain.pending_keyframe.is_some() =>
                {
                    if let Some(frame) = frame
                        && let Some(event) = self.frame_chain.push(self.codec, self.active_epoch, frame)?
                    {
                        return Ok(event);
                    }
                }
                frame = async {
                    self.current_media
                        .as_mut()
                        .expect("guarded by is_some")
                        .read_frame()
                        .await
                }, if self.current_media.is_some() => {
                    match frame {
                        Ok(Some(frame)) => {
                            if let Some(event) = self.frame_chain.push(self.codec, self.active_epoch, frame)? {
                                return Ok(event);
                            }
                        }
                        Ok(None) | Err(_) => {
                            // Media stream ended or was reset by host; wait for
                            // MediaReset / replacement DesktopStreamMedia or control EOF.
                            self.current_media = None;
                            self.frame_chain.invalidate();
                        }
                    }
                }
            }
        }
    }

    /// Reads the next video frame, skipping past non-fatal epoch resets.
    pub async fn next(&mut self) -> io::Result<Frame> {
        loop {
            match self.next_event().await? {
                ViewerMediaEvent::Frame { frame, .. } => return Ok(frame),
                ViewerMediaEvent::EpochReset { .. }
                | ViewerMediaEvent::SequenceGap { .. }
                | ViewerMediaEvent::DisplaysUpdated { .. }
                | ViewerMediaEvent::Cursor(_)
                | ViewerMediaEvent::CtrlAltDelResult { .. } => {}
            }
        }
    }
}

pub struct ViewerInput {
    control_tx: DataWriter,
    datagrams: Option<ServiceDatagramSender>,
    viewer_audio_enabled: watch::Sender<bool>,
    audio_slot: Arc<audio_session::LatestAudioSlot>,
    session_id: u64,
    motion_seq: u32,
}

impl ViewerInput {
    pub fn uses_datagrams(&self) -> bool {
        self.datagrams.is_some()
    }

    pub fn disable_datagrams(&mut self) {
        self.datagrams = None;
    }

    pub fn send_raw_pointer_datagram(&self, packet: PointerDatagram) -> io::Result<()> {
        let Some(datagrams) = &self.datagrams else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        datagrams.send(&packet.encode())
    }

    pub async fn send_pointer_fallback(&mut self, x: u16, y: u16) -> io::Result<()> {
        self.control_tx
            .write_control(&ViewerControl::PointerFallback { x, y })
            .await
            .map_err(remote_stream_error)
    }

    pub async fn request_keyframe(
        &mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> io::Result<()> {
        self.send(ViewerEvent::RequestKeyframe {
            media_epoch,
            reason,
        })
        .await
    }

    /// Send live in-session streaming parameter updates over the active control
    /// stream without tearing down or re-dialing the session.
    pub async fn update_settings(&mut self, settings: StreamSettings) -> io::Result<()> {
        self.viewer_audio_enabled
            .send_replace(settings.audio_enabled);
        let _ = self.audio_slot.set_paused(!settings.audio_enabled);
        self.control_tx
            .write_control(&ViewerControl::UpdateSettings {
                codec: Some(settings.codec),
                resolution_cap: Some(settings.resolution_cap),
                target_fps: Some(settings.target_fps),
                max_bitrate: Some(settings.max_bitrate),
                host_display_mode: Some(settings.host_display_mode),
                display_id: settings.display_id,
                client_monitor_size: settings.client_monitor_size,
                constant_fps: Some(settings.constant_fps),
                audio_enabled: Some(settings.audio_enabled),
            })
            .await
            .map_err(remote_stream_error)
    }

    /// Toggle desktop audio mid-session without touching video encoder settings.
    pub async fn set_audio_enabled(&mut self, audio_enabled: bool) -> io::Result<()> {
        self.viewer_audio_enabled.send_replace(audio_enabled);
        let _ = self.audio_slot.set_paused(!audio_enabled);
        self.control_tx
            .write_control(&ViewerControl::UpdateSettings {
                codec: None,
                resolution_cap: None,
                target_fps: None,
                max_bitrate: None,
                host_display_mode: None,
                display_id: None,
                client_monitor_size: None,
                constant_fps: None,
                audio_enabled: Some(audio_enabled),
            })
            .await
            .map_err(remote_stream_error)
    }

    pub(crate) async fn release_and_finish(
        &mut self,
        held: &viewer_input::HeldControls,
    ) -> io::Result<()> {
        for event in held.releases() {
            self.send(event).await?;
        }
        self.send(ViewerEvent::ReleaseInput).await?;
        self.control_tx.finish()
    }

    pub async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        match event {
            ViewerEvent::Pointer { x, y } => {
                if let Some(datagrams) = &self.datagrams {
                    let seq = self.motion_seq.wrapping_add(1).max(1);
                    self.motion_seq = seq;
                    let packet = PointerDatagram {
                        session_id: self.session_id,
                        motion_seq: seq,
                        x,
                        y,
                    };
                    if datagrams.send(&packet.encode()).is_ok() {
                        return Ok(());
                    }
                    self.datagrams = None;
                }
                self.control_tx
                    .write_control(&ViewerControl::PointerFallback { x, y })
                    .await
                    .map_err(remote_stream_error)
            }
            ViewerEvent::Presented {
                media_epoch,
                sequence,
            } => self
                .control_tx
                .write_control(&ViewerControl::Presented {
                    media_epoch,
                    sequence,
                })
                .await
                .map_err(remote_stream_error),
            ViewerEvent::RequestKeyframe {
                media_epoch,
                reason,
            } => self
                .control_tx
                .write_control(&ViewerControl::RequestKeyframe {
                    media_epoch,
                    reason,
                })
                .await
                .map_err(remote_stream_error),
            ViewerEvent::Button { button, down } => self
                .control_tx
                .write_control(&ViewerControl::Button { button, down })
                .await
                .map_err(remote_stream_error),
            ViewerEvent::Key { usage, down } => self
                .control_tx
                .write_control(&ViewerControl::Key { usage, down })
                .await
                .map_err(remote_stream_error),
            ViewerEvent::Wheel { delta } => self
                .control_tx
                .write_control(&ViewerControl::Wheel { delta })
                .await
                .map_err(remote_stream_error),
            ViewerEvent::ReleaseInput => self
                .control_tx
                .write_control(&ViewerControl::ReleaseInput)
                .await
                .map_err(remote_stream_error),
            ViewerEvent::SendCtrlAltDel => self
                .control_tx
                .write_control(&ViewerControl::SendCtrlAltDel)
                .await
                .map_err(remote_stream_error),
            ViewerEvent::KeepAlive => self
                .control_tx
                .write_control(&ViewerControl::KeepAlive)
                .await
                .map_err(remote_stream_error),
        }
    }
}

struct ViewerChannels {
    media: mpsc::Sender<IncomingMedia>,
    audio: Arc<audio_session::LatestAudioSlot>,
}

pub(crate) struct Provider {
    state: Mutex<State>,
    viewers: Mutex<BTreeMap<(VerifyingKey, u64), ViewerChannels>>,
    released: watch::Sender<u64>,
}

impl Default for Provider {
    fn default() -> Self {
        let (released, _) = watch::channel(0);
        Self {
            state: Mutex::default(),
            viewers: Mutex::default(),
            released,
        }
    }
}

#[derive(Default)]
struct State {
    host: Option<InstalledHost>,
    access: Option<ServiceAccess>,
    active: Option<Active>,
    last_issue: Option<(StreamIssue, IssueTime)>,
}

#[derive(Clone)]
struct InstalledHost {
    provider: Arc<dyn DesktopStreamHost>,
}

struct Active {
    peer: VerifyingKey,
    transport: ServiceTransport,
    cancel: CancellationToken,
    encoder: Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
    audio: Arc<Mutex<Option<(AudioHostState, bool)>>>,
    motion_fence: Option<Arc<MotionFence>>,
}

impl Active {
    fn revoke(&self) {
        self.cancel.cancel();
        self.transport
            .abort(STOP_DENIED, b"desktop stream access revoked");
    }

    fn handoff(&self) {
        self.cancel.cancel();
        self.transport
            .abort(STOP_RESTART, b"desktop stream handed off to new session");
    }
}

pub(crate) struct SessionLease(Arc<Provider>);

impl Drop for SessionLease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = None;
        let _ = self.0.released.send_modify(|count| *count += 1);
    }
}

fn persisted_master_enabled(access: &ServiceAccess) -> bool {
    access.member(access.local)
        && access
            .ledger
            .declaration(access.local, Service::DesktopStream)
            .is_some_and(|declaration| declaration.enabled)
}

fn persisted_allowed_members(access: &ServiceAccess) -> BTreeSet<VerifyingKey> {
    if !access.member(access.local) {
        return BTreeSet::new();
    }
    let rule = access
        .ledger
        .rule(access.local, Service::DesktopStream)
        .rule;
    rule.allowed
        .into_iter()
        .filter(|peer| *peer != access.local && access.member(*peer) && !rule.denied.contains(peer))
        .collect()
}

fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    if !access.member(access.local) || !access.member(peer) || peer == access.local {
        return false;
    }
    let rule = access
        .ledger
        .rule(access.local, Service::DesktopStream)
        .rule;
    if !rule.allowed.contains(&peer) || rule.denied.contains(&peer) {
        return false;
    }
    access
        .ledger
        .declaration(access.local, Service::DesktopStream)
        .is_some_and(|declaration| {
            declaration.capable
                && declaration.enabled
                && access.declaration_is_current(&declaration)
        })
}

impl Provider {
    pub(crate) fn status(
        &self,
        classify: impl Fn(&iroh::TransportAddr) -> Option<MemberPathKind>,
    ) -> DesktopStreamStatus {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active_encoder = state
            .active
            .as_ref()
            .and_then(|active| *active.encoder.lock().unwrap_or_else(|e| e.into_inner()));
        let active_audio = state
            .active
            .as_ref()
            .and_then(|active| *active.audio.lock().unwrap_or_else(|e| e.into_inner()));
        let enabled = state.access.as_ref().is_some_and(persisted_master_enabled);
        let allowed = state
            .access
            .as_ref()
            .map(persisted_allowed_members)
            .unwrap_or_default();
        DesktopStreamStatus {
            enabled,
            host_ready: state.host.is_some(),
            allowed,
            viewer: state.active.as_ref().map(|active| active.peer),
            encoder: active_encoder.map(|(codec, _)| codec),
            encoder_backend: active_encoder.and_then(|(_, backend)| backend),
            route: state
                .active
                .as_ref()
                .and_then(|active| active.transport.member_connection())
                .and_then(|connection| {
                    connection
                        .paths()
                        .iter()
                        .find(|path| path.is_selected())
                        .and_then(|path| classify(path.remote_addr()))
                }),
            audio_state: active_audio.map(|(audio_state, _)| audio_state),
            host_muted: active_audio.is_some_and(|(_, muted)| muted),
            last_issue: state.last_issue.map(|(issue, _)| issue),
            last_issue_at: state.last_issue.map(|(_, at)| at),
        }
    }

    pub(crate) fn host_ready(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host
            .is_some()
    }

    /// Revokes the active session and waits until its host worker has released
    /// capture and restored any changed display mode, so shutdown never leaves
    /// a viewer-driven resolution behind. Bounded by [`CLOSE_BUDGET`].
    pub(crate) async fn close(&self) {
        // Stop accepting viewers first so none can attach while shutdown waits
        // for the active session to release capture.
        let stopped_host = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host
            .take();
        drop(stopped_host);
        let mut released = self.released.subscribe();
        let deadline = tokio::time::Instant::now() + CLOSE_BUDGET;
        loop {
            released.borrow_and_update();
            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match &state.active {
                    None => return,
                    Some(active) => {
                        if !active.cancel.is_cancelled() {
                            active.revoke();
                        }
                    }
                }
            }
            if !matches!(
                tokio::time::timeout_at(deadline, released.changed()).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    }

    pub(crate) fn persisted_enabled(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.host.is_some() || state.access.as_ref().is_some_and(persisted_master_enabled)
    }

    fn set_host(&self, host: Option<InstalledHost>, access: Arc<ServiceAccess>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if host.is_none()
            && let Some(active) = &state.active
        {
            active.revoke();
        }
        state.access = Some(access.as_ref().clone());
        state.host = host;
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &state.active
            && !permitted(access, active.peer)
            && !active.cancel.is_cancelled()
        {
            active.revoke();
            state.last_issue = Some((StreamIssue::Denied, IssueTime::now()));
        }
        state.access = Some(access.clone());
    }

    fn register_viewer(
        self: &Arc<Self>,
        peer: VerifyingKey,
        session_id: u64,
    ) -> (
        Arc<ViewerRegistration>,
        mpsc::Receiver<IncomingMedia>,
        Arc<audio_session::LatestAudioSlot>,
    ) {
        let (media_tx, media_rx) = mpsc::channel(8);
        let audio_slot = Arc::new(audio_session::LatestAudioSlot::new());
        self.viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (peer, session_id),
                ViewerChannels {
                    media: media_tx,
                    audio: audio_slot.clone(),
                },
            );
        (
            Arc::new(ViewerRegistration {
                provider: self.clone(),
                key: (peer, session_id),
            }),
            media_rx,
            audio_slot,
        )
    }

    fn unregister_viewer(&self, key: (VerifyingKey, u64)) {
        if let Some(channels) = self
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            channels.audio.close();
        }
    }

    pub(crate) fn receive_datagram(&self, peer_id: EndpointId, packet: Bytes) {
        let Some(parsed) = PointerDatagram::decode(&packet) else {
            return;
        };
        let fence = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .active
                .as_ref()
                .and_then(|active| active.motion_fence.clone())
        };
        if let Some(fence) = fence {
            fence.on_datagram(*peer_id.as_bytes(), parsed);
        }
    }

    pub(crate) async fn receive_media(self: &Arc<Self>, transport: ServiceTransport) {
        let Ok(peer) = VerifyingKey::from_bytes(transport.remote_id().as_bytes()) else {
            transport.abort(STOP_DENIED, b"invalid desktop media peer");
            return;
        };
        let Ok(data) = transport.stream(false).await else {
            return;
        };
        let (_writer, mut reader) = data.split();
        let Ok(Ok(header)) =
            tokio::time::timeout(MEDIA_HEADER_TIMEOUT, wire::read_media_header(&mut reader)).await
        else {
            reader.stop(MEDIA_RESET_STOPPED);
            return;
        };
        let sender = self
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(peer, header.session_id))
            .map(|channels| channels.media.clone());
        let Some(sender) = sender else {
            reader.stop(MEDIA_RESET_STOPPED);
            return;
        };
        if sender
            .send(IncomingMedia {
                header,
                reader,
                _transport: transport,
            })
            .await
            .is_err()
        {
            // Viewer already closed; reader dropped cleanly.
        }
    }

    pub(crate) async fn receive_audio(self: &Arc<Self>, transport: ServiceTransport) {
        let Ok(peer) = VerifyingKey::from_bytes(transport.remote_id().as_bytes()) else {
            transport.abort(STOP_DENIED, b"invalid desktop audio peer");
            return;
        };
        let Ok(data) = transport.stream(false).await else {
            return;
        };
        let (_writer, mut reader) = data.split();
        let Ok(Ok(header)) =
            tokio::time::timeout(MEDIA_HEADER_TIMEOUT, wire::read_audio_header(&mut reader)).await
        else {
            reader.stop(AUDIO_RESET_STOPPED);
            return;
        };
        let audio_slot = self
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(peer, header.session_id))
            .map(|channels| channels.audio.clone());
        let Some(audio_slot) = audio_slot else {
            reader.stop(AUDIO_RESET_STOPPED);
            return;
        };
        // Non-blocking latest-wins admission: never awaits the viewer or stalls
        // shared native_member_services stream slots.
        let _ = audio_slot.push(audio_session::IncomingAudio {
            header,
            reader,
            transport,
        });
    }

    async fn claim_or_handoff(
        self: &Arc<Self>,
        peer: VerifyingKey,
        transport: &ServiceTransport,
    ) -> Result<
        (
            InstalledHost,
            CancellationToken,
            Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
            Arc<Mutex<Option<(AudioHostState, bool)>>>,
            Arc<SessionLease>,
        ),
        u32,
    > {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut released = self.released.subscribe();
        loop {
            let need_wait = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state
                    .access
                    .as_ref()
                    .is_some_and(|access| permitted(access, peer))
                {
                    return Err(STOP_DENIED);
                }
                if state.host.is_none() {
                    return Err(STOP_DENIED);
                }
                if let Some(active) = &state.active {
                    if active.peer != peer {
                        return Err(STOP_BUSY);
                    }
                    if !active.cancel.is_cancelled() {
                        active.handoff();
                    }
                    released.borrow_and_update();
                    true
                } else {
                    let host = state.host.clone().ok_or(STOP_DENIED)?;
                    let cancel = CancellationToken::new();
                    let encoder = Arc::new(Mutex::new(None));
                    let audio = Arc::new(Mutex::new(None));
                    state.last_issue = None;
                    state.active = Some(Active {
                        peer,
                        transport: transport.clone(),
                        cancel: cancel.clone(),
                        encoder: encoder.clone(),
                        audio: audio.clone(),
                        motion_fence: None,
                    });
                    return Ok((
                        host,
                        cancel,
                        encoder,
                        audio,
                        Arc::new(SessionLease(self.clone())),
                    ));
                }
            };
            if need_wait
                && tokio::time::timeout_at(deadline, released.changed())
                    .await
                    .is_err()
            {
                return Err(STOP_BUSY);
            }
        }
    }

    pub(crate) async fn receive(self: &Arc<Self>, transport: ServiceTransport) {
        let Some(connection) = transport.member_connection() else {
            transport.abort(STOP_DENIED, b"desktop stream requires a member connection");
            return;
        };
        let peer = match VerifyingKey::from_bytes(transport.remote_id().as_bytes()) {
            Ok(peer) => peer,
            Err(_) => {
                transport.abort(STOP_DENIED, b"desktop stream unauthorized or unavailable");
                return;
            }
        };
        let (host, cancel, encoder, audio_status, _lease) =
            match self.claim_or_handoff(peer, &transport).await {
                Ok(session) => session,
                Err(code) => {
                    transport.abort(code, b"desktop stream unauthorized or unavailable");
                    return;
                }
            };
        let request = async {
            let data = transport.stream(false).await?;
            let (mut control_tx, mut control_rx) = data.split();
            let hello: ClientHello =
                tokio::time::timeout(OPEN_TIMEOUT, control_rx.read_control()).await??;
            if hello.version != PROTOCOL_VERSION || hello.session_id == 0 {
                let _ = control_tx
                    .write_control(&HostHandshake::Rejected {
                        issue: StreamIssue::InvalidMedia,
                        detail: "unsupported desktop stream protocol version or session id".into(),
                    })
                    .await;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "desktop stream protocol is not supported by this host",
                ));
            }
            let (motion_tx, motion_rx) = mpsc::channel(64);
            let motion_fence = Arc::new(MotionFence::new(
                *transport.remote_id().as_bytes(),
                hello.session_id,
                motion_tx,
            ));
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = state.active.as_mut() {
                    active.motion_fence = Some(motion_fence.clone());
                }
            }
            let initial_settings = hello.stream_settings();
            let (settings_tx, _settings_rx) = watch::channel(initial_settings);
            let (ready_tx, _ready_rx) = watch::channel(false);
            let (control_out_tx, control_out_rx) = mpsc::channel(64);
            let session_done = cancel.child_token();
            Ok::<_, io::Error>(HostSession {
                control_tx,
                control_out_tx: audio_session::HostControlSender::new(control_out_tx),
                control_out_rx,
                control_rx,
                connection,
                session_id: hello.session_id,
                codec: hello.codec,
                initial_settings,
                settings_tx,
                cancel: cancel.clone(),
                session_done,
                ready_tx,
                encoder,
                motion_fence,
                motion_rx,
                keyframe_requested: Arc::new(AtomicBool::new(false)),
                backlog_signal: BacklogSignal::default(),
                media_backlog_resets: Arc::new(AtomicU64::new(0)),
                backlog_budget: DEFAULT_BACKLOG_BUDGET,
                topology: DisplayTopology::default(),
                initial_audio_state: AudioHostState::Unavailable,
                initial_host_muted: false,
                audio_status,
                sas_dispatcher: Some(Arc::new(HostSasAdapter(host.provider.clone()))),
                #[cfg(windows)]
                lease: _lease.clone(),
            })
        };
        let request = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = transport.peer_end() => return,
            result = request => result,
        };
        let result = match request {
            Ok(session) => {
                let run = host.provider.serve(session.codec, session);
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    result = &mut run => result,
                    _ = cancel.cancelled() => {
                        let _ = run.await;
                        return;
                    }
                    _ = transport.peer_end() => {
                        cancel.cancel();
                        let _ = run.await;
                        return;
                    }
                }
            }
            Err(error) => Err(error),
        };
        if cancel.is_cancelled() {
            return;
        }
        let (code, issue) = match result {
            Ok(()) => (STOP_RESTART, None),
            Err(error) => {
                let issue = match error.kind() {
                    io::ErrorKind::NotFound => StreamIssue::NoDisplay,
                    io::ErrorKind::Unsupported => StreamIssue::Hardware,
                    io::ErrorKind::InvalidData => StreamIssue::InvalidMedia,
                    _ if stream_issue_from_io(&error) == StreamIssue::Interrupted => {
                        StreamIssue::Interrupted
                    }
                    _ => StreamIssue::HostFailed,
                };
                if issue != StreamIssue::Interrupted {
                    eprintln!("Windows desktop sharing stopped: {error}");
                }
                let code = match issue {
                    StreamIssue::Interrupted => STOP_RESTART,
                    StreamIssue::Hardware => STOP_HARDWARE,
                    StreamIssue::NoDisplay => STOP_NO_DISPLAY,
                    StreamIssue::InvalidMedia => STOP_INVALID_MEDIA,
                    _ => STOP_HOST_ERROR,
                };
                (code, Some(issue))
            }
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() {
                return;
            }
            state.last_issue = issue.map(|issue| (issue, IssueTime::now()));
            transport.abort(code, b"desktop stream stopped");
        }
    }
}

impl NativeClient {
    pub fn desktop_stream_status(&self) -> DesktopStreamStatus {
        let runtime = self.runtime();
        runtime
            .desktop_stream
            .status(runtime.resources.member_path_classifier())
    }

    /// Persist the host master toggle (`Service::DesktopStream` declaration).
    ///
    /// Turning OFF disconnects any active viewer, rejects new incoming sessions,
    /// and preserves `rule.allowed`. Turning ON attaches `host` and immediately
    /// accepts peers in `rule.allowed`.
    pub async fn set_desktop_stream_host_enabled(
        &self,
        enabled: bool,
        host: Option<Arc<dyn DesktopStreamHost>>,
    ) -> Result<(), ClientError> {
        if enabled && host.is_none() {
            return Err("enabling desktop stream host requires a capture provider".into());
        }
        self.update_desktop_stream_policy(move |access, _| {
            if !access.member(access.local) {
                return Err("desktop sharing requires a member node".into());
            }
            let service = Service::DesktopStream;
            let action = access
                .declaration_change(service, enabled, enabled)
                .or_else(|| access.refresh_declaration(service, enabled, enabled));
            let installed = if enabled {
                Some(host.map(|provider| InstalledHost { provider }))
            } else {
                Some(None)
            };
            Ok((action.into_iter().collect(), installed))
        })
        .await
    }

    /// Persistently add or remove a member in the `Service::DesktopStream`
    /// allowlist (`ServiceRule { members: false, guests: false, allowed, denied }`).
    ///
    /// Revoking an actively viewing member immediately disconnects that viewer
    /// and releases held inputs.
    pub async fn set_desktop_stream_member_allowed(
        &self,
        peer: VerifyingKey,
        allowed: bool,
    ) -> Result<(), ClientError> {
        self.update_desktop_stream_policy(move |access, _| {
            if !access.member(access.local)
                || (allowed && (peer == access.local || !access.member(peer)))
            {
                return Err("desktop sharing requires another admitted member".into());
            }
            let service = Service::DesktopStream;
            let current = access.ledger.rule(access.local, service);
            let mut rule = ServiceRule {
                members: false,
                guests: false,
                allowed: current.rule.allowed.clone(),
                denied: current.rule.denied.clone(),
            };
            if allowed {
                rule.denied.remove(&peer);
                rule.allowed.insert(peer);
            } else {
                rule.allowed.remove(&peer);
            }
            let mut actions = Vec::new();
            if current.rule != rule {
                actions.push(ServiceAction::SetRule {
                    provider: access.local,
                    service,
                    previous: current.revision,
                    rule,
                });
            }
            Ok((actions, None))
        })
        .await
    }

    /// Restore `InstalledHost` on startup when the persisted service policy has
    /// the desktop stream host master toggle enabled.
    pub async fn restore_desktop_stream_host(
        &self,
        host: Arc<dyn DesktopStreamHost>,
    ) -> Result<bool, ClientError> {
        let restored = Arc::new(AtomicBool::new(false));
        let restored_flag = restored.clone();
        self.update_desktop_stream_policy(move |access, _| {
            if !persisted_master_enabled(access) {
                return Ok((Vec::new(), None));
            }
            let service = Service::DesktopStream;
            let action = access
                .declaration_change(service, true, true)
                .or_else(|| access.refresh_declaration(service, true, true));
            restored_flag.store(true, Ordering::Release);
            Ok((
                action.into_iter().collect(),
                Some(Some(InstalledHost { provider: host })),
            ))
        })
        .await?;
        Ok(restored.load(Ordering::Acquire))
    }

    async fn update_desktop_stream_policy(
        &self,
        prepare: impl FnOnce(
            &ServiceAccess,
            bool,
        )
            -> Result<(Vec<ServiceAction>, Option<Option<InstalledHost>>), ClientError>
        + Send
        + 'static,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let commits = runtime.removal_commits.clone();
        commits
            .spawn(async move {
                let _writer = NativeServices::lock_policy_writer(&runtime.services).await;
                runtime.require_ready()?;
                let (pending, host) = {
                    let node = runtime.node.lock().await;
                    let services = runtime.services.lock().await;
                    let access = services.access_shared(&node)?;
                    let (actions, host) = prepare(&access, runtime.desktop_stream.host_ready())?;
                    (
                        services.prepare_policy_update(&node, &access, actions)?,
                        host,
                    )
                };
                let saved = if let Some((path, records)) = pending {
                    Some(
                        tokio::task::spawn_blocking(move || {
                            crate::native_files::write_private_atomic(
                                &path,
                                &serde_json::to_vec(&records)?,
                            )?;
                            Ok::<_, ClientError>(records)
                        })
                        .await??,
                    )
                } else {
                    None
                };
                if saved.is_some() || host.is_some() {
                    let node = runtime.node.lock().await;
                    let mut services = runtime.services.lock().await;
                    let access = match saved {
                        Some(records) => {
                            services.publish_saved_policy(&node, &runtime.files, records)?
                        }
                        None => services.access_shared(&node)?,
                    };
                    if let Some(host) = host {
                        runtime.desktop_stream.set_host(host, access);
                    }
                }
                Ok(())
            })
            .await?
    }

    pub async fn open_desktop_stream(
        &self,
        peer: EndpointId,
        codec: Codec,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_with_settings_at(
            EndpointAddr::new(peer),
            StreamSettings::with_codec(codec),
        )
        .await
    }

    pub async fn open_desktop_stream_at(
        &self,
        target: EndpointAddr,
        codec: Codec,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_with_settings_at(target, StreamSettings::with_codec(codec))
            .await
    }

    pub async fn open_desktop_stream_with_settings(
        &self,
        peer: EndpointId,
        settings: StreamSettings,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_with_settings_at(EndpointAddr::new(peer), settings)
            .await
    }

    pub async fn open_desktop_stream_with_settings_at(
        &self,
        target: EndpointAddr,
        settings: StreamSettings,
    ) -> Result<Viewer, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let peer_key = VerifyingKey::from_bytes(target.id.as_bytes())?;
        let session_id = loop {
            let id = rand::random::<u64>();
            if id != 0 {
                break id;
            }
        };
        let (registration, media_rx, audio_slot) =
            runtime.desktop_stream.register_viewer(peer_key, session_id);
        let transport = runtime
            .resources
            .connect_service(target, MemberService::DesktopStream)
            .await?;
        let datagrams = transport.datagram_sender(POINTER_DATAGRAM_BYTES);
        let data = transport.stream(true).await?;
        let (mut control_tx, mut control_rx) = data.split();

        let hello = ClientHello {
            version: PROTOCOL_VERSION,
            session_id,
            codec: settings.codec,
            resolution_cap: settings.resolution_cap,
            target_fps: settings.target_fps,
            max_bitrate: settings.max_bitrate,
            host_display_mode: settings.host_display_mode,
            display_id: settings.display_id,
            client_monitor_size: settings.client_monitor_size,
            constant_fps: settings.constant_fps,
            audio_enabled: settings.audio_enabled,
        };
        let ready = tokio::time::timeout(OPEN_TIMEOUT, async {
            control_tx
                .write_control(&hello)
                .await
                .map_err(remote_stream_error)?;
            let response: HostHandshake = control_rx
                .read_control_limited(wire::HOST_CONTROL_BYTES)
                .await
                .map_err(remote_stream_error)?;
            match response {
                HostHandshake::Ready(ready) => {
                    wire::validate_host_ready(session_id, settings.codec, &ready)?;
                    Ok::<_, io::Error>(ready)
                }
                HostHandshake::Rejected { issue, detail } => Err(issue_to_io(issue, detail)),
            }
        })
        .await??;

        let displays = DisplayTopology {
            displays: ready.displays.clone(),
            active_display_id: ready.active_display_id,
            mode_notice: ready.mode_notice.clone(),
        };
        let video_control_mailbox = VideoControlMailbox::new();
        let audio_control = Arc::new(audio_session::AudioControlMailbox::default());
        let (viewer_audio_enabled_tx, viewer_audio_enabled_rx) =
            watch::channel(settings.audio_enabled);
        let session_alive = CancellationToken::new();
        let session_guard = Arc::new(session_alive.clone().drop_guard());
        let audio_cancel = CancellationToken::new();
        let audio_cancel_error = Arc::new(Mutex::new(None));

        // Session-scoped control demultiplexer: continuously delivers AudioReset / AudioState
        // directly to AudioStreamReceiver even when ViewerVideo is idle/unpolled, and never
        // drops DisplaysUpdated / MediaReset / CursorUpdate / terminal errors.
        {
            let demux_alive = session_alive.clone();
            let demux_audio_cancel = audio_cancel.clone();
            let demux_audio_error = audio_cancel_error.clone();
            let demux_video_mailbox = video_control_mailbox.clone();
            let demux_audio_control = audio_control.clone();
            let demux_audio_slot = audio_slot.clone();
            let demux_viewer_audio_enabled = viewer_audio_enabled_rx.clone();
            tokio::spawn(async move {
                loop {
                    let incoming = tokio::select! {
                        biased;
                        _ = demux_alive.cancelled() => {
                            demux_video_mailbox.close();
                            break;
                        }
                        res = control_rx.read_control_limited::<HostControl>(wire::HOST_CONTROL_BYTES) => res,
                    };
                    match incoming {
                        Ok(HostControl::AudioReset {
                            audio_epoch,
                            reason,
                        }) => {
                            let event = audio_session::AudioControlEvent::Reset {
                                audio_epoch,
                                reason,
                            };
                            audio_session::apply_demux_audio_control(
                                &demux_audio_slot,
                                event,
                                *demux_viewer_audio_enabled.borrow(),
                            );
                            demux_audio_control.push(event);
                            demux_video_mailbox.note_activity();
                        }
                        Ok(HostControl::AudioState { state, host_muted }) => {
                            let event = audio_session::AudioControlEvent::State {
                                state,
                                host_muted,
                            };
                            audio_session::apply_demux_audio_control(
                                &demux_audio_slot,
                                event,
                                *demux_viewer_audio_enabled.borrow(),
                            );
                            demux_audio_control.push(event);
                            demux_video_mailbox.note_activity();
                        }
                        Ok(HostControl::Error { issue, detail }) => {
                            let err = issue_to_io(issue, detail);
                            if let Ok(mut guard) = demux_audio_error.lock() {
                                *guard = Some(err.kind());
                            }
                            demux_audio_cancel.cancel();
                            demux_video_mailbox.push_error(err);
                            break;
                        }
                        Ok(other) => {
                            demux_video_mailbox.push_control(other);
                        }
                        Err(error) => {
                            let err = remote_stream_error(error);
                            if let Ok(mut guard) = demux_audio_error.lock() {
                                *guard = Some(err.kind());
                            }
                            demux_audio_cancel.cancel();
                            demux_video_mailbox.push_error(err);
                            break;
                        }
                    }
                }
            });
        }

        let audio = AudioStreamReceiver::new(
            session_id,
            ready.audio_epoch,
            ready.audio_state,
            ready.host_muted,
            audio_slot.clone(),
            audio_control,
            viewer_audio_enabled_rx,
            audio_cancel,
            audio_cancel_error.clone(),
            transport.clone(),
            session_guard.clone(),
            registration.clone(),
        );
        let video = ViewerVideo {
            control_mailbox: video_control_mailbox,
            media_rx,
            audio_cancel_error,
            current_media: None,
            active_epoch: ready.media_epoch,
            emitted_reset_epoch: ready.media_epoch,
            codec: ready.codec,
            backend: ready.backend,
            width: ready.width,
            height: ready.height,
            frame_chain: VideoFrameChain::new(Instant::now()),
            displays: displays.clone(),
            _session_guard: session_guard,
            _registration: registration,
            _transport: transport.clone(),
        };
        let input = ViewerInput {
            control_tx,
            datagrams,
            viewer_audio_enabled: viewer_audio_enabled_tx,
            audio_slot,
            session_id,
            motion_seq: 0,
        };
        Ok(Viewer {
            session_id,
            media_epoch: ready.media_epoch,
            audio_epoch: ready.audio_epoch,
            audio_state: ready.audio_state,
            host_muted: ready.host_muted,
            codec: ready.codec,
            video,
            input,
            audio: Some(audio),
            transport,
            encoder_backend: ready.backend,
            frame_size: (ready.width, ready.height),
            displays,
        })
    }
}

const SAS_COOLDOWN: Duration = Duration::from_millis(500);

/// Bounded non-blocking mailbox for `HostControl::CtrlAltDelResult`.
/// Producers never block and a full general control queue can never drop SAS feedback.
#[derive(Default)]
struct SasResultSlot {
    queue: Mutex<std::collections::VecDeque<HostControl>>,
    notify: Notify,
}

impl SasResultSlot {
    const MAX_QUEUED: usize = 8;

    fn put(&self, msg: HostControl) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.len() >= Self::MAX_QUEUED {
            queue.pop_front();
        }
        queue.push_back(msg);
        drop(queue);
        self.notify.notify_one();
    }

    async fn recv(&self) -> HostControl {
        loop {
            if let Some(msg) = self
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
            {
                return msg;
            }
            self.notify.notified().await;
        }
    }
}

struct SasDispatchGate {
    in_flight: AtomicBool,
    last_started: Mutex<Option<Instant>>,
    cooldown: Duration,
}

struct SasInFlightGuard {
    gate: Arc<SasDispatchGate>,
}

impl Drop for SasInFlightGuard {
    fn drop(&mut self) {
        self.gate.in_flight.store(false, Ordering::Release);
    }
}

impl SasDispatchGate {
    fn new(cooldown: Duration) -> Self {
        Self {
            in_flight: AtomicBool::new(false),
            last_started: Mutex::new(None),
            cooldown,
        }
    }

    fn try_acquire(self: &Arc<Self>, now: Instant) -> Option<SasInFlightGuard> {
        let mut last = self.last_started.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|prev| now.saturating_duration_since(prev) < self.cooldown) {
            return None;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        *last = Some(now);
        Some(SasInFlightGuard { gate: self.clone() })
    }
}

#[cfg(test)]
mod ctrl_alt_del_tests {
    use super::*;

    struct DummyHost;

    impl DesktopStreamHost for DummyHost {
        fn serve(
            &self,
            _codec: Codec,
            _session: HostSession,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn default_host_send_ctrl_alt_del_reports_unavailable() {
        let host = DummyHost;
        let (outcome, detail) = host.send_ctrl_alt_del();
        assert_eq!(outcome, CtrlAltDelOutcome::Unavailable);
        assert!(detail.is_some());
    }

    #[tokio::test]
    async fn video_control_mailbox_delivers_ctrl_alt_del_result_non_fatally() {
        let mailbox = VideoControlMailbox::new();
        mailbox.push_control(HostControl::CtrlAltDelResult {
            outcome: CtrlAltDelOutcome::PolicyBlocked,
            detail: Some("policy disabled".into()),
        });
        let received = mailbox
            .recv()
            .await
            .expect("mailbox open")
            .expect("non-fatal result");
        assert_eq!(
            received,
            HostControl::CtrlAltDelResult {
                outcome: CtrlAltDelOutcome::PolicyBlocked,
                detail: Some("policy disabled".into()),
            }
        );
    }

    #[tokio::test]
    async fn sas_result_slot_never_drops_latest_feedback() {
        let slot = SasResultSlot::default();
        for idx in 0..SasResultSlot::MAX_QUEUED {
            slot.put(HostControl::CtrlAltDelResult {
                outcome: CtrlAltDelOutcome::PolicyBlocked,
                detail: Some(format!("queued-{idx}")),
            });
        }
        slot.put(HostControl::CtrlAltDelResult {
            outcome: CtrlAltDelOutcome::Sent,
            detail: None,
        });
        let mut drained = Vec::new();
        for _ in 0..SasResultSlot::MAX_QUEUED {
            drained.push(slot.recv().await);
        }
        assert_eq!(
            drained.first(),
            Some(&HostControl::CtrlAltDelResult {
                outcome: CtrlAltDelOutcome::PolicyBlocked,
                detail: Some("queued-1".into()),
            })
        );
        assert_eq!(
            drained.last(),
            Some(&HostControl::CtrlAltDelResult {
                outcome: CtrlAltDelOutcome::Sent,
                detail: None,
            })
        );
    }

    #[test]
    fn sas_dispatch_gate_enforces_single_in_flight_and_cooldown() {
        let gate = Arc::new(SasDispatchGate::new(Duration::from_millis(500)));
        let t0 = Instant::now();
        let guard = gate.try_acquire(t0).expect("first acquire succeeds");
        assert!(
            gate.try_acquire(t0 + Duration::from_secs(1)).is_none(),
            "in-flight request must reject overlapping acquire even after cooldown"
        );
        drop(guard);
        assert!(
            gate.try_acquire(t0 + Duration::from_millis(200)).is_none(),
            "repeat inside cooldown must be coalesced"
        );
        assert!(
            gate.try_acquire(t0 + Duration::from_millis(500)).is_some(),
            "acquire after cooldown and completion must succeed"
        );
    }

    #[test]
    fn motion_fence_handles_u32_motion_seq_wraparound_and_epoch_reset() {
        let peer = [7u8; 32];
        let (tx, mut rx) = mpsc::channel(8);
        let fence = MotionFence::new(peer, 42, tx);

        // Input rejected until epoch 1 first frame is sent and presented.
        assert!(!fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: 1,
                x: 10,
                y: 20,
            },
        ));
        fence.mark_first_frame_sent(1);
        assert!(fence.mark_presented(1));

        // Sequence 0 is always invalid.
        assert!(!fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: 0,
                x: 1,
                y: 2,
            },
        ));

        // Wraparound u32::MAX -> 1 -> 2 must be accepted while duplicates and
        // stale pre-wrap packets are rejected.
        assert!(fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: u32::MAX - 1,
                x: 100,
                y: 200,
            },
        ));
        assert!(fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: u32::MAX,
                x: 101,
                y: 201,
            },
        ));
        assert!(fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: 1,
                x: 102,
                y: 202,
            },
        ));
        assert!(!fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: 1,
                x: 999,
                y: 999,
            },
        ));
        assert!(!fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: u32::MAX,
                x: 999,
                y: 999,
            },
        ));
        assert!(fence.on_datagram(
            peer,
            PointerDatagram {
                session_id: 42,
                motion_seq: 2,
                x: 103,
                y: 203,
            },
        ));
        assert_eq!(rx.try_recv().ok(), Some((100, 200)));
        assert_eq!(rx.try_recv().ok(), Some((101, 201)));
        assert_eq!(rx.try_recv().ok(), Some((102, 202)));
        assert_eq!(rx.try_recv().ok(), Some((103, 203)));

        // Epoch reset closes the input fence until epoch 2 is sent and presented.
        fence.begin_reset(2);
        assert!(!fence.is_input_ready());
        assert!(!fence.mark_presented(1));
        assert!(!fence.mark_presented(2));
        fence.mark_first_frame_sent(2);
        assert!(fence.mark_presented(2));
        assert!(fence.is_input_ready());
    }
}

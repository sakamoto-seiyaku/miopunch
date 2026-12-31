//! Persistent-authorization, four-channel low-latency desktop stream over the
//! admitted member QUIC connection.
//!
//! Capture uses event-driven DWM-native pacing with optional `constant_fps` GPU
//! snapshot repeat cadence (no blind periodic polling).
//!
//! Channels (all prioritized above batch services at QUIC priority 0):
//! 1. Control stream (`MemberService::DesktopStream`, QUIC priority 3): versioned
//!    handshake, `Presented`, `RequestKeyframe`, `MediaReset`, `AudioReset`,
//!    audio state, reliable input, leases and session heartbeat.
//! 2. Versioned `b"DS"` absolute motion / touch snapshots over QUIC DATAGRAM,
//!    fenced by the last reliable input sequence, with control-stream fallback.
//! 3. Resettable audio stream (`MemberService::DesktopStreamAudio`, QUIC
//!    priority 2): host-opened per `audio_epoch` stream carrying 16-byte header
//!    + framed Opus packets / silence heartbeats; reset on send backlog (`150 ms`)
//!    independently from video `media_epoch`.
//! 4. Resettable video media stream (`MemberService::DesktopStreamMedia`, QUIC
//!    priority 1): host-opened per `media_epoch` stream carrying 25-byte header
//!    + framed access units; reset on send backlog (`200–320 ms` RTT-adaptive)
//!    or keyframe request while keeping the control and audio streams alive.
pub use miocube_types::desktop_stream::{
    CtrlAltDelFeedback, EncoderLabel, IssueTime, ViewerEvent, ViewerPhase, ViewerStatus,
};

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
#[cfg(test)]
use iroh::endpoint::{ReadError, WriteError};
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{MemberConnection, MemberStreamLease},
};
use miocube_core::transport_flow::{FlowEnd, classify_error};
use p2panda_core::VerifyingKey;
use tokio::{
    sync::{Notify, mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    data_stream::{DataReader, DataStream, DataWriter},
    desktop_stream_wire::{
        self as wire, HostControl, HostHandshake, HostReady, MEDIA_RESET_BACKLOG,
        MEDIA_RESET_KEYFRAME, MEDIA_RESET_SETTINGS, MEDIA_RESET_STOPPED, MediaHeader,
        ViewerControl,
    },
    native_client::{ClientError, NativeClient},
    native_member_services::{MemberService, ServiceDatagramSender, ServiceTransport},
    path_selection::MemberPathKind,
    resources::ResourceEndpoint,
    service_policy::{Service, ServiceAccess, ServiceAction, ServiceDeclaration, ServiceRule},
};

pub use crate::desktop_stream_wire::{
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_SILENCE_HEARTBEAT, AUDIO_RESET_BACKLOG,
    AUDIO_RESET_DEVICE_CHANGED, AUDIO_RESET_DISABLED, AUDIO_RESET_STOPPED, AudioCaptureKind,
    AudioFrame, AudioHostState, AudioResetReason, AudioSourceSequence, AudioStreamHeader,
    ClientHello, Codec, CtrlAltDelOutcome, DisplayDescriptor, DisplayTopology, EncodeResolutionCap,
    Frame, HostDisplayMode, InputCapabilities, InputPacket, InputSequence, InputStamp,
    KeyframeReason, MAX_AUDIO_FRAME_BYTES, MaxBitrate, MediaResetReason, MouseButton,
    PROTOCOL_VERSION, PointerDatagram, Rotation, ServerReady, StreamIssue, StreamSettings,
    TargetFps, TextCommit, TouchContact, TouchFrame, TouchPhase, TouchTool, VideoCaptureKind,
    VideoProfile, encode_dimensions_for_cap,
};
pub use miocube_types::desktop_stream::ViewerInputIntent;

pub mod audio_engine;
pub mod audio_session;
pub use audio_session::{
    AudioSendOutcome, AudioStreamReceiver, AudioStreamSender, AudioTelemetryBridge,
    DEFAULT_AUDIO_BACKLOG_BUDGET, ViewerAudioEvent,
};
pub mod cursor_sync;
pub use cursor_sync::CursorUpdate;
pub(crate) mod diag_log;

/// Opt the current Windows process out of Windows 11
/// `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` throttling so windowless
/// Session-0 services honor explicit `timeBeginPeriod(1)` requests instead of
/// being pinned to the 15.625 ms (64 Hz) OS timer tick. Without 1 ms wake
/// granularity, `noq-proto`'s `Pacer` (`TARGET_BURST_INTERVAL = 2 ms`,
/// `MAX_BURST_INTERVAL = 10 ms`) discards excess refill tokens past its 10 ms
/// `maximum_lateness` window and caps QUIC egress to ~7-12 Mbps even on a
/// lossless 7 ms LAN.
#[cfg(windows)]
pub(crate) fn disable_windows_timer_resolution_throttling() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: `state` is a valid `PROCESS_POWER_THROTTLING_STATE` for the
        // current process. Pre-Win11-22H2 kernels safely return an error which
        // we ignore because legacy Windows already honors `timeBeginPeriod(1)`.
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    });
}

/// Scoped RAII 1 ms OS timer resolution guard for active Windows QUIC media
/// and throughput sessions so `noq-proto`'s `Pacer` (2 ms burst / 10 ms max
/// lateness) wakes promptly instead of stalling on 15.625 ms Session-0 ticks.
#[cfg(windows)]
pub(crate) struct WindowsHighResTimerGuard {
    active: bool,
}

#[cfg(windows)]
impl WindowsHighResTimerGuard {
    pub(crate) fn acquire() -> Self {
        disable_windows_timer_resolution_throttling();
        const TIMERR_NOERROR: u32 = 0;
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(uperiod: u32) -> u32;
        }
        // SAFETY: Paired 1:1 with `timeEndPeriod(1)` in `Drop` when `active` is true.
        let active = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
        Self { active }
    }
}

#[cfg(windows)]
impl Drop for WindowsHighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: Paired 1:1 with the successful `timeBeginPeriod(1)` in `acquire`.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}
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
    AUDIO_VOLUME_STEPS, VIEWER_PREFS_FILE_NAME, ViewerPrefs, ViewerPrefsEditId, ViewerPrefsEdits,
    ViewerPrefsPatch, ViewerPrefsStore, clamp_audio_volume_percent, save_viewer_prefs,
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
pub(crate) mod windows_stream_injector;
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
    CapturePipelineInputs, CaptureTelemetry, DisplayRecovery, SpawnedCapturePipeline,
    spawn_capture_pipeline, spawn_offered_pipeline,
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
const MIN_ADAPTIVE_BACKLOG_BUDGET: Duration = Duration::from_millis(200);
const MAX_ADAPTIVE_BACKLOG_BUDGET: Duration = Duration::from_millis(320);

/// Compute the active media in-flight backlog budget.
/// Explicit smaller budgets (used by unit/integration tests) are preserved
/// verbatim; production budgets floor at `MIN_ADAPTIVE_BACKLOG_BUDGET` (200 ms)
/// for crisp LAN/Wi-Fi interactive latency and scale gently with selected-path
/// RTT (`2 * rtt + 100 ms`) up to `MAX_ADAPTIVE_BACKLOG_BUDGET` (320 ms) so
/// higher-RTT links do not cascade into false `EpochReset` / IDR storms.
fn effective_backlog_budget(configured: Duration, rtt_ms: Option<u64>) -> Duration {
    if configured < DEFAULT_BACKLOG_BUDGET {
        return configured;
    }
    let dynamic = match rtt_ms {
        Some(rtt_ms) => Duration::from_millis(rtt_ms.saturating_mul(2).saturating_add(100))
            .clamp(MIN_ADAPTIVE_BACKLOG_BUDGET, MAX_ADAPTIVE_BACKLOG_BUDGET),
        None => MIN_ADAPTIVE_BACKLOG_BUDGET,
    };
    configured.max(dynamic)
}
const CONTROL_IDLE: Duration = Duration::from_secs(6);
const VIDEO_IDLE: Duration = Duration::from_secs(6);
const CONTROL_HEARTBEAT: Duration = Duration::from_millis(1000);

const STOP_DENIED: u32 = 2;
const STOP_BUSY: u32 = 3;
const STOP_HOST_ERROR: u32 = 4;
const STOP_RESTART: u32 = 5;
const STOP_HARDWARE: u32 = 6;
const STOP_INVALID_MEDIA: u32 = 7;
const STOP_NO_DISPLAY: u32 = 8;
const STOP_TRAY_EXIT: u32 = 9;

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

pub(crate) fn stream_issue_from_io(error: &io::Error) -> StreamIssue {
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
    if let Some(inner) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<io::Error>())
    {
        return stream_issue_from_io(inner);
    }
    match classify_error(error) {
        FlowEnd::AdmissionDenied => return StreamIssue::Denied,
        FlowEnd::Lost | FlowEnd::Superseded | FlowEnd::ClosedStream | FlowEnd::Eof => {
            return StreamIssue::Interrupted;
        }
        _ => {}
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

/// Extract a non-transient `StreamIssue` from an `io::Error` so the viewer
/// proxy can preserve terminal host rejections (`Denied`, `Busy`, `HostFailed`,
/// etc.) across Conn #2 without breaking auto-reconnect on transient drops.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn terminal_stream_issue_from_io(error: &io::Error) -> Option<StreamIssue> {
    if let Some(issue) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<RemoteIssue>())
        .map(|issue| issue.0)
        .or_else(|| {
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<RemoteIssueOwned>())
                .map(|issue| issue.0)
        })
    {
        return (issue != StreamIssue::Interrupted).then_some(issue);
    }
    if let Some(inner) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<io::Error>())
    {
        return terminal_stream_issue_from_io(inner);
    }
    match classify_error(error) {
        FlowEnd::AdmissionDenied => return Some(StreamIssue::Denied),
        FlowEnd::Lost | FlowEnd::Superseded | FlowEnd::ClosedStream | FlowEnd::Eof => {
            return None;
        }
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => Some(StreamIssue::Denied),
        io::ErrorKind::InvalidData => Some(StreamIssue::InvalidMedia),
        io::ErrorKind::Unsupported => Some(StreamIssue::Hardware),
        io::ErrorKind::NotFound => Some(StreamIssue::NoDisplay),
        _ => None,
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

pub(crate) fn issue_to_io(issue: StreamIssue, detail: String) -> io::Error {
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
    /// Configured capture cadence, if reported by the local adapter.
    pub capture_fps: Option<TargetFps>,
    pub encoder_backend: Option<EncoderLabel>,
    pub route: Option<MemberPathKind>,
    /// Active host audio capture state while a viewer session is running.
    pub audio_state: Option<AudioHostState>,
    /// Whether MioCube currently has the host's default speaker muted.
    pub host_muted: bool,
    pub last_issue: Option<StreamIssue>,
    pub last_issue_at: Option<IssueTime>,
}

impl DesktopStreamStatus {
    pub fn encoder_name(&self) -> Option<&str> {
        self.encoder_backend.as_ref().map(EncoderLabel::as_str)
    }
}

fn remote_stream_error(error: io::Error) -> io::Error {
    let code = match classify_error(&error) {
        FlowEnd::PeerStop(code) => u32::try_from(code).ok(),
        FlowEnd::AdmissionDenied => Some(STOP_DENIED),
        _ => return error,
    };
    match code {
        Some(STOP_DENIED) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            RemoteIssue(
                StreamIssue::Denied,
                "desktop sharing is not available to this viewer",
            ),
        ),
        Some(STOP_TRAY_EXIT) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            RemoteIssue(
                StreamIssue::Denied,
                "本机已通过托盘退出暂停桌面应用，重新打开 MioCube 后恢复",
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
        || matches!(
            classify_error(error.as_ref()),
            FlowEnd::Lost | FlowEnd::Superseded
        )
}

#[cfg(any(windows, test))]
pub(crate) fn interrupted(error: &io::Error) -> bool {
    let cause = error.get_ref();
    if let Some(remote) = cause.and_then(|cause| cause.downcast_ref::<RemoteIssue>()) {
        return remote.0 == StreamIssue::Interrupted;
    }
    if let Some(remote) = cause.and_then(|cause| cause.downcast_ref::<RemoteIssueOwned>()) {
        return remote.0 == StreamIssue::Interrupted;
    }
    if let Some(inner) = cause.and_then(|cause| cause.downcast_ref::<io::Error>()) {
        return interrupted(inner);
    }
    match classify_error(error) {
        FlowEnd::AdmissionDenied => return false,
        FlowEnd::Lost | FlowEnd::Superseded | FlowEnd::ClosedStream | FlowEnd::Eof => return true,
        _ => {}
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
        rotation: Rotation,
        codec: Codec,
        encoder_name: Option<String>,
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
    HostTelemetry {
        encode_us: u64,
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
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>;

    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        (
            CtrlAltDelOutcome::Unavailable,
            Some("当前被控端不支持远程发送 Ctrl+Alt+Del".into()),
        )
    }
}

const INPUT_LEASE: Duration = Duration::from_secs(1);

fn same_snapshot(previous: &ViewerEvent, next: &ViewerEvent) -> bool {
    match (previous, next) {
        (ViewerEvent::Pointer { .. }, ViewerEvent::Pointer { .. }) => true,
        (ViewerEvent::TouchFrame(a), ViewerEvent::TouchFrame(b)) => {
            previous.is_snapshot()
                && next.is_snapshot()
                && a.gesture_id == b.gesture_id
                && a.geometry_generation == b.geometry_generation
                && a.sample_us <= b.sample_us
                && a.contacts.len() == b.contacts.len()
                && a.contacts
                    .iter()
                    .zip(&b.contacts)
                    .all(|(x, y)| x.pointer_id == y.pointer_id && x.tool == y.tool)
        }
        _ => false,
    }
}

// One owner for OS input and physical cleanup. A release invalidates queued
// work even when an earlier dispatch is still inside XSync or SendInput.
#[derive(Default)]
struct DispatchQueue {
    events: std::collections::VecDeque<ViewerEvent>,
    stopped: bool,
}

pub(crate) struct DirectInput {
    queue: Arc<(Mutex<DispatchQueue>, std::sync::Condvar)>,
    done: Option<tokio::sync::oneshot::Receiver<io::Result<()>>>,
}

impl DirectInput {
    #[cfg(windows)]
    pub(crate) fn start<F>(
        session: &HostSession,
        init: impl FnOnce() -> F + Send + 'static,
    ) -> io::Result<Self>
    where
        F: FnMut(Option<ViewerEvent>) -> io::Result<bool>,
    {
        Self::start_interruptible(session, move || {
            let mut dispatch = init();
            move |event, _: &dyn Fn() -> bool| dispatch(event)
        })
    }

    /// Multi-batch adapters check for a release or stop between OS calls.
    pub(crate) fn start_interruptible<F>(
        session: &HostSession,
        init: impl FnOnce() -> F + Send + 'static,
    ) -> io::Result<Self>
    where
        F: FnMut(Option<ViewerEvent>, &dyn Fn() -> bool) -> io::Result<bool>,
    {
        let queue = Arc::new((
            Mutex::new(DispatchQueue::default()),
            std::sync::Condvar::new(),
        ));
        let worker = queue.clone();
        let cancel = session.cancellation();
        let lease = session.lease.clone();
        let (tx, done) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("miocube-direct-input".into())
            .spawn(move || {
                // Cancellation can drop the async session while an OS call is
                // still running. Keep admission closed through physical release.
                let _lease = lease;
                let mut dispatch = init();
                let release_pending = || {
                    let state = worker.0.lock().unwrap();
                    state.stopped
                        || cancel.is_cancelled()
                        || state.events.front() == Some(&ViewerEvent::ReleaseInput)
                };
                let result = (|| {
                    let mut refresh = false;
                    loop {
                        let (lock, wake) = &*worker;
                        let mut state = lock.lock().unwrap();
                        let event = loop {
                            if state.stopped || cancel.is_cancelled() {
                                return Ok(());
                            }
                            if let Some(event) = state.events.pop_front() {
                                break Some(event);
                            }
                            if refresh {
                                let (next, timeout) =
                                    wake.wait_timeout(state, Duration::from_millis(40)).unwrap();
                                state = next;
                                if timeout.timed_out() {
                                    break None;
                                }
                            } else {
                                state = wake.wait(state).unwrap();
                            }
                        };
                        drop(state);
                        refresh = dispatch(event, &release_pending)?;
                    }
                })();
                let release =
                    dispatch(Some(ViewerEvent::ReleaseInput), &release_pending).map(|_| ());
                drop(dispatch);
                let _ = tx.send(result.and(release));
            })?;
        Ok(Self {
            queue,
            done: Some(done),
        })
    }

    pub(crate) fn completion(&mut self) -> tokio::sync::oneshot::Receiver<io::Result<()>> {
        self.done.take().unwrap()
    }

    pub(crate) fn enqueue(&self, event: ViewerEvent) -> io::Result<()> {
        let (lock, wake) = &*self.queue;
        let mut state = lock.lock().unwrap();
        if event == ViewerEvent::ReleaseInput {
            state.events.clear();
        } else if let Some(last) = state.events.back_mut()
            && same_snapshot(last, &event)
        {
            *last = event;
            return Ok(());
        } else if state.events.len() >= 128 {
            return Err(io::Error::other("desktop input owner overloaded"));
        }
        state.events.push_back(event);
        wake.notify_one();
        Ok(())
    }

    pub(crate) fn stop(&self) {
        self.queue.0.lock().unwrap().stopped = true;
        self.queue.1.notify_one();
    }
}

impl Drop for DirectInput {
    fn drop(&mut self) {
        self.stop();
    }
}

struct MotionFenceState {
    current_epoch: u64,
    sent: Option<(u64, u64)>,
    input_epoch: u64,
    grant: Option<InputStamp>,
    released: bool,
    chain: InputSequence,
}

struct MotionFence {
    peer_bytes: [u8; 32],
    session_id: u64,
    motion_ready: Notify,
    motion: Mutex<std::collections::VecDeque<InputPacket>>,
    inner: Mutex<MotionFenceState>,
}

impl MotionFence {
    fn new(peer_bytes: [u8; 32], session_id: u64) -> Self {
        Self {
            peer_bytes,
            session_id,
            motion_ready: Notify::new(),
            motion: Mutex::default(),
            inner: Mutex::new(MotionFenceState {
                current_epoch: 1,
                sent: None,
                input_epoch: 0,
                grant: None,
                released: false,
                chain: InputSequence::default(),
            }),
        }
    }

    fn on_datagram(&self, peer_bytes: [u8; 32], packet: InputPacket) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if peer_bytes != self.peer_bytes
            || state.grant != Some(packet.stamp)
            || !state.chain.can_queue_snapshot(&packet)
        {
            return false;
        }
        let mut pending = self.motion.lock().unwrap();
        if let Some(last) = pending.back_mut()
            && last.stamp == packet.stamp
            && last.barrier == packet.barrier
            && same_snapshot(&last.event, &packet.event)
        {
            if packet.seq <= last.seq {
                return false;
            }
            *last = packet;
        } else if pending.len() < 64 {
            pending.push_back(packet);
        } else {
            return false;
        }
        self.motion_ready.notify_one();
        true
    }

    async fn next_motion(&self) -> InputPacket {
        loop {
            if let Some(packet) = self.motion.lock().unwrap().pop_front() {
                return packet;
            }
            self.motion_ready.notified().await;
        }
    }

    fn mark_sent(&self, epoch: u64, sequence: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.current_epoch == epoch {
            let first = state.sent.map_or(sequence, |(first, _)| first);
            state.sent = Some((first, sequence));
        }
    }

    fn mark_presented(&self, epoch: u64, sequence: u64) -> Option<InputStamp> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (first, last) = state.sent?;
        if state.current_epoch != epoch
            || !(first..=last).contains(&sequence)
            || state.grant.is_some()
        {
            return None;
        }
        state.input_epoch = state.input_epoch.checked_add(1)?;
        let stamp = InputStamp::new(self.session_id, epoch, state.input_epoch);
        state.grant = Some(stamp);
        state.released = false;
        Some(stamp)
    }

    fn accept(
        &self,
        packet: &InputPacket,
        caps: InputCapabilities,
        reliable: bool,
    ) -> io::Result<bool> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stamp) = state.grant else {
            return Ok(false);
        };
        state.chain.accept(stamp, caps, packet, reliable)
    }

    fn grant(&self) -> Option<InputStamp> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).grant
    }

    fn revoke(&self) -> Option<InputStamp> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stamp = state.grant.take()?;
        state.chain = InputSequence::default();
        self.motion.lock().unwrap().clear();
        state.released = true;
        Some(stamp)
    }

    /// Returns whether the input owner still owes a release for the old epoch.
    fn begin_reset(&self, new_epoch: u64) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A stopped writer's delivery timeout can lag the input fence.
        if new_epoch <= state.current_epoch {
            return false;
        }
        // Reader recovery orders ReleaseInput before RequestKeyframe.
        let needs_release = !state.released;
        state.current_epoch = new_epoch;
        state.sent = None;
        state.grant = None;
        state.released = false;
        state.chain = InputSequence::default();
        self.motion.lock().unwrap().clear();
        needs_release
    }
}

/// Also runs if a provider drops the serving future during an outage.
struct InputOwner<F: FnMut(ViewerEvent) -> io::Result<()>> {
    sink: F,
    dirty: bool,
    held: HeldControls,
    touching: bool,
}
impl<F: FnMut(ViewerEvent) -> io::Result<()>> InputOwner<F> {
    fn apply(&mut self, event: ViewerEvent) -> io::Result<()> {
        if matches!(
            event,
            ViewerEvent::TouchFrame(_)
                | ViewerEvent::Key { down: true, .. }
                | ViewerEvent::Button { down: true, .. }
                | ViewerEvent::RelativePointer { .. }
                | ViewerEvent::Wheel { .. }
        ) {
            self.dirty = true;
        }
        match &event {
            ViewerEvent::TouchFrame(f) => {
                self.touching = f
                    .contacts
                    .iter()
                    .any(|c| matches!(c.phase, TouchPhase::Move | TouchPhase::Down))
            }
            ViewerEvent::Key { .. } | ViewerEvent::Button { .. } => self.held.record(event.clone()),
            _ => {}
        }
        (self.sink)(event)
    }
    fn release(&mut self) -> io::Result<()> {
        (self.sink)(ViewerEvent::ReleaseInput)?;
        self.held = HeldControls::default();
        self.touching = false;
        self.dirty = false;
        Ok(())
    }
}
impl<F: FnMut(ViewerEvent) -> io::Result<()>> Drop for InputOwner<F> {
    fn drop(&mut self) {
        if self.dirty {
            let _ = self.release();
        }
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
        // A stored permit may belong to a signal already consumed by take().
        while !self.pending.load(Ordering::Acquire) {
            self.notify.notified().await;
        }
    }
}

/// The selected path may still have usable telemetry when its carrier is unclassified.
struct SelectedDesktopPath {
    id: u32,
    kind: Option<MemberPathKind>,
    rtt_ms: Option<u64>,
    lost_packets: u64,
    congestion_events: u64,
}

impl SelectedDesktopPath {
    fn read(
        connection: &MemberConnection,
        classify: impl FnOnce(&iroh::TransportAddr) -> Option<MemberPathKind>,
    ) -> Option<Self> {
        let paths = connection.paths();
        let path = paths.iter().find(|path| path.is_selected())?;
        let sample = path.transport_sample();
        Some(Self {
            id: path.id().as_u32(),
            kind: classify(path.remote_addr()),
            rtt_ms: u64::try_from(sample.rtt.as_millis()).ok(),
            lost_packets: sample.lost_packets,
            congestion_events: sample.raw_congestion_events,
        })
    }

    fn stream_counters(&self) -> crate::path_selection::StreamCounters {
        crate::path_selection::StreamCounters {
            lost_packets: self.lost_packets,
            raw_congestion_events: self.congestion_events,
        }
    }
}

type PathClassifier = Arc<dyn Fn(&iroh::TransportAddr) -> Option<MemberPathKind> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct DesktopPathMonitor {
    connection: MemberConnection,
    classify: PathClassifier,
}

impl DesktopPathMonitor {
    fn selected(&self) -> Option<SelectedDesktopPath> {
        SelectedDesktopPath::read(&self.connection, &*self.classify)
    }

    fn kind_and_rtt(&self) -> (Option<MemberPathKind>, Option<u64>) {
        self.selected()
            .map(|path| (path.kind, path.rtt_ms))
            .unwrap_or_default()
    }

    pub(crate) fn route(&self) -> Option<(MemberPathKind, Option<u64>)> {
        let (kind, rtt) = self.kind_and_rtt();
        Some((kind?, rtt))
    }
}

/// Live QUIC transport telemetry snapshotter for host-side congestion control.
pub struct ConnectionTelemetry {
    monitor: DesktopPathMonitor,
    previous: Option<SelectedDesktopPath>,
    delivered: Arc<AtomicU64>,
    last_delivery: u64,
}

impl ConnectionTelemetry {
    pub(crate) fn delivery_count(&self) -> u64 {
        self.delivered.load(Ordering::Acquire)
    }

    pub fn route(&self) -> Option<MemberPathKind> {
        self.monitor.selected()?.kind
    }

    pub(crate) fn sample_with_drain(&mut self) -> (TransportSample, bool) {
        let delivered = self.delivered.load(Ordering::Acquire);
        let advanced = delivered != self.last_delivery;
        self.last_delivery = delivered;
        (self.sample(), advanced)
    }

    pub fn sample(&mut self) -> TransportSample {
        let Some(selected) = self.monitor.selected() else {
            return TransportSample::default();
        };
        let packet_loss_delta = match &self.previous {
            Some(last) if last.id == selected.id && last.kind == selected.kind => selected
                .stream_counters()
                .delta_since(last.stream_counters()),
            _ => 0,
        };
        let sample = TransportSample {
            rtt_ms: selected.rtt_ms,
            packet_loss_delta,
            route: selected.kind,
            path_id: Some(selected.id),
        };
        self.previous = Some(selected);
        sample
    }
}

/// Output of a hardware-qualified capture adapter, never deserialized from
/// the member connection. The encoder label is diagnostic only.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedCapture {
    codec: Codec,
    width: u32,
    height: u32,
    fps: Option<TargetFps>,
    video_capture: VideoCaptureKind,
    rotation: Rotation,
    encoder_name: Option<String>,
    supported_codecs: Vec<Codec>,
}

impl VerifiedCapture {
    fn new(
        codec: Codec,
        width: u32,
        height: u32,
        fps: Option<TargetFps>,
        encoder_name: Option<String>,
    ) -> io::Result<Self> {
        wire::validate_stream_size(width, height)?;
        Ok(Self {
            codec,
            width,
            height,
            fps,
            video_capture: VideoCaptureKind::Dxgi,
            rotation: Rotation::R0,
            encoder_name,
            supported_codecs: Vec::new(),
        })
    }

    pub(crate) fn with_supported_codecs(mut self, mut supported_codecs: Vec<Codec>) -> Self {
        if !supported_codecs.is_empty() && !supported_codecs.contains(&self.codec) {
            supported_codecs.push(self.codec);
        }
        self.supported_codecs = supported_codecs;
        self
    }

    pub(crate) fn supported_codecs(&self) -> &[Codec] {
        &self.supported_codecs
    }

    /// Called by the Android adapter only after successful hardware configuration.
    pub fn android(
        codec: Codec,
        width: u32,
        height: u32,
        fps: TargetFps,
        source: VideoCaptureKind,
        rotation: Rotation,
        encoder_name: Option<String>,
    ) -> io::Result<Self> {
        if !matches!(
            source,
            VideoCaptureKind::MediaProjection | VideoCaptureKind::ShizukuMirror
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an Android capture source",
            ));
        }
        let mut capture = Self::new(codec, width, height, Some(fps), encoder_name)?;
        capture.video_capture = source;
        capture.rotation = rotation;
        Ok(capture)
    }

    /// Called after the Linux adapter has verified the encoder's first keyframe.
    pub fn linux(
        codec: Codec,
        width: u32,
        height: u32,
        fps: TargetFps,
        capture: VideoCaptureKind,
        rotation: Rotation,
        encoder_name: Option<String>,
    ) -> io::Result<Self> {
        if !matches!(
            capture,
            VideoCaptureKind::LinuxPipeWire | VideoCaptureKind::LinuxX11
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a Linux capture source",
            ));
        }
        let mut verified = Self::new(codec, width, height, Some(fps), encoder_name)?;
        verified.video_capture = capture;
        verified.rotation = rotation;
        Ok(verified)
    }

    pub(crate) fn selected_codec(&self) -> Codec {
        self.codec
    }

    /// The local Desktop Agent qualifies the hardware before reporting
    /// readiness. Its pipe reports dimensions but not the effective cadence.
    pub(crate) fn from_agent(
        codec: Codec,
        width: u32,
        height: u32,
        name: String,
    ) -> io::Result<Self> {
        Self::new(
            codec,
            width,
            height,
            None,
            (!name.is_empty()).then_some(name),
        )
    }

    #[cfg(any(windows, test))]
    pub(crate) fn into_agent_parts(self) -> (Codec, u32, u32, String) {
        (
            self.codec,
            self.width,
            self.height,
            self.encoder_name.unwrap_or_default(),
        )
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub fn fixture(codec: Codec, width: u32, height: u32, name: Option<&str>) -> Self {
        Self::new(codec, width, height, None, name.map(str::to_owned)).unwrap()
    }
}

/// Item produced by a desktop host encoder stream for `HostSession`.
pub enum HostStreamItem {
    Frame(Frame),
    /// The adapter has qualified a replacement encoder. Validate its first
    /// keyframe before advancing only the video epoch.
    Reconfigured {
        capture: VerifiedCapture,
        first_frame: Frame,
        /// Display topology to publish (`HostControl::DisplaysUpdated`) right
        /// after the `MediaReset`; set when the captured display changed.
        topology: Option<DisplayTopology>,
        /// In-session: invoked after the MediaReset is queued, before topology and video.
        /// During initial setup: invoked after the first frame is written.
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
    /// Periodic smoothed host encode latency telemetry (microseconds).
    Telemetry { encode_us: u64 },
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

#[cfg(any(test, feature = "miocube-test-hooks"))]
impl From<Frame> for HostStreamItem {
    fn from(frame: Frame) -> Self {
        Self::Frame(frame)
    }
}

pub(crate) trait CaptureFrames {
    fn recv(&mut self) -> impl Future<Output = Option<io::Result<HostStreamItem>>>;
}

impl<T: Into<HostStreamItem>> CaptureFrames for mpsc::Receiver<io::Result<T>> {
    async fn recv(&mut self) -> Option<io::Result<HostStreamItem>> {
        mpsc::Receiver::recv(self)
            .await
            .map(|result| result.map(Into::into))
    }
}

/// A session-scoped, monotonic ceiling. Coalescing cannot undo an input loss.
#[derive(Clone)]
pub struct HostInputAvailability(watch::Sender<InputCapabilities>);

impl HostInputAvailability {
    pub fn restrict(&self, available: InputCapabilities) {
        self.0.send_if_modified(|current| {
            let next = current.intersection(available);
            let changed = next != *current;
            *current = next;
            changed
        });
    }
}

pub struct HostSession {
    control_tx: DataWriter,
    control_out_tx: audio_session::HostControlSender,
    control_out_rx: mpsc::Receiver<HostControl>,
    control_rx: DataReader,
    connection: MemberConnection,
    classify: PathClassifier,
    session_id: u64,
    offer: ClientHello,
    granted: InputCapabilities,
    availability: HostInputAvailability,
    audio_capture: AudioCaptureKind,
    initial_settings: StreamSettings,
    settings_tx: watch::Sender<StreamSettings>,
    cancel: CancellationToken,
    session_done: CancellationToken,
    ready_tx: watch::Sender<bool>,
    encoder: Arc<Mutex<Option<VerifiedCapture>>>,
    motion_fence: Arc<MotionFence>,
    keyframe_requested: Arc<AtomicBool>,
    recovery_epoch: watch::Sender<Option<u64>>,
    delivered: Arc<AtomicU64>,
    backlog_signal: BacklogSignal,
    media_backlog_resets: Arc<AtomicU64>,
    backlog_budget: Duration,
    topology: DisplayTopology,
    initial_audio_state: AudioHostState,
    initial_host_muted: bool,
    audio_status: Arc<Mutex<Option<(AudioHostState, bool)>>>,
    sas_dispatcher: Option<Arc<dyn SasDispatcher>>,
    lease: Arc<SessionLease>,
}

impl HostSession {
    /// Display topology advertised in `HostReady` for this session.
    pub fn set_displays(&mut self, topology: DisplayTopology) {
        self.topology = topology;
    }

    /// Initial host audio capability and local-mute state advertised in `HostReady`.
    pub fn set_initial_audio_state(&mut self, state: AudioHostState, host_muted: bool) {
        if state.active() {
            self.audio_capture = state.capture_kind();
        }
        self.initial_audio_state = state;
        self.initial_host_muted = host_muted;
        *self.audio_status.lock().unwrap_or_else(|e| e.into_inner()) = Some((state, host_muted));
    }

    /// Creates a decoupled resettable [`AudioStreamSender`] bound to this session's
    /// `(session_id, audio_epoch)` on the shared member QUIC connection (`priority = 1`).
    /// Must be called before consuming `self` in `serve_*`.
    pub fn audio_sender(&self) -> AudioStreamSender {
        let initial_epoch =
            if self.initial_audio_state.active() && self.initial_settings.audio_enabled {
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

    pub fn offer(&self) -> &ClientHello {
        &self.offer
    }

    pub fn select_profile(
        &mut self,
        supports: impl FnMut(VideoProfile) -> bool,
    ) -> io::Result<StreamSettings> {
        self.initial_settings = self.offer.select_profile(supports)?;
        self.settings_tx.send_replace(self.initial_settings);
        Ok(self.initial_settings)
    }

    pub fn input_availability(&self) -> HostInputAvailability {
        self.availability.clone()
    }

    pub fn set_audio_capture(&mut self, kind: AudioCaptureKind) {
        self.audio_capture = kind;
    }

    /// Hosts are view-only until the adapter declares its actual injection support.
    pub fn set_input_capabilities(&mut self, caps: InputCapabilities) {
        self.granted = self.offer.inputs.intersection(caps);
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

    /// Latest outstanding video reset. None retires the request after a validated IDR.
    pub fn recovery_epochs(&self) -> watch::Receiver<Option<u64>> {
        self.recovery_epoch.subscribe()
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
        ConnectionTelemetry {
            monitor: DesktopPathMonitor {
                connection: self.connection.clone(),
                classify: self.classify.clone(),
            },
            previous: None,
            delivered: self.delivered.clone(),
            last_delivery: 0,
        }
    }

    pub fn set_backlog_budget(&mut self, budget: Duration) {
        self.backlog_budget = budget;
    }

    /// Fixed-size frame feed for transport fixtures.
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub async fn serve_frames(
        self,
        frames: mpsc::Receiver<io::Result<Frame>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let capture = VerifiedCapture::fixture(self.initial_settings.codec, 1920, 1080, None);
        self.serve_capture(capture, frames, None, input).await
    }

    /// Serve an adapter-qualified capture. Cursor and display controls use
    /// their own bounded queue; SAS dispatch belongs to the installed host.
    pub async fn serve_capture(
        self,
        initial: VerifiedCapture,
        frames: mpsc::Receiver<io::Result<impl Into<HostStreamItem>>>,
        controls: Option<mpsc::Receiver<HostControlItem>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        self.serve_frame_source(initial, frames, controls, input)
            .await
    }

    pub(crate) async fn serve_frame_source(
        mut self,
        initial: VerifiedCapture,
        mut frames: impl CaptureFrames,
        mut controls: Option<mpsc::Receiver<HostControlItem>>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(windows)]
        let _high_res_timer = WindowsHighResTimerGuard::acquire();
        let _session_done_guard = self.session_done.clone().drop_guard();
        if initial.codec != self.initial_settings.codec {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "capture codec differs from the requested codec",
            ));
        }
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
                        Some(HostControlItem::Telemetry { .. }) => {}
                        None => controls = None,
                    }
                    continue;
                }
            };
            break item;
        };
        let (capture, first_frame, mut on_initial_epoch_switch) = match first_item {
            HostStreamItem::Frame(frame) => (initial, frame, None),
            HostStreamItem::Reconfigured {
                capture,
                first_frame,
                topology: reconfigured_topology,
                on_epoch_switch,
            } => {
                if let Some(next) = reconfigured_topology {
                    topology = next;
                }
                (capture, first_frame, on_epoch_switch)
            }
        };
        wire::validate_first(capture.codec, &first_frame)?;
        if capture.codec != self.initial_settings.codec
            || capture
                .fps
                .is_some_and(|fps| fps != self.initial_settings.target_fps)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "capture does not match the negotiated startup profile",
            ));
        }
        *self.encoder.lock().unwrap_or_else(|e| e.into_inner()) = Some(capture.clone());

        let (ready_audio_state, ready_audio_epoch, ready_host_muted) = if self.initial_audio_state
            == AudioHostState::Unavailable
            || !self.offer.opus_48k_stereo
        {
            (AudioHostState::Unavailable, 0, self.initial_host_muted)
        } else if !self.initial_settings.audio_enabled {
            // Report actual host mute state honestly even when viewer starts with audio disabled.
            (AudioHostState::DisabledByViewer, 0, self.initial_host_muted)
        } else {
            (self.initial_audio_state, 1, self.initial_host_muted)
        };
        let mut availability = self.availability.0.subscribe();
        let negotiated = self.granted.intersection(*availability.borrow_and_update());
        let mut live_inputs = wire::LiveInputs::new(negotiated);
        let ready = HostReady {
            version: PROTOCOL_VERSION,
            session_id: self.session_id,
            media_epoch: 1,
            geometry_generation: 1,
            rotation: capture.rotation,
            video_capture: capture.video_capture,
            audio_capture: self.audio_capture,
            inputs: negotiated,
            resolution_cap: self.initial_settings.resolution_cap,
            target_fps: self.initial_settings.target_fps,
            datagrams: self.offer.datagrams,
            codec: capture.codec,
            encoder_name: capture.encoder_name,
            width: capture.width,
            height: capture.height,
            displays: topology.displays,
            active_display_id: topology.active_display_id,
            mode_notice: topology.mode_notice,
            audio_state: ready_audio_state,
            audio_epoch: ready_audio_epoch,
            host_muted: ready_host_muted,
            supported_codecs: if capture.supported_codecs.is_empty() {
                vec![capture.codec]
            } else {
                capture.supported_codecs.clone()
            },
        };
        self.offer.validate_ready(&ready)?;
        let handshake = HostHandshake::Ready(ready);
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
        // Keep cursor pixels off the video owner's critical path. Merge only
        // unsent updates; urgent control and grants take precedence.
        let cursor = Arc::new(Mutex::new(pending_cursor));
        let cursor_ready = Arc::new(Notify::new());
        let writer_cursor = cursor.clone();
        let writer_cursor_ready = cursor_ready.clone();
        if cursor.lock().unwrap().is_some() {
            cursor_ready.notify_one();
        }
        self.ready_tx.send_replace(true);

        let initial_header = MediaHeader {
            session_id: self.session_id,
            media_epoch: 1,
            codec: capture.codec,
            width: capture.width,
            height: capture.height,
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
                initial_writer.bootstrap(&first_frame),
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
        self.motion_fence.mark_sent(1, first_frame.sequence);

        let (reset_tx, mut reset_rx) = mpsc::channel::<(u64, MediaResetReason)>(8);
        let release_notify = Arc::new(tokio::sync::Notify::new());

        let control_cancel = self.cancel.clone();
        let control_done = session_done.clone();
        let control_fence = self.motion_fence.clone();
        let control_release = release_notify.clone();
        let sas_result_slot = Arc::new(SasResultSlot::default());
        let control_sas_slot = sas_result_slot.clone();
        let sas_gate = Arc::new(SasDispatchGate::new(SAS_COOLDOWN));
        let sas_dispatcher = self.sas_dispatcher;
        let settings_tx = self.settings_tx;
        let mut current_settings = self.initial_settings;
        let mut control_rx = self.control_rx;

        let replies = self.control_out_tx.clone();
        let _availability_owner = self.availability;
        let offer = self.offer;
        let mut owner = InputOwner {
            sink: input,
            dirty: false,
            held: HeldControls::default(),
            touching: false,
        };
        let control_loop = async {
            let mut lease_deadline = None;
            let mut deadline = Instant::now() + CONTROL_IDLE;
            let result: io::Result<()> = async { loop {
                tokio::select! {
                    biased;
                    _ = control_cancel.cancelled() => break Ok(()),
                    _ = control_done.cancelled() => break Ok(()),
                    changed = availability.changed() => {
                        changed.map_err(|_| io::ErrorKind::BrokenPipe)?;
                        let available = *availability.borrow_and_update();
                        if let Some(update) = live_inputs.restrict(available) {
                            lease_deadline = None;
                            let old = control_fence.revoke();
                            owner.release()?;
                            if let Some(stamp) = old {
                                replies.try_input_reply(HostControl::Released { stamp })?;
                            }
                            replies.try_input_reply(update)?;
                        }
                    }
                    _ = control_release.notified() => {
                        lease_deadline = None;
                        owner.release()?;
                    }
                    _ = tokio::time::sleep_until(lease_deadline.unwrap_or_else(Instant::now)), if lease_deadline.is_some() => {
                        lease_deadline = None;
                        if let Some(stamp) = control_fence.revoke() {
                            owner.release()?;
                            replies.try_input_reply(HostControl::Released { stamp })?;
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
                        Ok(Some(ViewerControl::Presented { media_epoch, sequence })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if live_inputs.current() != InputCapabilities::default()
                                && let Some(stamp) = control_fence.mark_presented(media_epoch, sequence) {
                                replies.try_input_reply(HostControl::InputGranted { stamp, caps: live_inputs.current() })?;
                            }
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
                                if !offer.codecs.contains(&codec) {
                                    break Err(io::Error::new(io::ErrorKind::InvalidData, "unoffered desktop codec"));
                                }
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
                                current_settings.client_monitor_size = client_monitor_size;
                            } else if let Some(client_monitor_size) = client_monitor_size {
                                current_settings.client_monitor_size = Some(client_monitor_size);
                            }
                            if let Some(display_id) = display_id {
                                current_settings.display_id = Some(display_id);
                            }
                            if let Some(constant_fps) = constant_fps {
                                current_settings.constant_fps = constant_fps;
                            }
                            if let Some(audio_enabled) = audio_enabled {
                                current_settings.audio_enabled = audio_enabled && offer.opus_48k_stereo;
                            }
                            settings_tx.send_replace(current_settings);
                        }
                        Ok(Some(ViewerControl::LeasePulse { stamp })) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if control_fence.grant() == Some(stamp) && lease_deadline.is_some() {
                                lease_deadline = Some(Instant::now() + INPUT_LEASE);
                            }
                        }
                        Ok(Some(ViewerControl::Input(packet))) => {
                            deadline = Instant::now() + CONTROL_IDLE;
                            if !control_fence.accept(&packet, live_inputs.current(), true)? {
                                continue;
                            }
                            if packet.event == ViewerEvent::ReleaseInput {
                                control_fence.revoke();
                                lease_deadline = None;
                                owner.release()?;
                                replies.try_input_reply(HostControl::Released { stamp: packet.stamp })?;
                                continue;
                            }
                            if packet.event != ViewerEvent::SendCtrlAltDel {
                                owner.apply(packet.event)?;
                                if !owner.touching && owner.held.is_empty() {
                                    lease_deadline = None;
                                } else if lease_deadline.is_none() {
                                    lease_deadline = Some(Instant::now() + INPUT_LEASE);
                                }
                                continue;
                            }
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
                    packet = control_fence.next_motion(), if offer.datagrams => {
                        if control_fence.accept(&packet, live_inputs.current(), false)? {
                            owner.apply(packet.event)?;
                        }
                    },
                }
            }}.await;
            control_fence.revoke();
            let cleanup = if owner.dirty { owner.release() } else { Ok(()) };
            control_done.cancel();
            result.and(cleanup)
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
        let backlog_budget = self.backlog_budget;
        let control_tx = self.control_out_tx;
        let writer_cancel = self.cancel.clone();
        let writer_done = session_done.clone();
        let writer_sas_slot = sas_result_slot;
        let mut control_out_rx = self.control_out_rx;

        // Dedicated single-writer task for the priority=2 control stream:
        // every HostControl record writes atomically until completion or fatal session abort.
        let control_writer_loop = async move {
            let mut heartbeat = tokio::time::interval(CONTROL_HEARTBEAT);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
                    _ = heartbeat.tick() => HostControl::KeepAlive,
                    _ = writer_cursor_ready.notified() => {
                        let Some(update) = writer_cursor.lock().unwrap().take() else { continue };
                        wire::cursor(update)
                    }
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
            let mut video = VideoGeneration {
                writer: Some(initial_writer),
                header: initial_header,
                first_frame_deadline: None,
                last_sequence: Some(first_frame.sequence),
                fence: &media_fence,
                release: &media_release,
                keyframe_requested: &keyframe_requested,
                recovery_epoch: &self.recovery_epoch,
                encoder_status: &encoder_status,
                backlog: &backlog_signal,
                control: &control_tx,
                cancel: &media_cancel,
                done: &media_done,
            };
            diag_log::refresh_enabled();
            let read_path_rtt_ms = |conn: &MemberConnection| -> Option<u64> {
                conn.paths()
                    .iter()
                    .find(|p| p.is_selected())
                    .map(|p| p.transport_sample().rtt.as_millis() as u64)
            };
            let read_path_diag = |conn: &MemberConnection| -> (u64, u64, u64) {
                conn.paths()
                    .iter()
                    .find(|p| p.is_selected())
                    .map(|p| {
                        let s = p.transport_sample();
                        (
                            s.rtt.as_millis() as u64,
                            s.lost_packets,
                            s.raw_congestion_events,
                        )
                    })
                    .unwrap_or((0, 0, 0))
            };
            if diag_log::enabled() {
                let (rtt, lost, cong) = read_path_diag(&connection);
                diag_log::emit(
                    "host-quic",
                    &format!(
                        "\"event\":\"start\",\"codec\":\"{}\",\"w\":{},\"h\":{},\"budget_ms\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                        video.header.codec.label(),
                        video.header.width,
                        video.header.height,
                        backlog_budget.as_millis(),
                        rtt,
                        lost,
                        cong
                    ),
                );
            }
            let mut diag_sec_at = Instant::now();
            let mut diag_recv: u64 = 0;
            let mut diag_written: u64 = 0;
            let mut diag_bytes: u64 = 0;
            let mut diag_write_ms_max: u64 = 0;
            let mut diag_write_ms_sum: u64 = 0;
            let mut diag_backlog_resets: u64 = 0;
            let mut diag_prod_resets: u64 = 0;
            let mut diag_kf_resets: u64 = 0;
            let mut diag_reconf_resets: u64 = 0;
            let mut diag_tick = tokio::time::interval(Duration::from_secs(1));
            diag_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let result: io::Result<()> = async {
                loop {
                    let active_backlog_budget =
                        effective_backlog_budget(backlog_budget, read_path_rtt_ms(&connection));
                    tokio::select! {
                        biased;
                        _ = media_cancel.cancelled() => break Ok(()),
                        _ = media_done.cancelled() => break Ok(()),
                        _ = diag_tick.tick(), if diag_log::enabled() => {
                            let elapsed_ms = diag_sec_at.elapsed().as_millis().max(1) as u64;
                            diag_sec_at = Instant::now();
                            let (rtt, lost, cong) = read_path_diag(&connection);
                            let inflight_age_ms = video
                                .writer
                                .as_ref()
                                .and_then(|w| w.flight.oldest)
                                .map(|t| t.elapsed().as_millis() as u64)
                                .unwrap_or(0);
                            diag_log::emit(
                                "host-quic",
                                &format!(
                                    "\"event\":\"sec\",\"ms\":{},\"recv\":{},\"written\":{},\"bytes\":{},\"w_max_ms\":{},\"w_sum_ms\":{},\"br\":{},\"pr\":{},\"kr\":{},\"rr\":{},\"inflight_ms\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{},\"epoch\":{},\"waiting_idr\":{}",
                                    elapsed_ms,
                                    diag_recv,
                                    diag_written,
                                    diag_bytes,
                                    diag_write_ms_max,
                                    diag_write_ms_sum,
                                    diag_backlog_resets,
                                    diag_prod_resets,
                                    diag_kf_resets,
                                    diag_reconf_resets,
                                    inflight_age_ms,
                                    rtt,
                                    lost,
                                    cong,
                                    video.header.media_epoch,
                                    video.first_frame_deadline.is_some(),
                                ),
                            );
                            diag_recv = 0;
                            diag_written = 0;
                            diag_bytes = 0;
                            diag_write_ms_max = 0;
                            diag_write_ms_sum = 0;
                            diag_backlog_resets = 0;
                            diag_prod_resets = 0;
                            diag_kf_resets = 0;
                            diag_reconf_resets = 0;
                        }
                        _ = tokio::time::sleep_until(video.first_frame_deadline.unwrap_or_else(Instant::now)),
                            if video.first_frame_deadline.is_some() =>
                        {
                            break Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "desktop encoder timed out before producing a keyframe",
                            ));
                        }
                        _ = async {
                            let writer = video.writer.as_mut().unwrap();
                            writer.flight.expired(writer.writer.delivery_monitor(), active_backlog_budget, None).await
                        }, if video.writer.is_some() => {
                            media_backlog_resets.fetch_add(1, Ordering::Release);
                            diag_backlog_resets += 1;
                            if diag_log::enabled() {
                                let (rtt, lost, cong) = read_path_diag(&connection);
                                diag_log::emit("host-quic", &format!(
                                    "\"event\":\"transition\",\"kind\":\"flight_expired\",\"epoch\":{},\"seq\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                    video.header.media_epoch, video.last_sequence.unwrap_or(0), rtt, lost, cong
                                ));
                            }
                            if !video.advance(VideoTransition::Backlog).await? {
                                break Ok(());
                            }
                        }
                        _ = backlog_signal.notified(), if video.first_frame_deadline.is_none() => {
                            if backlog_signal.take() {
                                diag_prod_resets += 1;
                                if diag_log::enabled() {
                                    let (rtt, lost, cong) = read_path_diag(&connection);
                                    diag_log::emit("host-quic", &format!(
                                        "\"event\":\"transition\",\"kind\":\"producer_backlog_sig\",\"epoch\":{},\"seq\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                        video.header.media_epoch, video.last_sequence.unwrap_or(0), rtt, lost, cong
                                    ));
                                }
                                if !video.advance(VideoTransition::ProducerBacklog).await? {
                                    break Ok(());
                                }
                            }
                        }
                        reset = reset_rx.recv() => {
                            if let Some((req_epoch, reason)) = reset
                                && req_epoch == video.header.media_epoch
                                && video.first_frame_deadline.is_none()
                            {
                                diag_kf_resets += 1;
                                if diag_log::enabled() {
                                    let (rtt, lost, cong) = read_path_diag(&connection);
                                    diag_log::emit("host-quic", &format!(
                                        "\"event\":\"transition\",\"kind\":\"keyframe_req\",\"reason\":\"{:?}\",\"epoch\":{},\"seq\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                        reason, video.header.media_epoch, video.last_sequence.unwrap_or(0), rtt, lost, cong
                                    ));
                                }
                                if !video.advance(VideoTransition::KeyframeRequest(reason)).await? {
                                    break Ok(());
                                }
                            }
                        }
                        control = recv_control(&mut controls) => {
                            let message = match control {
                                Some(HostControlItem::Cursor(update)) => {
                                    let mut slot = cursor.lock().unwrap();
                                    match slot.as_mut() {
                                        Some(old) => old.merge(update),
                                        None => *slot = Some(update),
                                    }
                                    cursor_ready.notify_one();
                                    continue;
                                }
                                Some(HostControlItem::Displays(topology)) => displays_control(&topology),
                                Some(HostControlItem::Telemetry { encode_us }) => {
                                    HostControl::HostTelemetry { encode_us }
                                }
                                None => {
                                    controls = None;
                                    continue;
                                }
                            };
                            if !control_tx.send(&media_cancel, &media_done, message).await? {
                                break Ok(());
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
                                    capture,
                                    first_frame,
                                    topology: reconfigured_topology,
                                    on_epoch_switch,
                                } => {
                                    if !offer.codecs.contains(&capture.codec) {
                                        break Err(io::Error::new(io::ErrorKind::InvalidData, "unoffered replacement codec"));
                                    }
                                    let reconf_w = capture.width;
                                    let reconf_h = capture.height;
                                    let reconf_bytes = first_frame.data.len() as u64;
                                    if !video.advance(VideoTransition::UseFirstFrame {
                                        capture,
                                        first_frame: &first_frame,
                                        on_epoch_switch,
                                    }).await? {
                                        break Ok(());
                                    }
                                    diag_reconf_resets += 1;
                                    if diag_log::enabled() {
                                        let (rtt, lost, cong) = read_path_diag(&connection);
                                        diag_log::emit("host-quic", &format!(
                                            "\"event\":\"transition\",\"kind\":\"reconfigured\",\"epoch\":{},\"w\":{},\"h\":{},\"bytes\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                            video.header.media_epoch, reconf_w, reconf_h, reconf_bytes, rtt, lost, cong
                                        ));
                                    }
                                    if let Some(topology) = &reconfigured_topology
                                        && !control_tx.send(
                                            &media_cancel,
                                            &media_done,
                                            displays_control(topology),
                                        ).await?
                                    {
                                        break Ok(());
                                    }
                                    if !video.write_first_frame(
                                        &connection,
                                        &first_frame,
                                        &media_backlog_resets,
                                    ).await? {
                                        break Ok(());
                                    }
                                    diag_written += 1;
                                    diag_bytes += reconf_bytes;
                                }
                                HostStreamItem::Frame(frame) => {
                                    diag_recv += 1;
                                    if video.last_sequence.is_some_and(|last| frame.sequence <= last) {
                                        break Err(io::Error::new(io::ErrorKind::InvalidData,"non-monotonic desktop video sequence"));
                                    }
                                    if video.first_frame_deadline.is_none()
                                        && let Some(prev) = video.last_sequence
                                        && frame.sequence > prev.saturating_add(1)
                                    {
                                        // Producer dropped queued frames before reaching the writer.
                                        let _ = backlog_signal.take();
                                        diag_prod_resets += 1;
                                        if diag_log::enabled() {
                                            let (rtt, lost, cong) = read_path_diag(&connection);
                                            diag_log::emit("host-quic", &format!(
                                                "\"event\":\"transition\",\"kind\":\"producer_seq_gap\",\"prev\":{},\"got\":{},\"idr\":{},\"epoch\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                                prev, frame.sequence, frame.random_access, video.header.media_epoch, rtt, lost, cong
                                            ));
                                        }
                                        if frame.random_access {
                                            // `frame` is already a valid recovery IDR: start the
                                            // new epoch directly without requesting yet another
                                            // keyframe (which would cause a self-sustaining IDR loop).
                                            if !video
                                                .advance(VideoTransition::ProducerBacklogWithFirstFrame(
                                                    &frame,
                                                ))
                                                .await?
                                            {
                                                break Ok(());
                                            }
                                            let idr_bytes = frame.data.len() as u64;
                                            if !video
                                                .write_first_frame(
                                                    &connection,
                                                    &frame,
                                                    &media_backlog_resets,
                                                )
                                                .await?
                                            {
                                                break Ok(());
                                            }
                                            diag_written += 1;
                                            diag_bytes += idr_bytes;
                                            continue;
                                        }
                                        if !video.advance(VideoTransition::ProducerBacklog).await? {
                                            break Ok(());
                                        }
                                    }
                                    if video.first_frame_deadline.is_some() {
                                        if !frame.random_access {
                                            continue;
                                        }
                                        wire::validate_first(video.header.codec, &frame)?;
                                        let idr_bytes = frame.data.len() as u64;
                                        if !video.write_first_frame(
                                            &connection,
                                            &frame,
                                            &media_backlog_resets,
                                        ).await? {
                                            break Ok(());
                                        }
                                        diag_written += 1;
                                        diag_bytes += idr_bytes;
                                        continue;
                                    }

                                    let Some(writer) = video.writer.as_mut() else {
                                        continue;
                                    };
                                    enum WriteOutcome {
                                        Written,
                                        ProducerBacklog,
                                        NetworkBacklog,
                                        KeyframeReset,
                                        Cancelled,
                                    }
                                    let started = Instant::now();
                                    let frame_bytes = frame.data.len() as u64;
                                    let previous_ack = writer.flight.last_ack;
                                    let monitor = writer.writer.delivery_monitor();
                                    let outcome = tokio::select! {
                                        biased;
                                        _ = media_cancel.cancelled() => WriteOutcome::Cancelled,
                                        _ = media_done.cancelled() => WriteOutcome::Cancelled,
                                        reset = async {
                                            loop {
                                                match reset_rx.recv().await {
                                                    Some((req_epoch, _)) if req_epoch == video.header.media_epoch => {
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
                                        _ = writer.flight.expired(monitor, active_backlog_budget, Some(started)) => WriteOutcome::NetworkBacklog,
                                        written = wire::write_media_frame(&mut writer.writer, &frame) => match written {
                                            Ok(()) => WriteOutcome::Written,
                                            Err(_) => WriteOutcome::NetworkBacklog,
                                        },
                                    };
                                    let write_ms = started.elapsed().as_millis() as u64;
                                    let outcome = if matches!(outcome, WriteOutcome::Written) && !writer.record_delta(started) {
                                        WriteOutcome::NetworkBacklog
                                    } else { outcome };
                                    match outcome {
                                        WriteOutcome::Written => {
                                            diag_written += 1;
                                            diag_bytes += frame_bytes;
                                            diag_write_ms_sum += write_ms;
                                            diag_write_ms_max = diag_write_ms_max.max(write_ms);
                                            if writer.flight.last_ack > previous_ack {
                                                self.delivered.fetch_add(1, Ordering::Release);
                                            }
                                            video.fence.mark_sent(video.header.media_epoch,frame.sequence);
                                            video.last_sequence = Some(frame.sequence);
                                        }
                                        WriteOutcome::ProducerBacklog | WriteOutcome::NetworkBacklog => {
                                            if matches!(outcome, WriteOutcome::NetworkBacklog) {
                                                media_backlog_resets.fetch_add(1, Ordering::Release);
                                                diag_backlog_resets += 1;
                                            } else {
                                                diag_prod_resets += 1;
                                            }
                                            if diag_log::enabled() {
                                                let (rtt, lost, cong) = read_path_diag(&connection);
                                                let kind = if matches!(outcome, WriteOutcome::ProducerBacklog) {
                                                    "write_producer_backlog"
                                                } else {
                                                    "write_network_backlog"
                                                };
                                                diag_log::emit("host-quic", &format!(
                                                    "\"event\":\"transition\",\"kind\":\"{}\",\"write_ms\":{},\"bytes\":{},\"epoch\":{},\"seq\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                                    kind, write_ms, frame_bytes, video.header.media_epoch, frame.sequence, rtt, lost, cong
                                                ));
                                            }
                                            let _ = backlog_signal.take();
                                            let transition = if matches!(outcome, WriteOutcome::ProducerBacklog) {
                                                VideoTransition::ProducerBacklog
                                            } else {
                                                VideoTransition::Backlog
                                            };
                                            if !video.advance(transition).await? {
                                                break Ok(());
                                            }
                                        }
                                        WriteOutcome::KeyframeReset => {
                                            diag_kf_resets += 1;
                                            if diag_log::enabled() {
                                                let (rtt, lost, cong) = read_path_diag(&connection);
                                                diag_log::emit("host-quic", &format!(
                                                    "\"event\":\"transition\",\"kind\":\"write_keyframe_reset\",\"write_ms\":{},\"epoch\":{},\"seq\":{},\"rtt_ms\":{},\"lost\":{},\"cong\":{}",
                                                    write_ms, video.header.media_epoch, frame.sequence, rtt, lost, cong
                                                ));
                                            }
                                            if !video.advance(VideoTransition::KeyframeRequest(
                                                MediaResetReason::KeyframeRequested,
                                            )).await? {
                                                break Ok(());
                                            }
                                        }
                                        WriteOutcome::Cancelled => break Ok(()),
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .await;
            if let Some(mut writer) = video.writer.take() {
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

enum VideoTransition<'a> {
    Backlog,
    ProducerBacklog,
    ProducerBacklogWithFirstFrame(&'a Frame),
    KeyframeRequest(MediaResetReason),
    UseFirstFrame {
        capture: VerifiedCapture,
        first_frame: &'a Frame,
        on_epoch_switch: Option<Box<dyn FnOnce() + Send + Sync>>,
    },
}

struct VideoGeneration<'a> {
    writer: Option<MediaStreamWriter>,
    header: MediaHeader,
    first_frame_deadline: Option<Instant>,
    last_sequence: Option<u64>,
    fence: &'a MotionFence,
    release: &'a Notify,
    keyframe_requested: &'a AtomicBool,
    recovery_epoch: &'a watch::Sender<Option<u64>>,
    encoder_status: &'a Mutex<Option<VerifiedCapture>>,
    backlog: &'a BacklogSignal,
    control: &'a audio_session::HostControlSender,
    cancel: &'a CancellationToken,
    done: &'a CancellationToken,
}

impl VideoGeneration<'_> {
    /// True once the reset is queued; transport delivery belongs to the control writer.
    async fn advance(&mut self, transition: VideoTransition<'_>) -> io::Result<bool> {
        let producer_gap = matches!(
            &transition,
            VideoTransition::ProducerBacklog | VideoTransition::ProducerBacklogWithFirstFrame(_)
        );
        let wait_for_keyframe = !matches!(
            &transition,
            VideoTransition::UseFirstFrame { .. } | VideoTransition::ProducerBacklogWithFirstFrame(_)
        );
        let (reason, on_epoch_switch) = match transition {
            VideoTransition::Backlog | VideoTransition::ProducerBacklog => {
                (MediaResetReason::SendBacklog, None)
            }
            VideoTransition::ProducerBacklogWithFirstFrame(first_frame) => {
                wire::validate_first(self.header.codec, first_frame)?;
                (MediaResetReason::SendBacklog, None)
            }
            VideoTransition::KeyframeRequest(reason) => (reason, None),
            VideoTransition::UseFirstFrame {
                capture,
                first_frame,
                on_epoch_switch,
            } => {
                wire::validate_first(capture.codec, first_frame)?;
                self.header.codec = capture.codec;
                self.header.width = capture.width;
                self.header.height = capture.height;
                *self
                    .encoder_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(capture);
                let _ = self.backlog.take();
                (MediaResetReason::SettingsChanged, on_epoch_switch)
            }
        };
        self.header.media_epoch = self
            .header
            .media_epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("desktop media epoch exhausted"))?;
        if self.fence.begin_reset(self.header.media_epoch) {
            self.release.notify_one();
        }
        if let Some(mut old) = self.writer.take() {
            // A full capture queue says nothing about a partially delivered
            // bootstrap. Fence input immediately, but don't truncate that AU
            // on each producer overflow while it is making forward progress.
            if producer_gap && old.flight.bootstrap.is_some() {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        old.reset(MEDIA_RESET_STOPPED);
                        return Ok(false);
                    }
                    _ = self.done.cancelled() => {
                        old.reset(MEDIA_RESET_STOPPED);
                        return Ok(false);
                    }
                    _ = old.drain_bootstrap() => {}
                }
                // Do NOT consume `self.backlog` here: if the producer shed
                // dependent frames *during* `drain_bootstrap`, that signal
                // belongs to the post-bootstrap chain and must stay armed so
                // the media loop requests a fresh IDR instead of deadlocking.
            }
            old.reset(reset_code(reason));
        }
        if wait_for_keyframe {
            self.keyframe_requested.store(true, Ordering::Release);
        }
        self.recovery_epoch
            .send_replace(wait_for_keyframe.then_some(self.header.media_epoch));
        self.first_frame_deadline = wait_for_keyframe.then(|| Instant::now() + OPEN_TIMEOUT);
        self.last_sequence = None;
        let encoder = self
            .encoder_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| io::Error::other("missing active capture at video reset"))?;
        let reset = HostControl::MediaReset {
            geometry_generation: self.header.media_epoch,
            rotation: encoder.rotation,
            media_epoch: self.header.media_epoch,
            reason,
            codec: self.header.codec,
            width: self.header.width,
            height: self.header.height,
            encoder_name: encoder.encoder_name,
        };
        let queued = self.control.send(self.cancel, self.done, reset).await?;
        if queued && let Some(callback) = on_epoch_switch {
            callback();
        }
        Ok(queued)
    }

    async fn write_first_frame(
        &mut self,
        connection: &MemberConnection,
        frame: &Frame,
        backlog_resets: &AtomicU64,
    ) -> io::Result<bool> {
        let Some(mut fresh) =
            open_media_stream_cancellable(connection, &self.header, self.cancel, self.done).await?
        else {
            return Ok(false);
        };
        let written = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                fresh.reset(MEDIA_RESET_STOPPED);
                return Ok(false);
            }
            _ = self.done.cancelled() => {
                fresh.reset(MEDIA_RESET_STOPPED);
                return Ok(false);
            }
            outcome = fresh.bootstrap(frame) => outcome.is_ok(),
        };
        if !written {
            fresh.reset(MEDIA_RESET_BACKLOG);
            backlog_resets.fetch_add(1, Ordering::Release);
            return self.advance(VideoTransition::Backlog).await;
        }
        // A producer can lose the *next* dependent chain during bootstrap.
        // Leave that signal armed for the media loop.
        self.recovery_epoch.send_replace(None);
        self.writer = Some(fresh);
        self.first_frame_deadline = None;
        self.last_sequence = Some(frame.sequence);
        self.fence
            .mark_sent(self.header.media_epoch, frame.sequence);
        Ok(true)
    }
}

// QUIC ACK is a delivery frontier, never an input grant. The first
// independently decodable picture has its own progress and total budgets.
struct VideoFlight {
    deltas: miocube_core::data_stream::DeltaFlight,
    oldest: Option<Instant>,
    bootstrap: Option<(u64, Instant)>,
    last_ack: u64,
    progressed: Instant,
    delta_origin: Instant,
}

impl VideoFlight {
    fn new(now: Instant) -> Self {
        Self {
            deltas: Default::default(),
            oldest: None,
            bootstrap: None,
            last_ack: 0,
            progressed: now,
            delta_origin: now,
        }
    }

    fn observe(&mut self, now: Instant, ack: u64) {
        if ack > self.last_ack {
            self.last_ack = ack;
            self.progressed = now;
        }
        if self.bootstrap.is_some_and(|(end, _)| ack >= end) {
            self.bootstrap = None;
            self.delta_origin = now;
        }
        self.oldest = self.deltas.advance(ack);
    }

    fn deadline(&self, budget: Duration, writing: Option<Instant>) -> Option<Instant> {
        if let Some((_, hard)) = self.bootstrap {
            return Some(hard.min(self.progressed + Duration::from_secs(2)));
        }
        self.oldest
            .or(writing)
            .map(|t| t.max(self.delta_origin) + budget)
    }

    async fn expired(
        &mut self,
        monitor: Option<miocube_core::data_stream::DeliveryMonitor>,
        budget: Duration,
        writing: Option<Instant>,
    ) {
        loop {
            let Some(deadline) = self.deadline(budget, writing) else {
                return std::future::pending().await;
            };
            tokio::time::sleep_until(deadline).await;
            let now = Instant::now();
            if let Some(ref monitor) = monitor {
                let Some((_, ack, _)) = monitor.progress() else {
                    return;
                };
                self.observe(now, ack);
            }
            if self.deadline(budget, writing).is_some_and(|end| end <= now) {
                return;
            }
        }
    }
}

struct MediaStreamWriter {
    flight: VideoFlight,
    writer: DataWriter,
    _lease: MemberStreamLease,
}

impl MediaStreamWriter {
    async fn bootstrap(&mut self, frame: &Frame) -> io::Result<()> {
        let start = Instant::now();
        let hard = start + VIDEO_IDLE;
        let monitor = self.writer.delivery_monitor();
        self.flight.progressed = start;
        self.flight.bootstrap = Some((u64::MAX, hard));
        tokio::select! {
            result = wire::write_media_frame(&mut self.writer, frame) => result?,
            _ = self.flight.expired(monitor, VIDEO_IDLE, None) => return Err(io::ErrorKind::TimedOut.into()),
        }
        if let Some((end, ack, _)) = self.writer.delivery_progress() {
            self.flight.bootstrap = Some((end, hard));
            self.flight.observe(Instant::now(), ack);
        } else {
            self.flight.bootstrap = None;
        }
        Ok(())
    }

    async fn drain_bootstrap(&mut self) {
        while let Some((_, hard)) = self.flight.bootstrap {
            let Some((_, ack, _)) = self.writer.delivery_progress() else {
                break;
            };
            let now = Instant::now();
            let cutoff = hard.min(self.flight.progressed + Duration::from_secs(2));
            self.flight.observe(now, ack);
            if self.flight.bootstrap.is_none() || now >= cutoff {
                break;
            }
            tokio::time::sleep_until(cutoff.min(now + Duration::from_millis(16))).await;
        }
    }

    fn record_delta(&mut self, started: Instant) -> bool {
        let Some((end, ack, _)) = self.writer.delivery_progress() else {
            return true;
        };
        self.flight.observe(Instant::now(), ack);
        if !self.flight.deltas.record(end, started) {
            return false;
        }
        self.flight.oldest = self.flight.deltas.advance(ack);
        true
    }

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

fn reset_code(reason: MediaResetReason) -> u32 {
    match reason {
        MediaResetReason::SendBacklog => MEDIA_RESET_BACKLOG,
        MediaResetReason::KeyframeRequested => MEDIA_RESET_KEYFRAME,
        MediaResetReason::SettingsChanged => MEDIA_RESET_SETTINGS,
    }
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
                flight: VideoFlight::new(Instant::now()),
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
    stream: MediaStreamReader,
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
    header: [u8; wire::MEDIA_FRAME_HEADER_BYTES],
    header_read: usize,
    payload: Option<Vec<u8>>,
    payload_read: usize,
    bootstrap_progress: Option<Instant>,
}

impl MediaStreamReader {
    fn new(reader: DataReader, transport: ServiceTransport) -> Self {
        Self {
            reader,
            _transport: transport,
            header: [0u8; wire::MEDIA_FRAME_HEADER_BYTES],
            header_read: 0,
            payload: None,
            payload_read: 0,
            bootstrap_progress: Some(Instant::now()),
        }
    }

    fn stop(&mut self, code: u32) {
        self.reader.stop(code);
    }

    async fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        while self.header_read < self.header.len() {
            let read = self.reader.read_raw(&mut self.header[self.header_read..]);
            let n = if let Some(last) = self.bootstrap_progress {
                tokio::time::timeout_at(last + Duration::from_secs(2), read)
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
            } else {
                read.await?
            };
            if self.bootstrap_progress.is_some() {
                self.bootstrap_progress = Some(Instant::now());
            }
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
            let (_, _, _, length) = Frame::decode_header(&self.header)?;
            #[cfg(windows)]
            let padding = miocube_windows_media::HwZeroCopyDecoder::INPUT_PADDING;
            #[cfg(not(windows))]
            let padding = 0;
            let mut bytes = Vec::with_capacity(length + padding);
            bytes.resize(length, 0);
            self.payload = Some(bytes);
        }
        let payload = self.payload.as_mut().expect("payload initialized");
        while self.payload_read < payload.len() {
            let read = self.reader.read_raw(&mut payload[self.payload_read..]);
            let n = if let Some(last) = self.bootstrap_progress {
                tokio::time::timeout_at(last + Duration::from_secs(2), read)
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
            } else {
                read.await?
            };
            if self.bootstrap_progress.is_some() {
                self.bootstrap_progress = Some(Instant::now());
            }
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.payload_read += n;
        }
        self.bootstrap_progress = None;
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
    ready: ServerReady,
    session_id: u64,
    media_epoch: u64,
    audio_epoch: u64,
    audio_state: AudioHostState,
    host_muted: bool,
    video: ViewerVideo,
    input: ViewerInput,
    audio: Option<AudioStreamReceiver>,
    transport: ServiceTransport,
    pub(crate) path_monitor: Option<DesktopPathMonitor>,
    displays: DisplayTopology,
}

impl Viewer {
    pub fn ready(&self) -> &ServerReady {
        &self.ready
    }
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
        self.video.codec()
    }

    pub fn encoder_name(&self) -> Option<&str> {
        self.video.encoder_name()
    }

    pub fn frame_size(&self) -> (u32, u32) {
        self.video.frame_size()
    }

    pub fn route(&self) -> Option<(MemberPathKind, Option<u64>)> {
        self.path_monitor.as_ref()?.route()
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
    host_telemetry: Option<u64>,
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
            HostControl::InputsChanged { .. }
            | HostControl::InputGranted { .. }
            | HostControl::Released { .. }
            | HostControl::KeepAlive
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
            HostControl::HostTelemetry { encode_us } => {
                guard.host_telemetry = Some(encode_us);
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
                    return Some(Ok(wire::cursor(msg)));
                }
                if let Some(msg) = guard.ctrl_alt_del_result.take() {
                    guard.activity = false;
                    return Some(Ok(msg));
                }
                if let Some(encode_us) = guard.host_telemetry.take() {
                    guard.activity = false;
                    return Some(Ok(HostControl::HostTelemetry { encode_us }));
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

// Recovery must serialize behind any in-flight reliable input without depending
// on another call to ViewerInput (or on next_event remaining polled).
struct ViewerWriter {
    tx: DataWriter,
    release: Option<InputPacket>,
    finished: bool,
}

type SharedWriter = Arc<tokio::sync::Mutex<ViewerWriter>>;
type SharedVideoEpoch = Arc<Mutex<wire::VideoEpoch>>;

pub struct ViewerVideo {
    control_mailbox: Arc<VideoControlMailbox>,
    media_rx: mpsc::Receiver<IncomingMedia>,
    audio_cancel_error: Arc<Mutex<Option<io::ErrorKind>>>,
    current_media: Option<MediaStreamReader>,
    pending_media: Option<IncomingMedia>,
    codecs: Vec<Codec>,
    rotation: Rotation,
    epoch: SharedVideoEpoch,
    codec: Codec,
    encoder_name: Option<String>,
    width: u32,
    height: u32,
    bootstrap_deadline: Option<Instant>,
    session_id: u64,
    writer: std::sync::Weak<tokio::sync::Mutex<ViewerWriter>>,
    displays: DisplayTopology,
    _session_guard: Arc<tokio_util::sync::DropGuard>,
    _registration: Arc<ViewerRegistration>,
    _transport: ServiceTransport,
    #[cfg(windows)]
    _high_res_timer: WindowsHighResTimerGuard,
}

impl ViewerVideo {
    /// Latest host display topology known to this viewer.
    pub fn displays(&self) -> &DisplayTopology {
        &self.displays
    }

    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub fn current_media_epoch(&self) -> u64 {
        self.epoch.lock().unwrap().epoch()
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn frame_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn encoder_name(&self) -> Option<&str> {
        self.encoder_name.as_deref()
    }

    fn recover_reader(&mut self, epoch: u64) {
        self.current_media = None;
        self.bootstrap_deadline
            .get_or_insert_with(|| Instant::now() + VIDEO_IDLE);
        let Some(writer) = self.writer.upgrade() else {
            return;
        };
        let state = self.epoch.clone();
        let mailbox = self.control_mailbox.clone();
        tokio::spawn(async move {
            let mut writer = writer.lock().await;
            // Media can end before the host's control reset arrives. After
            // local FIN, let the control reader report the host's stop reason.
            if writer.finished {
                return;
            }
            if writer
                .release
                .as_ref()
                .is_some_and(|p| p.stamp.media_epoch == epoch)
            {
                let packet = writer.release.take().unwrap();
                if let Err(e) = writer.tx.write_control(&ViewerControl::Input(packet)).await {
                    mailbox.push_error(remote_stream_error(e));
                    return;
                }
            }
            if state.lock().unwrap().epoch() != epoch {
                return;
            }
            if let Err(e) = writer
                .tx
                .write_control(&ViewerControl::RequestKeyframe {
                    media_epoch: epoch,
                    reason: KeyframeReason::SequenceGap,
                })
                .await
            {
                mailbox.push_error(remote_stream_error(e));
            }
        });
    }

    fn epoch_reset(&self, reason: MediaResetReason) -> ViewerMediaEvent {
        ViewerMediaEvent::EpochReset {
            media_epoch: self.current_media_epoch(),
            reason: Some(reason),
            rotation: self.rotation,
            codec: self.codec,
            encoder_name: self.encoder_name.clone(),
            width: self.width,
            height: self.height,
        }
    }

    /// Reads the next desktop media event: a video frame, a host-driven media
    /// epoch reset (carrying the new epoch metadata without tearing down the
    /// control session), or a detected sequence gap.
    pub async fn next_event(&mut self) -> io::Result<ViewerMediaEvent> {
        let mut deadline = Instant::now() + VIDEO_IDLE;
        loop {
            let wait_until = self.bootstrap_deadline.unwrap_or(deadline);
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(wait_until) => {
                    let epoch = self.current_media_epoch();
                    self.epoch.lock().unwrap().retire(epoch);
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
                            geometry_generation, rotation, media_epoch,
                            reason,
                            codec,
                            encoder_name,
                            width,
                            height,
                        }) => {
                            deadline = Instant::now() + VIDEO_IDLE;
                            if !self.codecs.contains(&codec) || geometry_generation != media_epoch || media_epoch == 0 {
                                return Err(io::Error::new(io::ErrorKind::InvalidData,"invalid desktop reset plan"));
                            }
                            let current = self.current_media_epoch();
                            if media_epoch > current {
                                wire::validate_stream_size(width, height)?;
                                if let Some(mut old) = self.current_media.take() {
                                    old.stop(MEDIA_RESET_STOPPED);
                                }
                                self.rotation = rotation;
                                *self.epoch.lock().unwrap() = wire::VideoEpoch::announced(MediaHeader {
                                    session_id: self.session_id, media_epoch, codec, width, height,
                                });
                                self.codec = codec;
                                self.encoder_name = encoder_name;
                                self.width = width;
                                self.height = height;
                                self.bootstrap_deadline.get_or_insert_with(|| Instant::now() + VIDEO_IDLE);
                                if self.pending_media.as_ref().is_some_and(|m| m.header.media_epoch <= media_epoch) {
                                    let mut pending = self.pending_media.take().unwrap();
                                    if self.epoch.lock().unwrap().attach(pending.header)? {
                                        self.current_media = Some(pending.stream);
                                    } else {
                                        pending.stream.stop(MEDIA_RESET_STOPPED);
                                    }
                                }
                                return Ok(self.epoch_reset(reason));
                            }
                        }
                        Ok(HostControl::InputsChanged{..}) | Ok(HostControl::InputGranted{..}) | Ok(HostControl::Released{..}) | Ok(HostControl::KeepAlive)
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
                        Ok(HostControl::HostTelemetry { encode_us }) => {
                            return Ok(ViewerMediaEvent::HostTelemetry { encode_us });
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
                    let header = incoming.header;
                    let current = self.current_media_epoch();
                    if header.media_epoch > current {
                        if self.pending_media.as_ref().is_some_and(|m|m.header.media_epoch>=header.media_epoch){
                            incoming.stream.stop(MEDIA_RESET_STOPPED);
                        }else if let Some(mut old)=self.pending_media.replace(incoming){
                            old.stream.stop(MEDIA_RESET_STOPPED);
                        }
                        continue;
                    }
                    if self.epoch.lock().unwrap().attach(header)? {
                        self.current_media = Some(incoming.stream);
                    } else {
                        incoming.stream.stop(MEDIA_RESET_STOPPED);
                    }
                }
                frame = async {
                    self.current_media
                        .as_mut()
                        .expect("guarded by is_some")
                        .read_frame()
                        .await
                }, if self.current_media.is_some() => {
                    // Validate and retire under the same lock used by input. A
                    // reset already received by the demux owns its own recovery.
                    let (media_epoch, gap) = {
                        let mut video = self.epoch.lock().unwrap();
                        let media_epoch = video.epoch();
                        let gap = if let Ok(Some(frame)) = frame {
                            if video.accept(&frame).is_ok() {
                                self.bootstrap_deadline = None;
                                return Ok(ViewerMediaEvent::Frame { media_epoch, frame });
                            }
                            video.expected_sequence().map(|expected| (expected, frame.sequence))
                        } else {
                            None
                        };
                        if !video.retire(media_epoch) {
                            self.current_media = None;
                            continue;
                        }
                        (media_epoch, gap)
                    };
                    self.recover_reader(media_epoch);
                    if let Some((expected, got)) = gap {
                        return Ok(ViewerMediaEvent::SequenceGap { media_epoch, expected, got });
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
                | ViewerMediaEvent::CtrlAltDelResult { .. }
                | ViewerMediaEvent::HostTelemetry { .. } => {}
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ViewerCapabilities {
    pub codecs: Vec<Codec>,
    /// Measured startup combinations. A strict desktop viewer may request
    /// just its current settings by leaving this empty.
    pub profiles: Vec<VideoProfile>,
    pub strict_codec: bool,
    pub inputs: InputCapabilities,
    pub opus_48k_stereo: bool,
    pub datagrams: bool,
}

impl ViewerCapabilities {
    pub fn desktop(preferred: Codec) -> Self {
        let mut codecs = vec![preferred];
        codecs.extend(
            [Codec::Av1, Codec::Hevc, Codec::H264]
                .into_iter()
                .filter(|c| *c != preferred),
        );
        Self {
            codecs,
            profiles: Vec::new(),
            strict_codec: false,
            inputs: InputCapabilities::WINDOWS,
            opus_48k_stereo: true,
            datagrams: true,
        }
    }

    /// Scope the input offer before opening a member stream, leaving media and
    /// transport capabilities unchanged.
    pub fn with_input_intent(mut self, intent: ViewerInputIntent) -> Self {
        self.inputs = intent.offered(self.inputs);
        self
    }
}

#[cfg(test)]
#[test]
fn viewer_input_intent_preserves_the_media_offer() {
    let supported = ViewerCapabilities::desktop(Codec::H264);
    assert_eq!(
        supported
            .clone()
            .with_input_intent(ViewerInputIntent::Interactive),
        supported
    );
    assert_eq!(
        supported
            .clone()
            .with_input_intent(ViewerInputIntent::ViewOnly),
        ViewerCapabilities {
            inputs: InputCapabilities::default(),
            ..supported
        }
    );
}

/// Receiver-side decision only. IPC egress may retain a decodable prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoAdmission {
    Ignore,
    Replace,
    Append,
    Recover,
}

pub struct ViewerGop {
    generation: u64,
    waiting: bool,
}

impl ViewerGop {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            waiting: true,
        }
    }

    pub fn reset(&mut self, generation: u64) -> bool {
        if generation < self.generation {
            return false;
        }
        *self = Self::new(generation);
        true
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Pass the typed media generation and frame before packing JNI metadata.
    /// The adapter owns queue/age budgets and discards only video on recovery.
    pub fn admit(
        &mut self,
        generation: u64,
        codec: Codec,
        frame: &Frame,
        congested: bool,
    ) -> VideoAdmission {
        let random_access = frame.random_access;
        if generation != self.generation || (self.waiting && !random_access) {
            return VideoAdmission::Ignore;
        }
        if (random_access && wire::validate_first(codec, frame).is_err())
            || (!random_access && congested)
        {
            self.waiting = true;
            return VideoAdmission::Recover;
        }
        if random_access {
            self.waiting = false;
            return VideoAdmission::Replace;
        }
        VideoAdmission::Append
    }
}

/// Transport submission and an observed input grant are distinct facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputReadiness {
    Released,
    Submitted,
    Granted(InputStamp),
}

/// A single retry per real presentation or focus reacquisition, including
/// transports where a successful send means only local queue admission.
#[derive(Default)]
pub struct PresentationRetry {
    pending: Option<(u64, u64, std::time::Instant)>,
}

impl PresentationRetry {
    pub fn presented(&mut self, epoch: u64, sequence: u64, now: std::time::Instant) -> ViewerEvent {
        self.pending = Some((epoch, sequence, now + Duration::from_millis(500)));
        ViewerEvent::Presented {
            media_epoch: epoch,
            sequence,
        }
    }

    pub fn release(&mut self) {
        self.pending = None;
    }

    pub fn retry(
        &mut self,
        epoch: u64,
        readiness: InputReadiness,
        now: std::time::Instant,
    ) -> Option<ViewerEvent> {
        let (media_epoch, sequence, due) = self.pending?;
        if epoch != media_epoch || readiness != InputReadiness::Submitted {
            self.release();
            return None;
        }
        if now < due {
            return None;
        }
        self.release();
        Some(ViewerEvent::Presented {
            media_epoch,
            sequence,
        })
    }
}

pub struct ViewerInput {
    writer: SharedWriter,
    datagrams: Option<ServiceDatagramSender>,
    viewer_audio_enabled: watch::Sender<bool>,
    audio_slot: Arc<audio_session::LatestAudioSlot>,
    grant: watch::Receiver<(InputCapabilities, Option<InputStamp>)>,
    stamp: Option<InputStamp>,
    retired: Option<InputStamp>,
    submitted: Option<u64>,
    seq: u64,
    barrier: u64,
    epoch: SharedVideoEpoch,
    last_pointer: Option<(u16, u16)>,
    requested_epoch: Option<u64>,
}

fn lost_datagram_capability(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::Unsupported
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

impl ViewerInput {
    pub fn uses_datagrams(&self) -> bool {
        self.datagrams.is_some()
    }

    pub fn disable_datagrams(&mut self) {
        self.datagrams = None;
    }

    pub fn capabilities(&self) -> InputCapabilities {
        self.grant.borrow().0
    }

    pub fn readiness(&self) -> InputReadiness {
        if self.capabilities() == InputCapabilities::default() {
            InputReadiness::Released
        } else if let Some(stamp) = self.input_stamp() {
            InputReadiness::Granted(stamp)
        } else if self
            .submitted
            .is_some_and(|e| self.epoch.lock().unwrap().allows_input(e))
        {
            InputReadiness::Submitted
        } else {
            InputReadiness::Released
        }
    }

    pub fn input_stamp(&self) -> Option<InputStamp> {
        if self.grant.has_changed().is_err() {
            return None;
        }
        let stamp = self.grant.borrow().1?;
        (self.submitted == Some(stamp.media_epoch)
            && self.retired != Some(stamp)
            && self.epoch.lock().unwrap().allows_input(stamp.media_epoch))
        .then_some(stamp)
    }

    fn awaiting_bootstrap(&self, media_epoch: u64) -> bool {
        let epoch = self.epoch.lock().unwrap();
        !epoch.live(media_epoch) || epoch.expected_sequence().is_none()
    }

    pub fn next_input_seq(&self) -> Option<u64> {
        let stamp = self.input_stamp()?;
        if self.stamp == Some(stamp) {
            self.seq.checked_add(1)
        } else {
            Some(1)
        }
    }

    pub async fn send_pointer_fallback(&mut self, x: u16, y: u16) -> io::Result<()> {
        self.send_input(ViewerEvent::Pointer { x, y }, false).await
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
        self.writer
            .lock()
            .await
            .tx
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
        self.writer
            .lock()
            .await
            .tx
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
        let mut writer = self.writer.lock().await;
        writer.finished = true;
        writer.tx.finish()
    }

    pub async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        let mut writer = self.writer.lock().await;
        let control = match event {
            ViewerEvent::Presented {
                media_epoch,
                sequence,
            } => {
                if self.input_stamp().is_some()
                    || !self.epoch.lock().unwrap().present(media_epoch, sequence)
                {
                    return Ok(());
                }
                writer
                    .tx
                    .write_control(&ViewerControl::Presented {
                        media_epoch,
                        sequence,
                    })
                    .await
                    .map_err(remote_stream_error)?;
                drop(writer);
                self.submitted = Some(media_epoch);
                if self.input_stamp().is_none()
                    && self.capabilities() != InputCapabilities::default()
                {
                    // Never queue a user event waiting for a future grant.
                    let retired = self.retired;
                    let grant = self.grant.wait_for(|(_, s)| {
                        s.is_some_and(|s| s.media_epoch == media_epoch && Some(s) != retired)
                    });
                    let _ = tokio::time::timeout(Duration::from_millis(400), grant).await;
                }
                return Ok(());
            }
            ViewerEvent::RequestKeyframe {
                media_epoch,
                reason,
            } => {
                // Only the track reader knows whether the bootstrap is still
                // progressing. No decoder can have lost a reference before it.
                if self.awaiting_bootstrap(media_epoch) || self.requested_epoch == Some(media_epoch)
                {
                    return Ok(());
                }
                self.requested_epoch = Some(media_epoch);
                ViewerControl::RequestKeyframe {
                    media_epoch,
                    reason,
                }
            }
            ViewerEvent::KeepAlive => match self.input_stamp() {
                Some(stamp) => ViewerControl::LeasePulse { stamp },
                None => ViewerControl::KeepAlive,
            },
            other => {
                drop(writer);
                if other == ViewerEvent::ReleaseInput {
                    let result = self.send_input(other, false).await;
                    self.submitted = None;
                    return result;
                }
                if self.stamp == self.input_stamp()
                    && self.capabilities().allows(&other)
                    && let Some(pointer) = other.reliable_pointer_before(self.last_pointer)
                {
                    self.send_input(pointer, false).await?;
                }
                return self.send_input(other, true).await;
            }
        };
        writer
            .tx
            .write_control(&control)
            .await
            .map_err(remote_stream_error)
    }

    async fn send_input(&mut self, event: ViewerEvent, allow_ds: bool) -> io::Result<()> {
        let mut writer = self.writer.lock().await;
        let Some(stamp) = self.input_stamp() else {
            return Ok(());
        };
        if !self.capabilities().allows(&event) {
            return Ok(());
        }
        if self.stamp != Some(stamp) {
            self.stamp = Some(stamp);
            self.seq = 0;
            self.barrier = 0;
            self.last_pointer = None;
        }
        let seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("input sequence exhausted"))?;
        match &event {
            ViewerEvent::TouchFrame(f)
                if f.geometry_generation != stamp.geometry_generation || f.seq != seq =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stale touch frame",
                ));
            }
            ViewerEvent::TextCommit(t)
                if t.geometry_generation != stamp.geometry_generation || !t.is_valid() =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid text commit",
                ));
            }
            _ => {}
        }
        let release = event == ViewerEvent::ReleaseInput;
        let packet = InputPacket {
            stamp,
            seq,
            barrier: self.barrier,
            event,
        };
        let cleanup = |barrier| {
            seq.checked_add(1).map(|seq| InputPacket {
                stamp,
                seq,
                barrier,
                event: ViewerEvent::ReleaseInput,
            })
        };
        // Only the wire encoder can confirm a snapshot is datagram-safe.
        if allow_ds
            && let Some(ds) = &self.datagrams
            && packet.event.is_snapshot()
            && let Some(bytes) = packet.encode_datagram()
        {
            let result = ds.send_owned(Bytes::from(bytes));
            if result.is_ok() {
                writer.release = cleanup(self.barrier);
                self.seq = seq;
                if let ViewerEvent::Pointer { x, y } = packet.event {
                    self.last_pointer = Some((x, y));
                }
                return Ok(());
            }
            if result.is_err_and(|e| lost_datagram_capability(e.kind())) {
                self.datagrams = None;
            }
        }
        let positioned = matches!(
            packet.event,
            ViewerEvent::Pointer { .. } | ViewerEvent::RelativePointer { .. }
        );
        writer
            .tx
            .write_control(&ViewerControl::Input(packet))
            .await
            .map_err(remote_stream_error)?;
        writer.release = if release { None } else { cleanup(seq) };
        drop(writer);
        self.seq = seq;
        self.barrier = seq;
        if positioned || release {
            self.last_pointer = None;
        }
        if release {
            self.stamp = None;
            self.retired = Some(stamp);
            let _ = tokio::time::timeout(
                Duration::from_millis(400),
                self.grant.wait_for(|(_, s)| *s != Some(stamp)),
            )
            .await;
        }
        Ok(())
    }
}

struct ViewerChannels {
    media: mpsc::Sender<IncomingMedia>,
    audio: Arc<audio_session::LatestAudioSlot>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StreamSuspension {
    Running,
    Draining,
    Suspended,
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
    suspended: bool,
    host: Option<InstalledHost>,
    access: Option<Arc<ServiceAccess>>,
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
    encoder: Arc<Mutex<Option<VerifiedCapture>>>,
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

fn stream_declaration(access: &ServiceAccess) -> Option<ServiceDeclaration> {
    access
        .ledger
        .declaration(access.local, Service::DesktopStream)
}

/// Switching off detaches the provider without losing its capability. On Linux
/// a saved ON switch still needs an eligible session or a restored provider.
pub(crate) fn stream_capable(access: &ServiceAccess) -> bool {
    stream_declaration(access).map_or(cfg!(windows), |declaration| {
        declaration.capable && (!cfg!(target_os = "linux") || !declaration.enabled)
    })
}

fn persisted_master_enabled(access: &ServiceAccess) -> bool {
    access.member(access.local) && stream_declaration(access).is_some_and(|d| d.enabled)
}

fn persisted_allowed_members(access: &ServiceAccess) -> BTreeSet<VerifyingKey> {
    if !access.member(access.local) {
        return BTreeSet::new();
    }
    let rule = access
        .ledger
        .rule(access.local, Service::DesktopStream)
        .rule;
    if rule.members {
        access
            .auth
            .nodes()
            .into_iter()
            .map(|(peer, _)| peer)
            .filter(|peer| *peer != access.local && rule.allows_member(*peer))
            .collect()
    } else {
        rule.allowed
            .into_iter()
            .filter(|peer| {
                *peer != access.local && access.member(*peer) && !rule.denied.contains(peer)
            })
            .collect()
    }
}

fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    if !access.member(access.local) || !access.member(peer) || peer == access.local {
        return false;
    }
    let rule = access
        .ledger
        .rule(access.local, Service::DesktopStream)
        .rule;
    if !rule.allows_member(peer) {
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
        let active_encoder = state.active.as_ref().and_then(|active| {
            active
                .encoder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        let active_audio = state
            .active
            .as_ref()
            .and_then(|active| *active.audio.lock().unwrap_or_else(|e| e.into_inner()));
        let enabled = state
            .access
            .as_deref()
            .is_some_and(persisted_master_enabled);
        let allowed = state
            .access
            .as_deref()
            .map(persisted_allowed_members)
            .unwrap_or_default();
        DesktopStreamStatus {
            enabled,
            host_ready: !state.suspended && state.host.is_some(),
            allowed,
            viewer: state.active.as_ref().map(|active| active.peer),
            encoder: active_encoder.as_ref().map(|capture| capture.codec),
            capture_fps: active_encoder.as_ref().and_then(|capture| capture.fps),
            encoder_backend: active_encoder
                .as_ref()
                .and_then(|capture| capture.encoder_name.as_deref())
                .map(EncoderLabel::new),
            route: state
                .active
                .as_ref()
                .and_then(|active| active.transport.member_connection())
                .and_then(|connection| SelectedDesktopPath::read(&connection, classify)?.kind),
            audio_state: active_audio.map(|(audio_state, _)| audio_state),
            host_muted: active_audio.is_some_and(|(_, muted)| muted),
            last_issue: state.last_issue.map(|(issue, _)| issue),
            last_issue_at: state.last_issue.map(|(_, at)| at),
        }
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
        let _ = self.drain_active().await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn suspension(&self) -> StreamSuspension {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match (state.suspended, state.active.is_some()) {
            (false, _) => StreamSuspension::Running,
            (true, true) => StreamSuspension::Draining,
            (true, false) => StreamSuspension::Suspended,
        }
    }

    /// Keep the installed provider and its policy, but close admission before
    /// revoking the current viewer. Reopening needs no policy write.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn set_suspended(&self, suspended: bool) -> io::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspended = suspended;
        if suspended && self.suspension() == StreamSuspension::Draining {
            self.drain_active().await?;
        }
        Ok(())
    }

    async fn drain_active(&self) -> io::Result<()> {
        let mut released = self.released.subscribe();
        let deadline = tokio::time::Instant::now() + CLOSE_BUDGET;
        loop {
            released.borrow_and_update();
            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match &state.active {
                    None => return Ok(()),
                    Some(active) => {
                        if !active.cancel.is_cancelled() {
                            if state.suspended {
                                active.cancel.cancel();
                                active
                                    .transport
                                    .abort(STOP_TRAY_EXIT, b"desktop apps paused");
                            } else {
                                active.revoke();
                            }
                        }
                    }
                }
            }
            if !matches!(
                tokio::time::timeout_at(deadline, released.changed()).await,
                Ok(Ok(()))
            ) {
                if self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active
                    .is_none()
                {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "桌面串流尚未完成清理，请稍后重试",
                ));
            }
        }
    }

    pub(crate) fn disconnect_active_viewer(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = &state.active else {
            return false;
        };
        if !active.cancel.is_cancelled() {
            active.revoke();
        }
        true
    }

    pub(crate) fn persisted_enabled(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.host.is_some()
            || state
                .access
                .as_deref()
                .is_some_and(persisted_master_enabled)
    }

    fn set_host(&self, host: Option<InstalledHost>, access: &ServiceAccess) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if host.is_none()
            && let Some(active) = &state.active
        {
            active.revoke();
        }
        state.access = Some(Arc::new(access.clone()));
        state.host = host;
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }

    pub(crate) fn enforce_shared_access(&self, access: Arc<ServiceAccess>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &state.active
            && !permitted(&access, active.peer)
            && !active.cancel.is_cancelled()
        {
            active.revoke();
            state.last_issue = Some((StreamIssue::Denied, IssueTime::now()));
        }
        state.access = Some(access);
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
        let Some(parsed) = InputPacket::decode_datagram(&packet) else {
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
        let (_writer, reader) = data.split();
        let mut stream = MediaStreamReader::new(reader, transport);
        let Ok(Ok(header)) = tokio::time::timeout(
            MEDIA_HEADER_TIMEOUT,
            wire::read_media_header(&mut stream.reader),
        )
        .await
        else {
            stream.stop(MEDIA_RESET_STOPPED);
            return;
        };
        let sender = self
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(peer, header.session_id))
            .map(|channels| channels.media.clone());
        let Some(sender) = sender else {
            stream.stop(MEDIA_RESET_STOPPED);
            return;
        };
        let _ = sender.send(IncomingMedia { header, stream }).await;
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
            Arc<Mutex<Option<VerifiedCapture>>>,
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
                if state.suspended {
                    return Err(STOP_TRAY_EXIT);
                }
                if state.host.is_none() {
                    return Err(STOP_DENIED);
                }
                if let Some(active) = &state.active {
                    let stale = active.cancel.is_cancelled() || active.transport.is_disconnected();
                    if active.peer != peer && !stale {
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

    pub(crate) async fn receive(
        self: &Arc<Self>,
        transport: ServiceTransport,
        resources: &ResourceEndpoint,
    ) {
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
            let mut hello: ClientHello = tokio::time::timeout(
                OPEN_TIMEOUT,
                control_rx.read_control_limited(wire::HELLO_BYTES),
            )
            .await??;
            if hello.validate().is_err() {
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
            hello.datagrams &= transport.datagrams(wire::MAX_DATAGRAM_BYTES).is_some();
            let motion_fence = Arc::new(MotionFence::new(
                *transport.remote_id().as_bytes(),
                hello.session_id,
            ));
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = state.active.as_mut() {
                    active.motion_fence = Some(motion_fence.clone());
                }
            }
            let initial_settings = hello.settings;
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
                classify: Arc::new(resources.member_path_classifier()),
                session_id: hello.session_id,
                granted: InputCapabilities::default(),
                audio_capture: AudioCaptureKind::None,
                availability: HostInputAvailability(watch::channel(hello.inputs).0),
                offer: hello,
                initial_settings,
                settings_tx,
                cancel: cancel.clone(),
                session_done,
                ready_tx,
                encoder,
                motion_fence,
                recovery_epoch: watch::channel(None).0,
                delivered: Arc::default(),
                keyframe_requested: Arc::new(AtomicBool::new(false)),
                backlog_signal: BacklogSignal::default(),
                media_backlog_resets: Arc::new(AtomicU64::new(0)),
                backlog_budget: DEFAULT_BACKLOG_BUDGET,
                topology: DisplayTopology::default(),
                initial_audio_state: AudioHostState::Unavailable,
                initial_host_muted: false,
                audio_status,
                sas_dispatcher: Some(Arc::new(HostSasAdapter(host.provider.clone()))),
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
                let run = host.provider.serve(session);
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

    /// Disconnect the active remote viewer immediately without changing
    /// host enablement or the persisted member allowlist.
    pub fn disconnect_desktop_stream_viewer(&self) -> bool {
        self.runtime().desktop_stream.disconnect_active_viewer()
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
        self.update_desktop_stream_policy(move |access| {
            if !access.member(access.local) {
                return Err("desktop sharing requires a member node".into());
            }
            let service = Service::DesktopStream;
            let capable =
                host.is_some() || stream_declaration(access).map_or(cfg!(windows), |d| d.capable);
            let action = access
                .declaration_change(service, capable, enabled)
                .or_else(|| access.refresh_declaration(service, capable, enabled));
            let installed = if enabled {
                Some(host.clone().map(|provider| InstalledHost { provider }))
            } else {
                Some(None)
            };
            Ok((action, installed))
        })
        .await
        .map(|_| ())?;
        if enabled {
            let _ = self
                .update_desktop_stream_policy(move |access| {
                    if !access.member(access.local) {
                        return Ok((None, None));
                    }
                    let service = Service::DesktopStream;
                    let current = access.ledger.rule(access.local, service);
                    if current.revision.is_some()
                        || current.rule.members
                        || !current.rule.allowed.is_empty()
                    {
                        return Ok((None, None));
                    }
                    let mut rule = current.rule;
                    rule.members = true;
                    rule.guests = false;
                    Ok((
                        Some(ServiceAction::SetRule {
                            provider: access.local,
                            service,
                            previous: current.revision,
                            rule,
                        }),
                        None,
                    ))
                })
                .await;
        }
        Ok(())
    }

    /// Persistently allow or subtract-deny a member for `Service::DesktopStream`.
    ///
    /// Preserves `current.rule.members` so single-device toggles act as subtraction
    /// when all-member access is enabled. Revoking an actively viewing member
    /// immediately disconnects that viewer and releases held inputs.
    pub async fn set_desktop_stream_member_allowed(
        &self,
        peer: VerifyingKey,
        allowed: bool,
    ) -> Result<(), ClientError> {
        self.update_desktop_stream_policy(move |access| {
            if !access.member(access.local)
                || (allowed && (peer == access.local || !access.member(peer)))
            {
                return Err("desktop sharing requires another admitted member".into());
            }
            let service = Service::DesktopStream;
            let current = access.ledger.rule(access.local, service);
            let mut rule = current.rule.clone();
            rule.guests = false;
            rule.set_peer_allowed(peer, allowed);
            let action = (current.rule != rule).then_some(ServiceAction::SetRule {
                provider: access.local,
                service,
                previous: current.revision,
                rule,
            });
            Ok((action, None))
        })
        .await
        .map(|_| ())
    }

    /// Restore `InstalledHost` on startup when the persisted service policy has
    /// the desktop stream host master toggle enabled.
    pub async fn restore_desktop_stream_host(
        &self,
        host: Arc<dyn DesktopStreamHost>,
    ) -> Result<bool, ClientError> {
        self.update_desktop_stream_policy(move |access| {
            if !persisted_master_enabled(access) {
                return Ok((None, None));
            }
            let service = Service::DesktopStream;
            let action = access
                .declaration_change(service, true, true)
                .or_else(|| access.refresh_declaration(service, true, true));
            Ok((
                action,
                Some(Some(InstalledHost {
                    provider: host.clone(),
                })),
            ))
        })
        .await
    }

    async fn update_desktop_stream_policy(
        &self,
        prepare: impl Fn(
            &ServiceAccess,
        )
            -> Result<(Option<ServiceAction>, Option<Option<InstalledHost>>), ClientError>
        + Send
        + 'static,
    ) -> Result<bool, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let commits = runtime.removal_commits.clone();
        let ready = runtime.clone();
        commits
            .spawn(async move {
                runtime
                    .policy
                    .commit_desktop_stream(
                        move |access| {
                            ready.require_ready()?;
                            prepare(access)
                        },
                        |host, access| {
                            if let Some(host) = host {
                                runtime.desktop_stream.set_host(host, access);
                                true
                            } else {
                                false
                            }
                        },
                    )
                    .await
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
        self.open_desktop_stream_with_input_intent_at(
            target,
            settings,
            ViewerInputIntent::Interactive,
        )
        .await
    }

    /// Open with an input intent that applies for this entire viewer session.
    /// Reopens must pass the original intent.
    pub async fn open_desktop_stream_with_input_intent_at(
        &self,
        target: EndpointAddr,
        settings: StreamSettings,
        intent: ViewerInputIntent,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_with_capabilities_at(
            target,
            settings,
            ViewerCapabilities::desktop(settings.codec).with_input_intent(intent),
        )
        .await
    }

    pub async fn open_desktop_stream_with_capabilities_at(
        &self,
        target: EndpointAddr,
        settings: StreamSettings,
        capabilities: ViewerCapabilities,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_with_offer_at(target, async { Ok((settings, capabilities)) })
            .await
    }

    /// Overlap member acquisition with an independently cancellable offer.
    /// No service stream or viewer registration exists until both succeed.
    pub async fn open_desktop_stream_with_offer_at(
        &self,
        target: EndpointAddr,
        offer: impl Future<Output = Result<(StreamSettings, ViewerCapabilities), ClientError>>,
    ) -> Result<Viewer, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let peer_key = VerifyingKey::from_bytes(target.id.as_bytes())?;
        let (contact, (settings, capabilities)) = tokio::try_join!(
            runtime
                .resources
                .dial_service(target, MemberService::DesktopStream),
            offer
        )?;
        runtime.require_ready()?;
        let session_id = loop {
            let id = rand::random::<u64>();
            if id != 0 {
                break id;
            }
        };
        let (registration, media_rx, audio_slot) =
            runtime.desktop_stream.register_viewer(peer_key, session_id);
        let transport = contact.open(MemberService::DesktopStream).await?;
        let mut datagrams = transport.datagrams(wire::MAX_DATAGRAM_BYTES);
        let data = transport.stream(true).await?;
        let (mut control_tx, mut control_rx) = data.split();

        let hello = ClientHello {
            version: PROTOCOL_VERSION,
            session_id,
            settings,
            codecs: capabilities.codecs.clone(),
            profiles: if capabilities.profiles.is_empty() {
                if capabilities.strict_codec {
                    vec![settings.into()]
                } else {
                    capabilities
                        .codecs
                        .iter()
                        .copied()
                        .map(|codec| VideoProfile {
                            codec,
                            resolution_cap: settings.resolution_cap,
                            target_fps: settings.target_fps,
                        })
                        .collect()
                }
            } else {
                capabilities.profiles
            },
            strict_codec: capabilities.strict_codec,
            inputs: capabilities.inputs,
            opus_48k_stereo: capabilities.opus_48k_stereo,
            datagrams: capabilities.datagrams && datagrams.is_some(),
        };
        hello.validate()?;
        let ready = tokio::time::timeout(OPEN_TIMEOUT, async {
            control_tx
                .write_control_limited(&hello, wire::HELLO_BYTES)
                .await
                .map_err(remote_stream_error)?;
            let response: HostHandshake = control_rx
                .read_control_limited(wire::HOST_CONTROL_BYTES)
                .await
                .map_err(remote_stream_error)?;
            match response {
                HostHandshake::Ready(ready) => {
                    hello.validate_ready(&ready)?;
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
        if !ready.datagrams {
            datagrams = None;
        }
        let epoch = Arc::new(Mutex::new(wire::VideoEpoch::announced(MediaHeader {
            session_id,
            media_epoch: ready.media_epoch,
            codec: ready.codec,
            width: ready.width,
            height: ready.height,
        })));
        let (grant_tx, grant) = watch::channel((ready.inputs, None));
        let mut live_inputs = wire::LiveInputs::new(ready.inputs);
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
            let demux_epoch = epoch.clone();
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
                        Ok(HostControl::InputsChanged { caps }) => {
                            if let Err(error) = live_inputs.apply(caps, None) {
                                demux_audio_cancel.cancel();
                                demux_video_mailbox.push_error(error);
                                break;
                            }
                            grant_tx.send_replace((caps, None));
                            demux_video_mailbox.note_activity();
                        }
                        Ok(HostControl::InputGranted {
                            stamp,
                            caps: granted,
                        }) => {
                            if stamp.session_id != session_id || !stamp.valid() {
                                demux_audio_cancel.cancel();
                                demux_video_mailbox.push_error(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "invalid desktop input grant",
                                ));
                                break;
                            }
                            if demux_epoch.lock().unwrap().allows_input(stamp.media_epoch) {
                                if let Err(error) = live_inputs.apply(granted, Some(stamp)) {
                                    demux_audio_cancel.cancel();
                                    demux_video_mailbox.push_error(error);
                                    break;
                                }
                                grant_tx.send_replace((granted, Some(stamp)));
                            }
                            demux_video_mailbox.note_activity();
                        }
                        Ok(HostControl::Released { stamp }) => {
                            live_inputs.release(stamp);
                            grant_tx.send_if_modified(|(_, s)| {
                                if *s == Some(stamp) {
                                    *s = None;
                                    true
                                } else {
                                    false
                                }
                            });
                            demux_video_mailbox.note_activity();
                        }
                        Ok(reset @ HostControl::MediaReset { media_epoch, .. }) => {
                            // Fence late grants even while the video consumer is idle.
                            {
                                let mut video = demux_epoch.lock().unwrap();
                                let old = video.epoch();
                                if media_epoch > old {
                                    video.retire(old);
                                }
                            }
                            grant_tx.send_if_modified(|(_, s)| {
                                if let Some(stamp) = *s
                                    && stamp.media_epoch < media_epoch
                                {
                                    live_inputs.release(stamp);
                                    *s = None;
                                    true
                                } else {
                                    false
                                }
                            });
                            demux_video_mailbox.push_control(reset);
                        }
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
                            let event =
                                audio_session::AudioControlEvent::State { state, host_muted };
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
        let writer = Arc::new(tokio::sync::Mutex::new(ViewerWriter {
            tx: control_tx,
            release: None,
            finished: false,
        }));
        let video = ViewerVideo {
            control_mailbox: video_control_mailbox,
            media_rx,
            audio_cancel_error,
            current_media: None,
            pending_media: None,
            codecs: hello.codecs,
            rotation: ready.rotation,
            epoch: epoch.clone(),
            codec: ready.codec,
            encoder_name: ready.encoder_name.clone(),
            width: ready.width,
            height: ready.height,
            bootstrap_deadline: Some(Instant::now() + VIDEO_IDLE),
            session_id,
            writer: Arc::downgrade(&writer),
            displays: displays.clone(),
            _session_guard: session_guard,
            _registration: registration,
            _transport: transport.clone(),
            #[cfg(windows)]
            _high_res_timer: WindowsHighResTimerGuard::acquire(),
        };
        let input = ViewerInput {
            writer,
            datagrams,
            viewer_audio_enabled: viewer_audio_enabled_tx,
            audio_slot,
            grant,
            stamp: None,
            retired: None,
            submitted: None,
            seq: 0,
            barrier: 0,
            epoch,
            last_pointer: None,
            requested_epoch: None,
        };
        Ok(Viewer {
            session_id,
            media_epoch: ready.media_epoch,
            audio_epoch: ready.audio_epoch,
            audio_state: ready.audio_state,
            host_muted: ready.host_muted,
            ready,
            video,
            input,
            audio: Some(audio),
            path_monitor: transport
                .member_connection()
                .map(|connection| DesktopPathMonitor {
                    connection,
                    classify: Arc::new(runtime.resources.member_path_classifier()),
                }),
            transport,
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
    fn effective_backlog_budget_preserves_small_override_and_caps_adaptive_window() {
        // Explicit smaller test override (< 200ms) is preserved verbatim.
        assert_eq!(
            effective_backlog_budget(Duration::from_millis(80), Some(150)),
            Duration::from_millis(80)
        );
        // Production budgets floor at 200ms for crisp LAN interactive latency.
        assert_eq!(
            effective_backlog_budget(DEFAULT_BACKLOG_BUDGET, None),
            MIN_ADAPTIVE_BACKLOG_BUDGET
        );
        assert_eq!(
            effective_backlog_budget(DEFAULT_BACKLOG_BUDGET, Some(5)),
            MIN_ADAPTIVE_BACKLOG_BUDGET
        );
        // Elevated Wi-Fi RTT (80ms) expands to 2*80 + 100 = 260ms.
        assert_eq!(
            effective_backlog_budget(DEFAULT_BACKLOG_BUDGET, Some(80)),
            Duration::from_millis(260)
        );
        assert_eq!(
            effective_backlog_budget(DEFAULT_BACKLOG_BUDGET, Some(200)),
            MAX_ADAPTIVE_BACKLOG_BUDGET
        );
        // Explicit larger budget (> 320ms) never panics and is preserved verbatim.
        assert_eq!(
            effective_backlog_budget(Duration::from_millis(600), Some(200)),
            Duration::from_millis(600)
        );
    }
}

use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    ptr::null,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, DisplayInfo, DisplayModeController,
    DisplayRestoreStore, EncoderConfig, EncoderParameters, GdiDisplayModeBackend,
    HardwareSessionInfo, HardwareVendor, HwBackend, InitialFrameWaiter, NO_DISPLAY_MESSAGE,
    PointerShape, PointerShapeKind, PointerUpdate,
    desktop_switch::{DesktopSwitchPolicy, DisplayWakeGuard, InputDesktopBinder},
    is_desktop_switch_error, is_device_lost, map_encoded_video, pulse_display_wake,
};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        TIMER_ALL_ACCESS, WaitForSingleObject,
    },
};

use crate::{
    desktop_input::{Input, Point},
    windows_desktop_input::inject_event,
    windows_service::agent_worker::{
        CaptureDone, CaptureLease, await_capture_ready, wait_for_capture_retirement,
    },
};

use super::{
    BacklogSignal, Codec, ConnectionTelemetry, CtrlAltDelOutcome, DesktopStreamHost,
    DisplayDescriptor, DisplayTopology, Frame, HostControlItem, HostDisplayMode, HostSession,
    HostStreamItem, SasDispatcher, SessionLease, StreamSettings, TargetFps, VerifiedCapture,
    cursor_sync::{CursorShape, CursorShapeDeduplicator, CursorShapeKind, CursorUpdate},
    display_routing::{DesktopRect, descriptor_name, pick_display},
    rate_control::{CongestionRateController, RateAction, TransportSample},
    windows_audio_host,
    windows_control::{ActiveMonitor, STREAM_INPUT_MARKER},
    windows_evidence::{
        CapturePoint, QueuePoint, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    windows_media::media_codec,
    wire,
};
use crate::path_selection::MemberPathKind;

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

static SUPPORTED_CODEC_CACHE: LazyLock<Mutex<BTreeMap<i64, Vec<Codec>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Baseline probe resolution (`1280x720@30`): width is 64-px aligned and height
/// is 16-px aligned (`1280 % 64 == 0`, `720 % 16 == 0`), matching all NVENC,
/// QSV, and AMD AMF hardware encoders. In particular, `ffmpeg_bridge.c` enforces
/// 16-px height alignment for non-1080p AMD `av1_amf` frames, so a `640x360`
/// probe (`360 % 16 == 8`) would falsely fail and negative-cache AV1 on Radeon
/// 780M / RDNA3 GPUs.
const CODEC_PROBE_WIDTH: u32 = 1280;
const CODEC_PROBE_HEIGHT: u32 = 720;
const CODEC_PROBE_FPS: u32 = 30;
const CODEC_PROBE_BITRATE_KBPS: u32 = 4_000;

fn probe_supported_codecs_with<F, E>(
    luid: i64,
    open_codec: &F,
    desktop_policy: &DesktopSwitchPolicy,
    cancel: &tokio_util::sync::CancellationToken,
) -> Vec<Codec>
where
    F: Fn(EncoderParameters) -> io::Result<E>,
    E: WindowsVideoEncoder,
{
    if let Some(cached) = SUPPORTED_CODEC_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&luid)
        .cloned()
    {
        return cached;
    }
    let mut supported = Vec::with_capacity(3);
    let mut cacheable = true;
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        if cancel.is_cancelled() {
            return supported;
        }
        let Ok(params) = EncoderConfig::desktop_stream(
            media_codec(codec),
            CODEC_PROBE_WIDTH,
            CODEC_PROBE_HEIGHT,
            CODEC_PROBE_FPS,
            CODEC_PROBE_BITRATE_KBPS,
        )
        .parameters() else {
            cacheable = false;
            continue;
        };
        match open_codec(params) {
            Ok(probe_enc) => {
                let qualified = qualify_capture(
                    codec,
                    CODEC_PROBE_WIDTH,
                    CODEC_PROBE_HEIGHT,
                    TargetFps::Fps30,
                    probe_enc.hardware_session(),
                )
                .is_ok();
                drop(probe_enc);
                if qualified {
                    supported.push(codec);
                }
            }
            Err(err) if is_recoverable_encoder_error(&err, desktop_policy) => {
                // Transient desktop switch / device lost: skip caching incomplete result.
                return supported;
            }
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                // Definitive hardware unsupport at 1280x720@30 baseline.
            }
            Err(_) => {
                // Transient / non-Unsupported failure (e.g., NVENC concurrent session limit):
                // avoid permanently negative-caching this adapter.
                cacheable = false;
            }
        }
    }
    if cacheable {
        SUPPORTED_CODEC_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(luid, supported.clone());
    }
    supported
}

fn probe_supported_codecs<F, E>(
    luid: i64,
    desktop: &DesktopCapture,
    open_factory: &F,
    desktop_policy: &DesktopSwitchPolicy,
    cancel: &tokio_util::sync::CancellationToken,
) -> Vec<Codec>
where
    F: Fn(&DesktopCapture, EncoderParameters) -> io::Result<E>,
    E: WindowsVideoEncoder,
{
    probe_supported_codecs_with(
        luid,
        &|params| open_factory(desktop, params),
        desktop_policy,
        cancel,
    )
}

const TIMERR_NOERROR: u32 = 0;
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
const HOST_TELEMETRY_INTERVAL: Duration = Duration::from_millis(500);
const MAX_IDLE_ACQUIRE_WAIT: Duration = Duration::from_millis(33);

/// Lightweight smoothed host encode-latency tracker (1/8 integer EWMA,
/// throttled to at most one telemetry push per 500 ms when fresh samples exist).
struct EncodeLatencyTracker {
    ewma_us: Option<u64>,
    last_sent: Option<Instant>,
    dirty: bool,
}

impl EncodeLatencyTracker {
    fn new() -> Self {
        Self {
            ewma_us: None,
            last_sent: None,
            dirty: false,
        }
    }

    fn reset(&mut self) {
        self.ewma_us = None;
        self.last_sent = None;
        self.dirty = false;
    }

    fn record(&mut self, sample_us: u64) -> u64 {
        let next = match self.ewma_us {
            Some(prev) => prev.saturating_mul(7).saturating_add(sample_us) / 8,
            None => sample_us,
        };
        self.ewma_us = Some(next);
        self.dirty = true;
        next
    }

    fn take_due(&mut self, now: Instant) -> Option<u64> {
        if !self.dirty {
            return None;
        }
        let due = match self.last_sent {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= HOST_TELEMETRY_INTERVAL,
        };
        if !due {
            return None;
        }
        let value = self.ewma_us?;
        self.last_sent = Some(now);
        self.dirty = false;
        Some(value)
    }
}

enum ReconfigureOutcome<E> {
    Replaced {
        encoder: E,
        params: EncoderParameters,
        capture: VerifiedCapture,
        in_place: bool,
    },
    Recoverable(io::Error),
    KeptExisting(io::Error),
}

fn reopen_encoder_with_rollback<E>(
    active_encoder: &mut Option<E>,
    mut open_new: impl FnMut() -> io::Result<(E, EncoderParameters, VerifiedCapture, bool)>,
    reopen_old: impl FnOnce() -> io::Result<(E, EncoderParameters, VerifiedCapture, bool)>,
    desktop_policy: &DesktopSwitchPolicy,
) -> ReconfigureOutcome<E> {
    // 1. Try hot-opening while keeping the current encoder alive so GPUs with
    //    ample session slots switch with zero gap on failure.
    let first_err = match open_new() {
        Ok((encoder, params, capture, in_place)) => {
            return ReconfigureOutcome::Replaced {
                encoder,
                params,
                capture,
                in_place,
            };
        }
        Err(error) if is_recoverable_encoder_error(&error, desktop_policy) => {
            return ReconfigureOutcome::Recoverable(error);
        }
        Err(error) => error,
    };

    // 2. GPUs with tight concurrent hardware encode session limits reject a
    //    second encoder while the active one is still open. Release the active
    //    encoder, retry the requested configuration, and roll back to the old
    //    configuration if the retry still fails.
    drop(active_encoder.take());
    match open_new() {
        Ok((encoder, params, capture, in_place)) => ReconfigureOutcome::Replaced {
            encoder,
            params,
            capture,
            in_place,
        },
        Err(error) if is_recoverable_encoder_error(&error, desktop_policy) => {
            ReconfigureOutcome::Recoverable(error)
        }
        Err(second_err) => match reopen_old() {
            Ok((restored, _, _, _)) => {
                *active_encoder = Some(restored);
                ReconfigureOutcome::KeptExisting(second_err)
            }
            Err(restore_err) => ReconfigureOutcome::Recoverable(io::Error::new(
                restore_err.kind(),
                format!(
                    "reconfigure failed ({first_err}; retry {second_err}) and rollback failed: {restore_err}"
                ),
            )),
        },
    }
}
/// Video handoff queue depth between capture/encode and QUIC media writer.
/// Four slots absorb normal 60/120 FPS encoder/scheduler micro-bursts without
/// spuriously triggering `SendBacklog` while keeping worst-case latency bounded.
const VIDEO_HANDOFF_CAPACITY: usize = 4;
/// Separate bounded control queue for `Cursor` and `Displays` updates so they
/// never contend with video frame slots.
const CONTROL_HANDOFF_CAPACITY: usize = 16;
/// Small VBlank jitter tolerance when constant-FPS target equals display refresh
/// rate so an active desktop does not emit a spurious repeat just before VBlank.
const CONSTANT_FPS_VBLANK_SLACK: Duration = Duration::from_millis(2);
/// Attempts (and spacing) when opening a display right after a topology or
/// host mode change, while DXGI duplication is still settling.
const DISPLAY_OPEN_ATTEMPTS: u32 = 12;
const DISPLAY_OPEN_RETRY: Duration = Duration::from_millis(250);
const DISPLAY_MODE_SETTLE: Duration = Duration::from_millis(400);
/// How often the capture worker re-enumerates host displays to detect hot-plug.
const DISPLAY_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// High-resolution waitable timer pacer for sub-millisecond 30/60/120 FPS capture
/// cadence, falling back cleanly to a scoped RAII `timeBeginPeriod(1)` guard when
/// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` is unavailable.
struct FramePacer {
    timer: Option<HANDLE>,
    timer_period_active: bool,
}

impl FramePacer {
    fn new() -> Self {
        // SAFETY: Passing null security attributes and null name creates an
        // unnamed high-resolution waitable timer owned by this struct.
        let handle = unsafe {
            CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if !handle.is_null() {
            return Self {
                timer: Some(handle),
                timer_period_active: false,
            };
        }
        // SAFETY: `timeBeginPeriod(1)` is paired with `timeEndPeriod(1)` in `Drop`
        // only when it succeeds (`TIMERR_NOERROR`).
        let timer_period_active = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
        Self {
            timer: None,
            timer_period_active,
        }
    }

    fn wait(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if let Some(handle) = self.timer {
            let ticks_100ns = i64::try_from(duration.as_nanos() / 100)
                .unwrap_or(i64::MAX)
                .max(1);
            let due_time = -ticks_100ns;
            // SAFETY: `handle` is a valid waitable timer handle owned by `self`,
            // `due_time` is a valid stack pointer to a negative relative 100ns interval.
            let armed = unsafe { SetWaitableTimer(handle, &due_time, 0, None, null(), 0) };
            if armed != 0 {
                // SAFETY: `handle` is armed and owned by `self`; waiting blocks
                // until the relative timer fires.
                unsafe {
                    let _ = WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(duration);
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if let Some(handle) = self.timer.take() {
            // SAFETY: `handle` is owned exclusively by `self` and closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        if self.timer_period_active {
            // SAFETY: Paired 1:1 with the successful `timeBeginPeriod(1)` in `new`.
            unsafe {
                let _ = timeEndPeriod(1);
            }
            self.timer_period_active = false;
        }
    }
}

/// Nudge display power state and DWM's duplication pipeline once a newly opened
/// capture session has waited past `INITIAL_FRAME_NUDGE_DELAY` without any
/// desktop change. Uses a one-shot display-wake pulse and a zero-pixel relative
/// `SendInput` mouse move so unresponsive top-level windows cannot stall the
/// capture thread and the local cursor position never moves.
fn nudge_initial_desktop_frame() {
    let _ = pulse_display_wake();
    let _ = inject_event(STREAM_INPUT_MARKER, Input::Motion(Point::new(0, 0)));
}

pub trait WindowsVideoEncoder {
    fn hardware_session(&self) -> &HardwareSessionInfo;

    /// Encode but do not retain the borrowed duplication texture. Backends
    /// keeping a reference after return must first copy to their own surface.
    fn encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_random_access: bool,
    ) -> io::Result<Vec<BackendPacket>>;

    fn begin_encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force: bool,
    ) -> io::Result<Option<Vec<BackendPacket>>> {
        self.encode(frame, pts_ms, force).map(Some)
    }

    fn poll_encode(&mut self) -> io::Result<Option<Vec<BackendPacket>>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Attempt an in-place bitrate and VBV update. Returns `Ok(true)` when the
    /// encoder applied the update live (NVENC/QSV), or `Ok(false)` when the
    /// caller should perform a fast same-device reopen (AMD AMF).
    fn set_bitrate(&mut self, _bitrate_kbps: u32, _vbv_buffer_bits: u32) -> io::Result<bool> {
        Ok(false)
    }
}

fn qualify_capture(
    codec: Codec,
    width: u32,
    height: u32,
    fps: TargetFps,
    info: &HardwareSessionInfo,
) -> io::Result<(VerifiedCapture, bool)> {
    let vendor = miocube_windows_media::qualify_encoder_session(
        media_codec(codec),
        info.adapter.vendor_id,
        info.adapter.luid,
        &info.implementation,
    )
    .filter(|vendor| {
        let surface = match vendor {
            HardwareVendor::Intel => "qsv/nv12",
            HardwareVendor::Amd | HardwareVendor::Nvidia => "d3d11/nv12",
        };
        info.codec == media_codec(codec)
            && (info.visible_width, info.visible_height) == (width, height)
            && info.hardware_frame_format == surface
    })
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "desktop encoder did not qualify for hardware NV12 capture",
        )
    })?;
    let capture = VerifiedCapture::new(
        codec,
        width,
        height,
        Some(fps),
        Some(info.implementation.clone()),
    )?;
    let in_place = matches!(vendor, HardwareVendor::Nvidia | HardwareVendor::Intel);
    Ok((capture, in_place))
}

struct PendingReconfigure {
    capture: VerifiedCapture,
    /// Host displays to advertise together with the reconfigure (display switch).
    topology: Option<DisplayTopology>,
    /// Bound to this capture, even if a later switch overtakes its IDR.
    target: Option<(u64, DesktopRect)>,
}

fn validate_monitor_bounds(origin: (i32, i32), width: u32, height: u32) -> io::Result<()> {
    if DesktopRect::new(origin.0, origin.1, width, height)
        .edges()
        .is_none()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid captured monitor bounds",
        ));
    }
    Ok(())
}

fn is_recoverable_encoder_error(error: &io::Error, policy: &DesktopSwitchPolicy) -> bool {
    is_device_lost(error)
        || is_desktop_switch_error(error)
        || policy.should_rebind_for_error(error.kind(), None)
}

fn record_recoverable_rebind(
    error: io::Error,
    policy: &DesktopSwitchPolicy,
    transition_streak: &mut u32,
    lost_streak: &mut u32,
) -> io::Result<()> {
    if policy.allow_secure_desktops {
        *transition_streak = transition_streak.saturating_add(1);
        Ok(())
    } else {
        *lost_streak += 1;
        if *lost_streak > DISPLAY_OPEN_ATTEMPTS {
            Err(error)
        } else {
            Ok(())
        }
    }
}

fn describe_display(info: &DisplayInfo) -> DisplayDescriptor {
    DisplayDescriptor {
        id: info.id,
        name: descriptor_name(info.id),
        width: info.width,
        height: info.height,
        refresh_hz: info.refresh_hz,
        origin_x: info.origin.0,
        origin_y: info.origin.1,
        primary: info.primary,
        device_name: info.name.clone(),
    }
}

fn no_display_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, NO_DISPLAY_MESSAGE)
}

const DESKTOP_SWITCH_BACKOFF_MIN: Duration = Duration::from_millis(100);
const DESKTOP_SWITCH_BACKOFF_MAX: Duration = Duration::from_millis(500);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(50);

fn sleep_cancellable(duration: Duration, cancel: &tokio_util::sync::CancellationToken) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        thread::sleep(remaining.min(CANCEL_POLL_SLICE));
    }
}

fn next_switch_backoff(current: Duration) -> Duration {
    current
        .saturating_mul(2)
        .clamp(DESKTOP_SWITCH_BACKOFF_MIN, DESKTOP_SWITCH_BACKOFF_MAX)
}

type DisplayOwner = Arc<Mutex<DisplayModeController<GdiDisplayModeBackend>>>;

// Startup runs before the agent backend exists. Retain the same controller
// across that handoff, especially after a partial journal publication.
fn display_owner(directory: &Path) -> DisplayOwner {
    static OWNERS: LazyLock<Mutex<BTreeMap<PathBuf, DisplayOwner>>> =
        LazyLock::new(Default::default);
    let store = DisplayRestoreStore::in_dir(directory);
    OWNERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(store.path().to_owned())
        .or_insert_with(|| {
            Arc::new(Mutex::new(DisplayModeController::new(
                GdiDisplayModeBackend,
                store,
            )))
        })
        .clone()
}

/// Restore pending monitors, never the active client-following display.
pub fn recover_display_modes(directory: &Path) -> io::Result<usize> {
    let owner = display_owner(directory);
    let mut controller = owner.lock().unwrap_or_else(|e| e.into_inner());
    controller
        .recover()
        .map(|restored| restored.len())
        .map_err(io::Error::other)
}

/// Dropping the backend disconnects the worker's wait. Desktop binding
/// must stay on a dedicated windowless OS thread, never the Tokio pool.
pub(crate) struct DisplayRecovery {
    _lifetime: std::sync::mpsc::Sender<()>,
}

impl DisplayRecovery {
    pub(crate) fn start(directory: &Path) -> io::Result<Self> {
        let owner = display_owner(directory);
        let (lifetime, stop) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("miocube-display-recovery".to_owned())
            .spawn(move || {
                let mut binder = InputDesktopBinder::new(DesktopSwitchPolicy::service_agent());
                while matches!(
                    stop.recv_timeout(Duration::from_secs(2)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    let mut controller = owner.lock().unwrap_or_else(|e| e.into_inner());
                    if !controller.has_pending_recovery() || binder.sync().is_err() {
                        continue;
                    }
                    if !matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                        break;
                    }
                    // Failed screens stay with this owner for the next desktop-ready tick.
                    let _ = controller.recover();
                }
            })?;
        Ok(Self {
            _lifetime: lifetime,
        })
    }
}

/// Display selection and host display mode state of one streaming worker.
struct DisplayHost {
    controller: Option<DisplayOwner>,
    active_id: Option<u32>,
    notice: Option<String>,
    topology: DisplayTopology,
}

enum DisplayPoll {
    Unchanged,
    Changed(DisplayTopology, DisplayInfo),
    ActiveGone,
}

impl DisplayHost {
    fn new(restore_dir: Option<&Path>) -> Self {
        Self {
            controller: restore_dir.map(display_owner),
            active_id: None,
            notice: None,
            topology: DisplayTopology::default(),
        }
    }

    fn topology_of(&self, infos: &[DisplayInfo], active_id: u32) -> DisplayTopology {
        let mut displays: Vec<DisplayDescriptor> = infos.iter().map(describe_display).collect();
        displays.sort_by_key(|display| display.id);
        DisplayTopology {
            displays,
            active_display_id: Some(active_id),
            mode_notice: self.notice.clone(),
        }
    }

    fn set_notice(&mut self, notice: Option<String>) -> DisplayTopology {
        self.notice = notice;
        self.topology.mode_notice = self.notice.clone();
        self.topology.clone()
    }

    /// Applies the host display mode request to `device`. Returns whether the
    /// monitor's resolution changed (capture must be reopened).
    fn apply_mode(&mut self, device: &str, settings: &StreamSettings) -> bool {
        let Some(controller) = self.controller.as_mut() else {
            self.notice = match settings.host_display_mode {
                HostDisplayMode::KeepHost => None,
                HostDisplayMode::UseClient => {
                    Some("主机未配置显示模式还原记录，已保持主机分辨率".to_owned())
                }
                HostDisplayMode::P1440 | HostDisplayMode::P1080 | HostDisplayMode::P720 => {
                    Some(format!(
                        "主机未配置显示模式还原记录，无法切换为 {}，已保持主机分辨率并降级为编码缩放",
                        settings.host_display_mode.label()
                    ))
                }
            };
            return false;
        };
        let mut controller = controller.lock().unwrap_or_else(|e| e.into_inner());
        let target_request = match (settings.host_display_mode, settings.client_monitor_size) {
            (HostDisplayMode::UseClient, Some(size)) => Some((size, "匹配本机")),
            (mode @ (HostDisplayMode::P1440 | HostDisplayMode::P1080 | HostDisplayMode::P720), _) => {
                mode.target_dimensions().map(|target| (target, mode.label()))
            }
            (HostDisplayMode::UseClient, None) | (HostDisplayMode::KeepHost, _) => None,
        };
        if let Some((target, label)) = target_request {
            let outcome = controller.apply_target_size(device, target, label);
            if outcome.notice.is_some() {
                self.notice = outcome.notice;
            } else {
                // Target already matches the active display mode; clear any stale
                // failure/rollback notice from a previous attempt.
                self.notice = None;
            }
            outcome.changed
        } else {
            let pending = controller.has_pending_recovery();
            let previous = controller.changed_device().map(str::to_owned);
            self.notice = match controller.restore() {
                Ok(()) => (settings.host_display_mode == HostDisplayMode::UseClient)
                    .then(|| "观看端未提供显示器分辨率，保持主机分辨率".to_owned()),
                Err(error) => {
                    eprintln!("MioCube host display mode restoration incomplete: {error}");
                    Some(format!("主机分辨率还原未完成：{error}"))
                }
            };
            // Reopen capture even if only journal cleanup failed after the change.
            pending || previous.as_deref() != controller.changed_device()
        }
    }

    /// Enumerates displays, picks `request` (else primary), applies the host
    /// display mode BEFORE capture opens, then duplicates the display. The
    /// previous monitor's mode is restored first by the mode controller.
    ///
    /// In `service_agent` mode, transient desktop-switch errors
    /// (`is_desktop_switch_error`) retry with cancellation-aware bounded backoff
    /// (`100ms..500ms`) for the duration of the desktop transition so the QUIC
    /// stream stays alive across UAC / lock / unlock transitions. Genuine
    /// non-transition failures still stop after `DISPLAY_OPEN_ATTEMPTS`.
    fn open(
        &mut self,
        request: Option<u32>,
        settings: &StreamSettings,
        cancel: &tokio_util::sync::CancellationToken,
        binder: &mut InputDesktopBinder,
    ) -> io::Result<(DesktopCapture, DisplayTopology)> {
        let mut moded: Option<u32> = None;
        let mut non_transition_attempts = 0u32;
        let mut switch_backoff = DESKTOP_SWITCH_BACKOFF_MIN;
        let allow_secure = binder.policy().allow_secure_desktops;
        loop {
            if cancel.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "stream cancelled",
                ));
            }
            let infos = match DesktopCapture::enumerate_displays_with_binder(binder) {
                Ok(infos) => infos,
                Err(error) => {
                    let is_switch = is_desktop_switch_error(&error);
                    if is_switch {
                        let _ = binder.force_rebind();
                        let _ = pulse_display_wake();
                    }
                    if allow_secure && is_switch {
                        if !sleep_cancellable(switch_backoff, cancel) {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "stream cancelled",
                            ));
                        }
                        switch_backoff = next_switch_backoff(switch_backoff);
                        continue;
                    }
                    non_transition_attempts += 1;
                    if non_transition_attempts >= DISPLAY_OPEN_ATTEMPTS {
                        return Err(error);
                    }
                    if !sleep_cancellable(DISPLAY_OPEN_RETRY, cancel) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stream cancelled",
                        ));
                    }
                    continue;
                }
            };
            let descriptors: Vec<DisplayDescriptor> = infos.iter().map(describe_display).collect();
            let Some(picked) = pick_display(&descriptors, request) else {
                non_transition_attempts += 1;
                if non_transition_attempts >= DISPLAY_OPEN_ATTEMPTS {
                    return Err(no_display_error());
                }
                if !sleep_cancellable(DISPLAY_OPEN_RETRY, cancel) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "stream cancelled",
                    ));
                }
                continue;
            };
            let (id, device) = (picked.id, picked.device_name.clone());
            if moded != Some(id) {
                moded = Some(id);
                if self.apply_mode(&device, settings) {
                    if !sleep_cancellable(DISPLAY_MODE_SETTLE, cancel) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stream cancelled",
                        ));
                    }
                    continue;
                }
            }
            match DesktopCapture::open_display_with_binder(binder, id) {
                Ok(desktop) => {
                    let topology = self.topology_of(&infos, id);
                    self.active_id = Some(id);
                    self.topology = topology.clone();
                    return Ok((desktop, topology));
                }
                Err(error) => {
                    let is_switch = is_desktop_switch_error(&error);
                    if is_switch {
                        let _ = binder.force_rebind();
                        let _ = pulse_display_wake();
                    }
                    if allow_secure && is_switch {
                        if !sleep_cancellable(switch_backoff, cancel) {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "stream cancelled",
                            ));
                        }
                        switch_backoff = next_switch_backoff(switch_backoff);
                        continue;
                    }
                    non_transition_attempts += 1;
                    if non_transition_attempts >= DISPLAY_OPEN_ATTEMPTS {
                        return Err(error);
                    }
                    if !sleep_cancellable(DISPLAY_OPEN_RETRY, cancel) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stream cancelled",
                        ));
                    }
                }
            }
        }
    }

    /// Apply a completed hot-plug scan on the capture owner.
    /// Read-only on the already-bound desktop — never calls `SetThreadDesktop` while
    /// DXGI duplication / encoder are still alive.
    fn poll(&mut self, active: &DisplayInfo, result: io::Result<Vec<DisplayInfo>>) -> DisplayPoll {
        let infos = match result {
            Ok(infos) => infos,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound || is_desktop_switch_error(&error) =>
            {
                return DisplayPoll::ActiveGone;
            }
            Err(_) => return DisplayPoll::Unchanged,
        };
        // Always judge the freshly enumerated entry of the active display; the
        // opened capture's cached info can be stale after a neighbour moves it.
        let Some(fresh) = infos.iter().find(|info| info.id == active.id) else {
            return DisplayPoll::ActiveGone;
        };
        let resized = self
            .topology
            .displays
            .iter()
            .find(|known| known.id == active.id)
            .is_some_and(|known| known.width != fresh.width || known.height != fresh.height);
        if resized {
            return DisplayPoll::ActiveGone;
        }
        let topology = self.topology_of(&infos, active.id);
        if topology == self.topology {
            return DisplayPoll::Unchanged;
        }
        self.topology = topology.clone();
        DisplayPoll::Changed(topology, fresh.clone())
    }

    /// Restores any host display mode this worker changed.
    fn restore(&mut self) {
        if let Some(controller) = self.controller.take()
            && let Err(error) = controller
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .restore()
        {
            eprintln!("MioCube could not restore the host display mode: {error}");
        }
    }
}

impl Drop for DisplayHost {
    fn drop(&mut self) {
        // Startup can fail after apply_mode but before the frame loop.
        self.restore();
    }
}

fn cursor_shape_from(shape: PointerShape) -> CursorShape {
    CursorShape {
        kind: match shape.kind {
            PointerShapeKind::Monochrome => CursorShapeKind::Monochrome,
            PointerShapeKind::Color => CursorShapeKind::Color,
            PointerShapeKind::MaskedColor => CursorShapeKind::MaskedColor,
        },
        width: shape.width,
        height: shape.height,
        pitch: shape.pitch,
        hotspot_x: shape.hotspot_x,
        hotspot_y: shape.hotspot_y,
        data: shape.data,
    }
}

/// Host-side pointer forwarding state: DXGI pointer changes are deduplicated
/// against what the viewer already has and coalesced while the session queue
/// is full, so a cursor change is never dropped and never forces a video frame.
struct CursorForwarder {
    dedup: CursorShapeDeduplicator,
    visible: bool,
    pending: Option<CursorUpdate>,
}

impl CursorForwarder {
    fn new() -> Self {
        Self {
            dedup: CursorShapeDeduplicator::new(),
            visible: true,
            pending: None,
        }
    }

    /// New display or reopened duplication: the viewer must hear the next
    /// shape even when it equals the previous one.
    fn reset(&mut self) {
        self.dedup.reset();
        self.visible = true;
        self.pending = None;
    }

    fn observe(&mut self, update: PointerUpdate) {
        if let Some(visible) = update.visible {
            self.visible = visible;
        }
        let emitted = if update.shape_unavailable {
            self.dedup.observe_unsendable(self.visible)
        } else {
            match update.shape.map(cursor_shape_from) {
                Some(shape) if CursorUpdate::fits_wire(&shape) => {
                    self.dedup.observe(self.visible, Some(&shape))
                }
                Some(_) => self.dedup.observe_unsendable(self.visible),
                None => self.dedup.observe(self.visible, None),
            }
        };
        if let Some(emitted) = emitted {
            match self.pending.as_mut() {
                Some(pending) => pending.merge(emitted),
                None => self.pending = Some(emitted),
            }
        }
    }

    /// Hand the pending update to the dedicated control channel without
    /// blocking or occupying video queue slots. Returns `false` once the
    /// session is gone.
    fn flush(&mut self, controls: &mpsc::Sender<HostControlItem>) -> bool {
        let Some(update) = self.pending.take() else {
            return true;
        };
        match controls.try_send(HostControlItem::Cursor(update)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(HostControlItem::Cursor(update))) => {
                self.pending = Some(update);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

fn should_rebase_constant_fps(active_fps: u32, display_refresh_hz: u32) -> bool {
    display_refresh_hz > 0 && active_fps >= display_refresh_hz && active_fps % display_refresh_hz == 0
}

/// Three-tier resolution- and refresh-aware `constant_fps` synthetic repeat rate:
/// - Severe starvation (`target_bitrate_kbps <= severe_kbps`): ease static repeats
///   to `15 fps` (bounded by `active_fps`) so high-res duplicate frames cannot burn
///   the tight budget.
/// - Moderate congestion with super-refresh target (`active_fps > display_refresh_hz`
///   and `target_bitrate_kbps < super_refresh_kbps`): cap redundant synthetic repeats
///   to physical `display_refresh_hz`.
/// - Ample headroom: honor `active_fps`.
fn effective_constant_fps_repeat_rate(
    active_fps: u32,
    display_refresh_hz: u32,
    target_bitrate_kbps: u32,
    frame_pixels: u64,
) -> u32 {
    let active_fps = active_fps.max(1);
    let pixels = if frame_pixels == 0 {
        1920 * 1080
    } else {
        frame_pixels
    };
    let refresh = display_refresh_hz.max(1);
    let base_fps = active_fps.min(refresh).min(60).max(1);
    let severe_kbps = ((pixels
        .saturating_mul(u64::from(base_fps))
        .saturating_mul(16))
        / 1_000_000)
        .clamp(4_000, 12_000) as u32;
    if target_bitrate_kbps <= severe_kbps {
        return active_fps.min(15).max(1);
    }
    let super_refresh_kbps = u32::try_from(
        ((pixels
            .saturating_mul(u64::from(active_fps))
            .saturating_mul(35))
            / 1_000_000)
            .max(u64::from(severe_kbps).saturating_add(1_000)),
    )
    .unwrap_or(u32::MAX);
    if active_fps > refresh && target_bitrate_kbps < super_refresh_kbps {
        refresh.max(1)
    } else {
        active_fps.max(1)
    }
}

/// Choose the repeat deadline for `constant_fps` capture.
/// When `active_fps` is an integer multiple of `display_refresh_hz` (e.g. 120 FPS
/// on a 60 Hz panel, or 60 FPS on 60 Hz) and a real VBlank arrived recently, extend
/// only VBlank-aligned slots by `CONSTANT_FPS_VBLANK_SLACK` (two-sided window) so
/// real VBlank frames are not preempted by a repeat that triggers a double-frame burst.
fn constant_fps_repeat_deadline(
    next: Instant,
    last_vblank: Option<Instant>,
    active_fps: u32,
    display_refresh_hz: u32,
) -> Instant {
    if !should_rebase_constant_fps(active_fps, display_refresh_hz) {
        return next;
    }
    let Some(fresh) = last_vblank else {
        return next;
    };
    let vblank = fresh + Duration::from_secs_f64(1.0 / f64::from(display_refresh_hz));
    let slack = CONSTANT_FPS_VBLANK_SLACK;
    if next + slack >= vblank && next <= vblank + slack {
        vblank.max(next) + slack
    } else {
        next
    }
}

fn can_use_seamless_bitrate_idr(
    active_codec: Codec,
    active_fps: TargetFps,
    new_fps: TargetFps,
    active_size: (u32, u32),
    new_capture: &VerifiedCapture,
    active_rotation: super::wire::Rotation,
    active_encoder_name: &str,
    new_encoder_name: &str,
    has_pending_reconfigure: bool,
) -> bool {
    active_codec != Codec::Av1
        && new_fps == active_fps
        && (new_capture.width, new_capture.height) == active_size
        && new_capture.rotation == active_rotation
        && new_encoder_name == active_encoder_name
        && !has_pending_reconfigure
}

fn capture_deadline(
    previous: Instant,
    captured: Instant,
    period: Duration,
    recovery: bool,
    rebase: bool,
    is_repeat: bool,
) -> Instant {
    if is_repeat && !recovery {
        let advanced = previous + period;
        return if advanced > captured {
            advanced
        } else {
            captured + period
        };
    }
    if rebase || previous + period + period < captured {
        captured + period
    } else if recovery {
        previous.min(captured + period)
    } else {
        (previous + period).min(captured + period)
    }
}

fn constant_fps_repeat_base(
    next: Instant,
    next_repeat: Instant,
    active_fps: u32,
    repeat_fps: u32,
) -> Instant {
    if repeat_fps == active_fps {
        next
    } else {
        next_repeat.max(next)
    }
}

/// Advance real-frame (`next`, paced by `period = 1 / active_fps`) and synthetic
/// static-repeat (`next_repeat`, paced by `repeat_period = 1 / repeat_fps`)
/// deadlines independently so throttling static repeats under congestion never
/// throttles real DXGI motion frames in the `down_stepping` wait loop.
#[allow(clippy::too_many_arguments)]
fn advance_constant_fps_deadlines(
    next: Instant,
    next_repeat: Instant,
    paced_at: Instant,
    period: Duration,
    repeat_period: Duration,
    active_fps: u32,
    repeat_fps: u32,
    display_refresh_hz: u32,
    constant_fps: bool,
    need_keyframe: bool,
    is_repeat: bool,
) -> (Instant, Instant) {
    let next = capture_deadline(
        next,
        paced_at,
        period,
        need_keyframe,
        constant_fps
            && !is_repeat
            && should_rebase_constant_fps(active_fps, display_refresh_hz),
        constant_fps && is_repeat,
    );
    let next_repeat = if repeat_fps == active_fps {
        next
    } else if constant_fps && !is_repeat && !need_keyframe {
        paced_at + repeat_period
    } else {
        capture_deadline(
            next_repeat,
            paced_at,
            repeat_period,
            need_keyframe,
            false,
            constant_fps && is_repeat,
        )
    };
    (next, next_repeat)
}

/// Parsec-style `0.7x -> 0.92x` hysteresis frame-rate gate for newly captured
/// non-repeat DWM frames. Natural VBlank jitter (`>= 0.7x` period) passes
/// immediately without dropping frames; once an over-rate frame (`< 0.7x`) is
/// skipped, `0.92x` period is required before admitting the next frame so
/// high-refresh monitors (e.g. 144Hz -> 60fps: `2 * 6.94ms < 15.33ms`) never
/// overshoot target FPS while a 60Hz monitor recovering from a 3ms DWM burst
/// still admits the next VBlank with normal negative jitter (~16.0ms >= 15.33ms).
#[derive(Debug, Default)]
struct FrameRateGate {
    last_admitted_at: Option<Instant>,
    was_skipped: bool,
}

impl FrameRateGate {
    fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self) {
        self.last_admitted_at = None;
        self.was_skipped = false;
    }

    fn record_admitted(&mut self, captured_at: Instant) {
        self.last_admitted_at = Some(captured_at);
        self.was_skipped = false;
    }

    fn admit(&mut self, captured_at: Instant, period: Duration) -> bool {
        let Some(last) = self.last_admitted_at else {
            self.record_admitted(captured_at);
            return true;
        };
        let threshold = if self.was_skipped {
            period.mul_f64(0.92)
        } else {
            period.mul_f64(0.7)
        };
        if captured_at.saturating_duration_since(last) < threshold {
            self.was_skipped = true;
            false
        } else {
            self.record_admitted(captured_at);
            true
        }
    }
}

fn open_capture(desktop: &Option<DesktopCapture>) -> io::Result<&DesktopCapture> {
    desktop
        .as_ref()
        .ok_or_else(|| io::Error::other("desktop capture unavailable"))
}

/// Default standalone SAS dispatcher when running without the Session 0 Host Service.
pub struct StandaloneSasDispatcher;

impl SasDispatcher for StandaloneSasDispatcher {
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        (
            CtrlAltDelOutcome::PolicyBlocked,
            Some(
                "当前为单进程独立模式；请以 Windows 服务模式安装并启用 SoftwareSASGeneration 后发送 Ctrl+Alt+Del"
                    .into(),
            ),
        )
    }
}

/// Adapts RustDesk-derived capture and packet mapping for `desktop_stream`.
/// Every viewing attempt opens new hardware and codec state.
pub struct WindowsCaptureHost<F> {
    open_encoder: F,
    open_local: Option<F>,
    evidence: Option<(PathBuf, AtomicU64)>,
    display_restore: Option<PathBuf>,
    audio_backend: Option<Arc<HwBackend>>,
    host_mute_rx: Option<watch::Receiver<bool>>,
    desktop_policy: DesktopSwitchPolicy,
    audio_exclude_pid_rx: Option<watch::Receiver<Option<u32>>>,
    sas_dispatcher: Option<Arc<dyn SasDispatcher>>,
}

impl WindowsCaptureHost<()> {
    /// Enumerate active Windows display rectangles and their current refresh
    /// rates (`Hz`) using `EnumDisplayMonitors`, `GetMonitorInfoW`, and
    /// `EnumDisplaySettingsW(..., ENUM_CURRENT_SETTINGS)`.
    ///
    /// Returns an empty list on headless sessions without active monitors.
    /// Individual monitors whose `dmDisplayFrequency` is 0 or 1 report `None`.
    pub fn enumerate_display_refresh_hz() -> Vec<(crate::desktop_input::Rect, Option<u16>)> {
        use std::mem::size_of;
        use windows::{
            Win32::{
                Foundation::{LPARAM, RECT},
                Graphics::Gdi::{
                    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW,
                    GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
                },
            },
            core::{BOOL, PCWSTR},
        };

        unsafe extern "system" fn collect_monitor_refresh(
            monitor: HMONITOR,
            _dc: HDC,
            rect: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let result = std::panic::catch_unwind(|| {
                let target =
                    unsafe { &mut *(data.0 as *mut Vec<(crate::desktop_input::Rect, Option<u16>)>) };
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                let (bounds, refresh_hz) =
                    if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
                        let r = info.monitorInfo.rcMonitor;
                        let mut mode = DEVMODEW {
                            dmSize: size_of::<DEVMODEW>() as u16,
                            ..Default::default()
                        };
                        let hz = if unsafe {
                            EnumDisplaySettingsW(
                                PCWSTR(info.szDevice.as_ptr()),
                                ENUM_CURRENT_SETTINGS,
                                &mut mode,
                            )
                        }
                        .as_bool()
                            && mode.dmDisplayFrequency > 1
                        {
                            u16::try_from(mode.dmDisplayFrequency).ok()
                        } else {
                            None
                        };
                        (crate::desktop_input::Rect::new(r.left, r.top, r.right, r.bottom), hz)
                    } else if !rect.is_null() {
                        let r = unsafe { *rect };
                        (
                            crate::desktop_input::Rect::new(r.left, r.top, r.right, r.bottom),
                            None,
                        )
                    } else {
                        return;
                    };
                target.push((bounds, refresh_hz));
            });
            BOOL(i32::from(result.is_ok()))
        }

        let mut displays: Vec<(crate::desktop_input::Rect, Option<u16>)> = Vec::new();
        let ok = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(collect_monitor_refresh),
                LPARAM((&mut displays as *mut Vec<(crate::desktop_input::Rect, Option<u16>)>) as isize),
            )
        };
        if !ok.as_bool() {
            return Vec::new();
        }
        displays.sort_unstable_by_key(|(r, _)| (r.left, r.top, r.right, r.bottom));
        displays.dedup_by_key(|(r, _)| *r);
        displays
    }

    /// Resolve per-monitor refresh rates (`Hz`) matching the order of `rects`,
    /// returning `None` for any monitor that cannot be matched or reports no
    /// valid frequency.
    pub fn query_display_refresh_hz_for_rects(
        rects: &[crate::desktop_input::Rect],
    ) -> Vec<Option<u16>> {
        if rects.is_empty() {
            return Vec::new();
        }
        let enumerated = Self::enumerate_display_refresh_hz();
        match_display_refresh_hz_for_rects(rects, &enumerated)
    }
}

fn match_display_refresh_hz_for_rects(
    rects: &[crate::desktop_input::Rect],
    enumerated: &[(crate::desktop_input::Rect, Option<u16>)],
) -> Vec<Option<u16>> {
    let mut used = vec![false; enumerated.len()];
    let mut result = vec![None; rects.len()];
    for (idx, target) in rects.iter().enumerate() {
        if let Some((pos, (_, hz))) = enumerated
            .iter()
            .enumerate()
            .find(|(pos, (rect, _))| !used[*pos] && rect == target)
        {
            used[pos] = true;
            result[idx] = *hz;
        }
    }
    for (idx, target) in rects.iter().enumerate() {
        if result[idx].is_some() {
            continue;
        }
        let target_size = (target.right - target.left, target.bottom - target.top);
        if let Some((pos, (_, hz))) = enumerated.iter().enumerate().find(|(pos, (rect, _))| {
            !used[*pos] && (rect.right - rect.left, rect.bottom - rect.top) == target_size
        }) {
            used[pos] = true;
            result[idx] = *hz;
        }
    }
    result
}

impl<F> WindowsCaptureHost<F> {
    pub fn new(open_encoder: F) -> Self {
        Self {
            open_encoder,
            open_local: None,
            evidence: None,
            display_restore: None,
            audio_backend: None,
            host_mute_rx: None,
            desktop_policy: DesktopSwitchPolicy::standalone(),
            audio_exclude_pid_rx: None,
            sas_dispatcher: None,
        }
    }

    pub(super) fn with_local_encoder(mut self, open: F) -> Self {
        self.open_local = Some(open);
        self
    }

    /// Directory holding `desktop-stream-display-restore.json`, where the
    /// original monitor mode is persisted before `跟随观看端` changes it.
    pub fn with_display_restore(mut self, directory: impl Into<PathBuf>) -> Self {
        self.display_restore = Some(directory.into());
        self
    }

    /// Attaches the hardware media backend so each host session spawns a
    /// decoupled WASAPI loopback + Opus audio pipeline.
    pub fn with_audio_backend(mut self, backend: Arc<HwBackend>) -> Self {
        self.audio_backend = Some(backend);
        self
    }

    /// Live host preference for `被观看时自动静音本机扬声器` (`host_mute_enabled`).
    pub fn with_host_mute_enabled(mut self, rx: watch::Receiver<bool>) -> Self {
        self.host_mute_rx = Some(rx);
        self
    }

    /// Selects the Windows desktop-switching policy (standalone vs service agent).
    pub fn with_desktop_policy(mut self, policy: DesktopSwitchPolicy) -> Self {
        self.desktop_policy = policy;
        self
    }

    /// Live watch channel carrying the User Companion PID to exclude from
    /// WASAPI Process Loopback capture (service mode).
    pub fn with_audio_exclude_pid(mut self, rx: watch::Receiver<Option<u32>>) -> Self {
        self.audio_exclude_pid_rx = Some(rx);
        self
    }

    /// Custom `Ctrl+Alt+Del` (SAS) dispatcher (e.g. Session 0 Host Service IPC).
    pub fn with_sas_dispatcher(mut self, dispatcher: Arc<dyn SasDispatcher>) -> Self {
        self.sas_dispatcher = Some(dispatcher);
        self
    }

    /// Record capture, encode, and queue timings in a new directory. No
    /// desktop pixels or packets are saved on the sender.
    pub fn record_to(mut self, new_directory: &Path) -> io::Result<Self> {
        fs::create_dir(new_directory)?;
        self.evidence = Some((new_directory.to_owned(), AtomicU64::new(1)));
        Ok(self)
    }
}

/// Telemetry feed used by the capture/encoder rate-control loop.
pub(crate) enum CaptureTelemetry {
    Direct(ConnectionTelemetry),
    Remote(watch::Receiver<TransportSample>),
    Observed(
        watch::Receiver<Option<super::rate_control::StreamObservation>>,
        watch::Receiver<TransportSample>,
    ),
}

impl CaptureTelemetry {
    fn route(&self) -> Option<MemberPathKind> {
        match self {
            Self::Direct(direct) => direct.route(),
            Self::Remote(rx) => rx.borrow().route,
            Self::Observed(rx, legacy) => rx
                .borrow()
                .as_ref()
                .map_or_else(|| legacy.borrow().route, |v| v.route),
        }
    }

    fn observe(&mut self, now: Instant, rate: &mut CongestionRateController) {
        match self {
            Self::Direct(direct) => {
                let (sample, drained) = direct.sample_with_drain();
                rate.observe_delivery(now, sample, drained);
            }
            Self::Observed(rx, _) if rx.borrow().is_some() => {
                if rx.has_changed().unwrap_or(false)
                    && let Some(sample) = *rx.borrow_and_update()
                {
                    rate.observe_remote(now, sample);
                }
            }
            Self::Remote(rx) | Self::Observed(_, rx) => {
                if rx.has_changed().unwrap_or(false) {
                    rate.on_transport_sample(now, *rx.borrow_and_update());
                }
            }
        }
    }
}

// One physical display owner across all standalone hosts and Agent sessions
// in this process, independent of the lifetime of a particular IPC connection.
static CAPTURE_SLOT: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Inputs required to spawn the dedicated OS-thread Windows capture + hardware
/// encode pipeline (shared by standalone `WindowsCaptureHost` and Session N
/// `DesktopAgent`).
pub(crate) struct CapturePipelineInputs {
    pub initial_settings: StreamSettings,
    pub evidence: Option<PathBuf>,
    pub display_restore: Option<PathBuf>,
    pub desktop_policy: DesktopSwitchPolicy,
    pub cancel: tokio_util::sync::CancellationToken,
    pub keyframe: Arc<AtomicBool>,
    pub backlog: BacklogSignal,
    pub media_backlog_resets: Arc<AtomicU64>,
    pub settings_rx: watch::Receiver<StreamSettings>,
    pub telemetry: CaptureTelemetry,
    pub session_lease: Option<Arc<SessionLease>>,
}

/// Running Windows capture/encode pipeline handles returned by
/// [`spawn_capture_pipeline`].
pub(crate) struct SpawnedCapturePipeline {
    pub ready: oneshot::Receiver<(DisplayTopology, VerifiedCapture, super::VideoProfile)>,
    pub frames: mpsc::Receiver<io::Result<HostStreamItem>>,
    pub controls: mpsc::Receiver<HostControlItem>,
    pub active_monitor: ActiveMonitor,
    pub worker_done: CaptureDone,
}

/// Spawns the dedicated windowless, hookless OS thread running DXGI desktop
/// duplication, display mode management, desktop switching, cursor sync, and
/// hardware NV12 encoding.
pub(crate) fn spawn_capture_pipeline<F, E>(
    open: F,
    inputs: CapturePipelineInputs,
) -> io::Result<SpawnedCapturePipeline>
where
    F: Fn(&DesktopCapture, EncoderParameters) -> io::Result<E> + Send + 'static,
    E: WindowsVideoEncoder + 'static,
{
    let profile = inputs.initial_settings.into();
    spawn_offered_pipeline(open, None, vec![profile], inputs)
}

pub(crate) fn spawn_offered_pipeline<F, E>(
    open: F,
    local: Option<F>,
    profiles: Vec<super::VideoProfile>,
    inputs: CapturePipelineInputs,
) -> io::Result<SpawnedCapturePipeline>
where
    F: Fn(&DesktopCapture, EncoderParameters) -> io::Result<E> + Send + 'static,
    E: WindowsVideoEncoder + 'static,
{
    let CapturePipelineInputs {
        initial_settings,
        evidence,
        display_restore,
        desktop_policy,
        cancel: worker_cancel,
        keyframe,
        backlog,
        media_backlog_resets,
        mut settings_rx,
        mut telemetry,
        session_lease,
    } = inputs;
    let active_monitor = ActiveMonitor::default();
    let worker_monitor = active_monitor.clone();
    let (ready_tx, ready) = oneshot::channel();
    let (frames, source) = mpsc::channel::<io::Result<HostStreamItem>>(VIDEO_HANDOFF_CAPACITY);
    let (controls_tx, controls_rx) = mpsc::channel::<HostControlItem>(CONTROL_HANDOFF_CAPACITY);
    let (capture_lease, worker_done) = CaptureLease::acquire(&CAPTURE_SLOT)?;
    // Dedicated windowless, hookless OS thread: `SetThreadDesktop` MUST NOT
    // run on Tokio's shared blocking thread pool.
    let _worker_thread = thread::Builder::new()
        .name("miocube-desktop-capture".to_owned())
        .spawn(move || {
            // Keep standalone provider admission closed through physical retirement too.
            let _session_lease = session_lease;
            capture_lease.run(move || {
                if worker_cancel.is_cancelled() {
                    return Ok(());
                }
                let display_wake = match DisplayWakeGuard::acquire() {
                    Ok(guard) => Some(guard),
                    Err(error) => {
                        eprintln!("MioCube display wake guard unavailable: {error}");
                        None
                    }
                };
                let mut desktop_binder = InputDesktopBinder::new(desktop_policy);
                let _ = desktop_binder.sync();
                let pacer = FramePacer::new();
                let mut displays = DisplayHost::new(display_restore.as_deref());
                // Close readiness before potentially slow controller Drop on startup failure.
                let opened = ready_tx;
                let (first_desktop, first_topology) = match displays.open(
                    initial_settings.display_id,
                    &initial_settings,
                    &worker_cancel,
                    &mut desktop_binder,
                ) {
                    Ok(opened) => opened,
                    Err(_) if worker_cancel.is_cancelled() => return Ok(()),
                    Err(err) => return Err(err),
                };
                let mut desktop = Some(first_desktop);
                let mut display = open_capture(&desktop)?.info().clone();
                worker_monitor.initialize(display.origin, display.width, display.height)?;
                // Edge-triggered display request: stale ids repeated by later
                // setting updates must not switch the display again.
                let mut last_request = initial_settings.display_id.filter(|id| *id == display.id);
                let mut seen_media_backlog_resets = media_backlog_resets.load(Ordering::Acquire);
                let mut display_lost = false;
                let mut lost_streak = 0u32;
                let mut next_poll = Instant::now() + DISPLAY_POLL_INTERVAL;
                let mut next_desktop_poll = Instant::now() + desktop_policy.poll_interval;
                let mut pending_displays: Option<DisplayTopology> = None;
                let mut cursor = CursorForwarder::new();
                // Encode at the primary display's native even resolution capped by
                // the viewer's EncodeResolutionCap (default Original, capped at 4K).
                // Pointer mapping always uses the physical display rectangle.
                let clock = Instant::now();
                let open_using = |factory: &F,
                    desktop: &DesktopCapture,
                     target_codec: Codec,
                     width: u32,
                     height: u32,
                     fps: TargetFps,
                     bitrate_kbps: u32,
                     vbv_buffer_bits: u32|
                     -> io::Result<(E, EncoderParameters, VerifiedCapture, bool)> {
                        let params = EncoderConfig::desktop_stream(
                            media_codec(target_codec),
                            width,
                            height,
                            fps.as_u32(),
                            bitrate_kbps,
                        )
                        .with_vbv_buffer_bits(vbv_buffer_bits)
                        .parameters()?;
                        let encoder = factory(desktop, params.clone()).map_err(|error| {
                            if is_recoverable_encoder_error(&error, &desktop_policy) {
                                error
                            } else {
                                io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    format!("{} hardware encode: {error}", target_codec.label()),
                                )
                            }
                        })?;
                        let (capture, in_place) = qualify_capture(
                            target_codec,
                            width,
                            height,
                            fps,
                            encoder.hardware_session(),
                        )?;
                        Ok((encoder, params, capture, in_place))
                    };
                let open_validated =
                    |desktop: &DesktopCapture, codec, width, height, fps, kbps, vbv| {
                        open_using(&open, desktop, codec, width, height, fps, kbps, vbv)
                    };
                // Probe supported codecs BEFORE opening `initial_encoder` so adapters
                // with strict concurrent hardware-encoder session limits do not falsely
                // reject other codecs while a primary encoder session is held.
                let mut supported_codecs = probe_supported_codecs(
                    display.adapter.luid,
                    open_capture(&desktop)?,
                    &open,
                    &desktop_policy,
                    &worker_cancel,
                );
                if worker_cancel.is_cancelled() {
                    return Ok(());
                }
                // Keep profile preference ahead of adapter preference. An encoder
                // failure does not invalidate this desktop duplication.
                let mut failure = None;
                let mut selected = None;
                'offer: for profile in profiles {
                    let settings = StreamSettings {
                        codec: profile.codec,
                        resolution_cap: profile.resolution_cap,
                        target_fps: profile.target_fps,
                        ..initial_settings
                    };
                    let codec = settings.codec;
                    let (active_width, active_height) = wire::encode_dimensions_for_cap(
                        display.width, display.height, settings.resolution_cap,
                    )?;
                    for factory in local.iter().chain(std::iter::once(&open)) {
                        if worker_cancel.is_cancelled() { return Ok(()) }
                        let rate = CongestionRateController::new(settings, active_width, active_height, telemetry.route(), clock);
                        match open_using(factory, open_capture(&desktop)?, codec, active_width, active_height,
                            rate.effective_fps(), rate.target_bitrate_kbps(), rate.vbv_buffer_bits()) {
                            Ok(candidate) => {
                                selected = Some((settings, rate, candidate, active_width, active_height));
                                break 'offer;
                            }
                            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                                failure = Some(error);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                let (chosen, mut rate_ctrl, (initial_encoder, initial_params, mut initial_capture, mut supports_in_place_bitrate), mut active_width, mut active_height) =
                    selected.ok_or_else(|| failure.unwrap_or_else(|| io::ErrorKind::Unsupported.into()))?;
                if !supported_codecs.contains(&chosen.codec) {
                    supported_codecs.push(chosen.codec);
                }
                initial_capture = initial_capture.with_supported_codecs(supported_codecs);
                let mut applied_settings = chosen;
                let mut active_codec = chosen.codec;
                let mut encoder_codec = media_codec(active_codec);
                let initial_fps = rate_ctrl.effective_fps();
                let mut active_rotation = initial_capture.rotation;
                let mut active_encoder_name =
                    initial_encoder.hardware_session().implementation.clone();
                let mut encoder = Some(initial_encoder);
                let mut active_fps = initial_fps;
                let mut active_bitrate_kbps = initial_params.bitrate_kbps;
                let mut active_vbv_buffer_bits = initial_params.vbv_buffer_bits;
                let mut period = Duration::from_secs_f64(1.0 / f64::from(active_fps.as_u32()));
                rate_ctrl.mark_applied(clock, active_bitrate_kbps, active_fps);
                if let Some(directory) = &evidence {
                    let info = encoder
                        .as_ref()
                        .ok_or_else(|| io::Error::other("hardware encoder unavailable"))?
                        .hardware_session();
                    write_json(
                        &directory.join("capture-source.json"),
                        &json!({
                            "desktop_width": display.width,
                            "desktop_height": display.height,
                            "capture_adapter": {
                                "name": display.adapter.name.as_str(), "luid": display.adapter.luid.to_string(),
                                "vendor_id": display.adapter.vendor_id, "device_id": display.adapter.device_id
                            },
                            "output_width": active_width, "output_height": active_height,
                            "target_fps": initial_params.fps,
                            "target_bitrate_kbps": initial_params.bitrate_kbps,
                            "vbv_buffer_bits": initial_params.vbv_buffer_bits,
                            "min_qp": initial_params.min_qp,
                            "gop": initial_params.gop,
                            "codec": format!("{active_codec:?}"),
                            "encoder": hardware_session(info),
                        }),
                    )?;
                }
                if worker_cancel.is_cancelled()
                    || opened.send((first_topology, initial_capture, chosen.into())).is_err()
                {
                    return Ok(());
                }
                let mut initial_frame = InitialFrameWaiter::new(clock);
                let mut sequence = 0u64;
                let mut transition_streak = 0u32;
                let mut next = clock;
                let mut next_repeat = clock;
                let mut last_vblank_at: Option<Instant> = None;
                let mut frame_gate = FrameRateGate::new();
                let mut last_telemetry = clock;
                let mut rc_window_at = clock;
                let mut rc_window_bytes: u64 = 0;
                let mut encode_latency = EncodeLatencyTracker::new();
                let mut pending_reconfigure: Option<PendingReconfigure> = None;
                let mut captures = evidence.as_ref().map(|_| Timeline::new());
                let mut queue = evidence.as_ref().map(|_| Timeline::new());
                // Keep one scan in flight, with its own desktop binding. A
                // capture reopen invalidates both running and queued results.
                let revision = Arc::new(AtomicU64::new(0));
                let scan_revision = revision.clone();
                let (scan_tx, scan_rx) = std::sync::mpsc::sync_channel::<(u64, String)>(1);
                let (result_tx, result_rx) = std::sync::mpsc::channel();
                let scanner = thread::Builder::new().name("miocube-display-scan".into()).spawn(move || {
                    let mut binder = InputDesktopBinder::new(desktop_policy);
                    while let Ok((expected, name)) = scan_rx.recv() {
                        let scan = (|| {
                            if scan_revision.load(Ordering::Acquire) != expected
                                || binder.sync()?.desktop_name != name {
                                return Ok(None);
                            }
                            let Some((version, infos)) = DesktopCapture::enumerate_displays_at_revision(&scan_revision)? else {
                                return Ok(None);
                            };
                            Ok((version == expected && binder.sync()?.desktop_name == name).then_some(infos))
                        })();
                        if result_tx.send((expected, name, scan)).is_err() { break; }
                    }
                })?;
                let mut scanning = false;
                super::diag_log::refresh_enabled();
                if super::diag_log::enabled() {
                    super::diag_log::emit(
                        "host-capture",
                        &format!(
                            "\"event\":\"start\",\"codec\":\"{}\",\"w\":{},\"h\":{},\"fps\":{},\"br_kbps\":{},\"cfps\":{},\"disp_hz\":{},\"in_place\":{}",
                            active_codec.label(),
                            active_width,
                            active_height,
                            active_fps.as_u32(),
                            active_bitrate_kbps,
                            applied_settings.constant_fps,
                            display.refresh_hz,
                            supports_in_place_bitrate,
                        ),
                    );
                }
                let mut d_sec_at = Instant::now();
                let mut d_new: u64 = 0;
                let mut d_rep: u64 = 0;
                let mut d_rep_full: u64 = 0;
                let mut d_enc: u64 = 0;
                let mut d_idr: u64 = 0;
                let mut d_full: u64 = 0;
                let mut d_enc_max_us: u64 = 0;
                let mut d_acq_max_us: u64 = 0;
                let mut d_bytes: u64 = 0;
                let mut d_new_bytes: u64 = 0;
                let mut d_rep_bytes: u64 = 0;
                let mut d_idr_bytes: u64 = 0;
                let mut d_in_place: u64 = 0;
                let mut d_reopens: u64 = 0;
                let mut d_backlog_seen: u64 = 0;
                let mut d_gated: u64 = 0;
                let run = (|| {
                    while !worker_cancel.is_cancelled() {
                        if super::diag_log::enabled()
                            && d_sec_at.elapsed() >= Duration::from_secs(1)
                        {
                            let ms = d_sec_at.elapsed().as_millis().max(1) as u64;
                            d_sec_at = Instant::now();
                            super::diag_log::emit(
                                "host-capture",
                                &format!(
                                    "\"event\":\"sec\",\"ms\":{},\"new\":{},\"rep\":{},\"rep_full\":{},\"gated\":{},\"enc\":{},\"idr\":{},\"full\":{},\"enc_max_us\":{},\"acq_max_us\":{},\"bytes\":{},\"new_bytes\":{},\"rep_bytes\":{},\"idr_bytes\":{},\"fps\":{},\"br_kbps\":{},\"rc_fps\":{},\"rc_kbps\":{},\"in_place_n\":{},\"reopens\":{},\"br_resets\":{}",
                                    ms,
                                    d_new,
                                    d_rep,
                                    d_rep_full,
                                    d_gated,
                                    d_enc,
                                    d_idr,
                                    d_full,
                                    d_enc_max_us,
                                    d_acq_max_us,
                                    d_bytes,
                                    d_new_bytes,
                                    d_rep_bytes,
                                    d_idr_bytes,
                                    active_fps.as_u32(),
                                    active_bitrate_kbps,
                                    rate_ctrl.effective_fps().as_u32(),
                                    rate_ctrl.target_bitrate_kbps(),
                                    d_in_place,
                                    d_reopens,
                                    d_backlog_seen,
                                ),
                            );
                            d_new = 0;
                            d_rep = 0;
                            d_rep_full = 0;
                            d_gated = 0;
                            d_enc = 0;
                            d_idr = 0;
                            d_full = 0;
                            d_enc_max_us = 0;
                            d_acq_max_us = 0;
                            d_bytes = 0;
                            d_new_bytes = 0;
                            d_rep_bytes = 0;
                            d_idr_bytes = 0;
                            d_in_place = 0;
                            d_reopens = 0;
                            d_backlog_seen = 0;
                        }
                        // 1. Apply live viewer UpdateSettings (codec / resolution / FPS / bitrate)
                        //    and display switches (viewer pick, host mode, hot-unplug).
                        let mut switch: Option<Option<u32>> = if display_lost {
                            display_lost = false;
                            Some(Some(display.id))
                        } else {
                            None
                        };
                        let mut ordinary: Option<StreamSettings> = None;
                        let prev_applied_settings = applied_settings;
                        if settings_rx.has_changed().unwrap_or(false) {
                            let updated = *settings_rx.borrow_and_update();
                            let request_changed = updated.display_id.is_some()
                                && updated.display_id != last_request
                                && updated.display_id != Some(display.id)
                                && displays
                                    .topology
                                    .displays
                                    .iter()
                                    .any(|candidate| Some(candidate.id) == updated.display_id);
                            last_request = updated.display_id;
                            let mode_changed = updated.host_display_mode
                                != applied_settings.host_display_mode
                                || (updated.host_display_mode == HostDisplayMode::UseClient
                                    && updated.client_monitor_size
                                        != applied_settings.client_monitor_size);
                            let constant_fps_enabled =
                                updated.constant_fps && !applied_settings.constant_fps;
                            let video_settings_changed = updated.codec != applied_settings.codec
                                || updated.resolution_cap != applied_settings.resolution_cap
                                || updated.target_fps != applied_settings.target_fps
                                || updated.max_bitrate != applied_settings.max_bitrate
                                || updated.constant_fps != applied_settings.constant_fps;
                            applied_settings = updated;
                            if constant_fps_enabled {
                                next = Instant::now();
                                next_repeat = next;
                            }
                            if request_changed {
                                switch = Some(updated.display_id);
                            } else if mode_changed {
                                switch.get_or_insert(Some(display.id));
                            } else if video_settings_changed {
                                ordinary = Some(updated);
                            }
                        }
                        if let Some(request) = switch {
                            revision.fetch_add(1, Ordering::AcqRel);
                            pending_displays = None;
                            let generation = worker_monitor.begin_switch();
                            if desktop_policy.allow_secure_desktops && transition_streak > 0 {
                                let shift = transition_streak.saturating_sub(1).min(3);
                                let backoff = Duration::from_millis((100u64 << shift).min(500));
                                let deadline = Instant::now() + backoff;
                                while Instant::now() < deadline {
                                    if worker_cancel.is_cancelled() {
                                        return Ok(());
                                    }
                                    thread::sleep(
                                        deadline
                                            .saturating_duration_since(Instant::now())
                                            .min(Duration::from_millis(25)),
                                    );
                                }
                            }
                            let now = Instant::now();
                            // Release capture + encoder first; the previous monitor's
                            // mode is restored before the next one is changed and DXGI
                            // duplication must be released before SetThreadDesktop.
                            drop(encoder.take());
                            drop(desktop.take());
                            match desktop_binder.force_rebind() {
                                Ok(_) => {
                                    if let Some(wake) = display_wake.as_ref() {
                                        let _ = wake.pulse();
                                    }
                                }
                                Err(err)
                                    if err.kind() == io::ErrorKind::PermissionDenied
                                        && !desktop_policy.allow_secure_desktops
                                        && lost_streak > DISPLAY_OPEN_ATTEMPTS =>
                                {
                                    return Err(err);
                                }
                                Err(_) => {}
                            }
                            let (new_desktop, mut topology) = match displays.open(
                                request,
                                &applied_settings,
                                &worker_cancel,
                                &mut desktop_binder,
                            ) {
                                Ok(opened) => opened,
                                Err(_) if worker_cancel.is_cancelled() => return Ok(()),
                                Err(err) => return Err(err),
                            };
                            desktop = Some(new_desktop);
                            cursor.reset();
                            display = open_capture(&desktop)?.info().clone();
                            let (next_w, next_h) = wire::encode_dimensions_for_cap(
                                display.width,
                                display.height,
                                applied_settings.resolution_cap,
                            )?;
                            rate_ctrl.on_settings_changed(
                                now,
                                applied_settings,
                                next_w,
                                next_h,
                                telemetry.route(),
                            );
                            let next_fps = rate_ctrl.effective_fps();
                            let next_kbps = rate_ctrl.target_bitrate_kbps();
                            let next_vbv = rate_ctrl.vbv_buffer_bits();
                            let (reopened, new_params, new_capture, in_place, reopened_codec) = match open_validated(
                                open_capture(&desktop)?,
                                applied_settings.codec,
                                next_w,
                                next_h,
                                next_fps,
                                next_kbps,
                                next_vbv,
                            ) {
                                Ok((e, p, c, ip)) => (e, p, c, ip, applied_settings.codec),
                                Err(error)
                                    if is_recoverable_encoder_error(&error, &desktop_policy) =>
                                {
                                    record_recoverable_rebind(
                                        error,
                                        &desktop_policy,
                                        &mut transition_streak,
                                        &mut lost_streak,
                                    )?;
                                    display_lost = true;
                                    continue;
                                }
                                Err(error) if applied_settings.codec != active_codec => {
                                    let failed_codec = applied_settings.codec;
                                    eprintln!(
                                        "MioCube host codec switch to {} during display reopen failed ({error}); falling back to {}",
                                        failed_codec.label(),
                                        active_codec.label(),
                                    );
                                    applied_settings.codec = active_codec;
                                    rate_ctrl.on_settings_changed(
                                        now,
                                        applied_settings,
                                        next_w,
                                        next_h,
                                        telemetry.route(),
                                    );
                                    let fallback_fps = rate_ctrl.effective_fps();
                                    let fallback_kbps = rate_ctrl.target_bitrate_kbps();
                                    let fallback_vbv = rate_ctrl.vbv_buffer_bits();
                                    topology = displays.set_notice(Some(format!(
                                        "编码器不支持 {}，已回退保持 {}",
                                        failed_codec.label(),
                                        active_codec.label(),
                                    )));
                                    match open_validated(
                                        open_capture(&desktop)?,
                                        active_codec,
                                        next_w,
                                        next_h,
                                        fallback_fps,
                                        fallback_kbps,
                                        fallback_vbv,
                                    ) {
                                        Ok((e, p, c, ip)) => (e, p, c, ip, active_codec),
                                        Err(fallback_err)
                                            if is_recoverable_encoder_error(
                                                &fallback_err,
                                                &desktop_policy,
                                            ) =>
                                        {
                                            record_recoverable_rebind(
                                                fallback_err,
                                                &desktop_policy,
                                                &mut transition_streak,
                                                &mut lost_streak,
                                            )?;
                                            display_lost = true;
                                            continue;
                                        }
                                        Err(fallback_err) => return Err(fallback_err),
                                    }
                                }
                                Err(error) => return Err(error),
                            };
                            validate_monitor_bounds(display.origin, display.width, display.height)?;
                            active_rotation = new_capture.rotation;
                            active_encoder_name =
                                reopened.hardware_session().implementation.clone();
                            encoder = Some(reopened);
                            active_codec = reopened_codec;
                            encoder_codec = media_codec(active_codec);
                            active_width = next_w;
                            active_height = next_h;
                            active_fps = rate_ctrl.effective_fps();
                            active_bitrate_kbps = new_params.bitrate_kbps;
                            active_vbv_buffer_bits = new_params.vbv_buffer_bits;
                            supports_in_place_bitrate = in_place;
                            period = Duration::from_secs_f64(1.0 / f64::from(active_fps.as_u32()));
                            rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                            encode_latency.reset();
                            last_vblank_at = None;
                            rc_window_at = now;
                            rc_window_bytes = 0;
                            if last_request.is_some() && last_request != Some(display.id) {
                                last_request = None;
                            }
                            pending_displays = None;
                            pending_reconfigure = Some(PendingReconfigure {
                                capture: new_capture,
                                topology: Some(topology),
                                target: Some((generation, DesktopRect::new(display.origin.0, display.origin.1, display.width, display.height))),
                            });
                            initial_frame = InitialFrameWaiter::new(Instant::now());
                            frame_gate.reset();
                            next = now;
                            next_repeat = now;
                            next_poll = now + DISPLAY_POLL_INTERVAL;
                        } else if let Some(updated) = ordinary {
                            let (next_w, next_h) = wire::encode_dimensions_for_cap(
                                display.width,
                                display.height,
                                updated.resolution_cap,
                            )?;
                            let structural_change = updated.codec != active_codec
                                || (next_w, next_h) != (active_width, active_height);
                            let now = Instant::now();
                            rate_ctrl.on_settings_changed(
                                now,
                                updated,
                                next_w,
                                next_h,
                                telemetry.route(),
                            );
                            let next_fps = rate_ctrl.effective_fps();
                            let next_kbps = rate_ctrl.target_bitrate_kbps();
                            let next_vbv = rate_ctrl.vbv_buffer_bits();
                            let fps_changed = next_fps != active_fps;
                            if structural_change || fps_changed {
                                let desktop_ref = open_capture(&desktop)?;
                                match reopen_encoder_with_rollback(
                                    &mut encoder,
                                    || {
                                        open_validated(
                                            desktop_ref,
                                            updated.codec,
                                            next_w,
                                            next_h,
                                            next_fps,
                                            next_kbps,
                                            next_vbv,
                                        )
                                    },
                                    || {
                                        open_validated(
                                            desktop_ref,
                                            active_codec,
                                            active_width,
                                            active_height,
                                            active_fps,
                                            active_bitrate_kbps,
                                            active_vbv_buffer_bits,
                                        )
                                    },
                                    &desktop_policy,
                                ) {
                                    ReconfigureOutcome::Replaced {
                                        encoder: reopened,
                                        params: new_params,
                                        capture: new_capture,
                                        in_place,
                                    } => {
                                        active_rotation = new_capture.rotation;
                                        active_encoder_name =
                                            reopened.hardware_session().implementation.clone();
                                        encoder = Some(reopened);
                                        active_codec = updated.codec;
                                        encoder_codec = media_codec(active_codec);
                                        active_width = next_w;
                                        active_height = next_h;
                                        active_fps = next_fps;
                                        active_bitrate_kbps = new_params.bitrate_kbps;
                                        active_vbv_buffer_bits = new_params.vbv_buffer_bits;
                                        supports_in_place_bitrate = in_place;
                                        period = Duration::from_secs_f64(
                                            1.0 / f64::from(active_fps.as_u32()),
                                        );
                                        rate_ctrl.mark_applied(
                                            now,
                                            active_bitrate_kbps,
                                            active_fps,
                                        );
                                        encode_latency.reset();
                                        last_vblank_at = None;
                                        frame_gate.reset();
                                        rc_window_at = now;
                                        rc_window_bytes = 0;
                                        let prev = pending_reconfigure.take();
                                        pending_reconfigure = Some(PendingReconfigure {
                                            capture: new_capture,
                                            topology: prev.as_ref().and_then(|p| p.topology.clone()),
                                            target: prev.and_then(|p| p.target),
                                        });
                                        next = now;
                                        next_repeat = now;
                                    }
                                    ReconfigureOutcome::Recoverable(error) => {
                                        record_recoverable_rebind(
                                            error,
                                            &desktop_policy,
                                            &mut transition_streak,
                                            &mut lost_streak,
                                        )?;
                                        display_lost = true;
                                        continue;
                                    }
                                    ReconfigureOutcome::KeptExisting(error) => {
                                        eprintln!(
                                            "MioCube host encoder reconfigure failed (codec={} {}x{}@{}fps {}kbps): {error}; keeping active encoder (codec={} {}x{}@{}fps)",
                                            updated.codec.label(),
                                            next_w,
                                            next_h,
                                            next_fps.as_u32(),
                                            next_kbps,
                                            active_codec.label(),
                                            active_width,
                                            active_height,
                                            active_fps.as_u32(),
                                        );
                                        applied_settings.codec = active_codec;
                                        applied_settings.resolution_cap =
                                            prev_applied_settings.resolution_cap;
                                        applied_settings.target_fps =
                                            prev_applied_settings.target_fps;
                                        applied_settings.max_bitrate =
                                            prev_applied_settings.max_bitrate;
                                        applied_settings.constant_fps =
                                            prev_applied_settings.constant_fps;
                                        rate_ctrl.on_settings_changed(
                                            now,
                                            applied_settings,
                                            active_width,
                                            active_height,
                                            telemetry.route(),
                                        );
                                        rate_ctrl.mark_applied(
                                            now,
                                            active_bitrate_kbps,
                                            active_fps,
                                        );
                                        let rollback_notice = format!(
                                            "编码器切换失败（{} {}×{} @{}fps），已回滚保持 {} {}×{} @{}fps",
                                            updated.codec.label(),
                                            next_w,
                                            next_h,
                                            next_fps.as_u32(),
                                            active_codec.label(),
                                            active_width,
                                            active_height,
                                            active_fps.as_u32(),
                                        );
                                        let rollback_topology =
                                            displays.set_notice(Some(rollback_notice));
                                        if updated.codec != active_codec
                                            && let Some(existing) = encoder.as_ref()
                                            && let Ok((rollback_capture, _)) = qualify_capture(
                                                active_codec,
                                                active_width,
                                                active_height,
                                                active_fps,
                                                existing.hardware_session(),
                                            )
                                        {
                                            pending_displays = None;
                                            let prev = pending_reconfigure.take();
                                            pending_reconfigure = Some(PendingReconfigure {
                                                capture: rollback_capture,
                                                topology: Some(rollback_topology),
                                                target: prev.and_then(|p| p.target),
                                            });
                                            next = now;
                                            next_repeat = now;
                                        } else {
                                            pending_displays = Some(rollback_topology);
                                        }
                                    }
                                }
                            } else if next_kbps != active_bitrate_kbps
                                || next_vbv != active_vbv_buffer_bits
                            {
                                let applied_in_place = if supports_in_place_bitrate {
                                    match encoder
                                        .as_mut()
                                        .ok_or_else(|| {
                                            io::Error::other("hardware encoder unavailable")
                                        })?
                                        .set_bitrate(next_kbps, next_vbv)
                                    {
                                        Ok(applied) => applied,
                                        Err(error)
                                            if is_recoverable_encoder_error(
                                                &error,
                                                &desktop_policy,
                                            ) =>
                                        {
                                            record_recoverable_rebind(
                                                error,
                                                &desktop_policy,
                                                &mut transition_streak,
                                                &mut lost_streak,
                                            )?;
                                            display_lost = true;
                                            continue;
                                        }
                                        Err(error) => return Err(error),
                                    }
                                } else {
                                    false
                                };
                                if applied_in_place {
                                    active_bitrate_kbps = next_kbps;
                                    active_vbv_buffer_bits = next_vbv;
                                    rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                                } else {
                                    supports_in_place_bitrate = false;
                                    let desktop_ref = open_capture(&desktop)?;
                                    match reopen_encoder_with_rollback(
                                        &mut encoder,
                                        || {
                                            open_validated(
                                                desktop_ref,
                                                active_codec,
                                                active_width,
                                                active_height,
                                                active_fps,
                                                next_kbps,
                                                next_vbv,
                                            )
                                        },
                                        || {
                                            open_validated(
                                                desktop_ref,
                                                active_codec,
                                                active_width,
                                                active_height,
                                                active_fps,
                                                active_bitrate_kbps,
                                                active_vbv_buffer_bits,
                                            )
                                        },
                                        &desktop_policy,
                                    ) {
                                        ReconfigureOutcome::Replaced {
                                            encoder: reopened,
                                            params: new_params,
                                            capture: new_capture,
                                            in_place,
                                        } => {
                                            let new_encoder_name = reopened
                                                .hardware_session()
                                                .implementation
                                                .clone();
                                            let seamless = can_use_seamless_bitrate_idr(
                                                active_codec,
                                                active_fps,
                                                active_fps,
                                                (active_width, active_height),
                                                &new_capture,
                                                active_rotation,
                                                &active_encoder_name,
                                                &new_encoder_name,
                                                pending_reconfigure.is_some(),
                                            );
                                            d_reopens += 1;
                                            active_rotation = new_capture.rotation;
                                            active_encoder_name = new_encoder_name;
                                            encoder = Some(reopened);
                                            active_bitrate_kbps = new_params.bitrate_kbps;
                                            active_vbv_buffer_bits = new_params.vbv_buffer_bits;
                                            supports_in_place_bitrate = in_place;
                                            rate_ctrl.mark_applied(
                                                now,
                                                active_bitrate_kbps,
                                                active_fps,
                                            );
                                            if seamless {
                                                keyframe.store(true, Ordering::Release);
                                            } else {
                                                let prev = pending_reconfigure.take();
                                                pending_reconfigure = Some(PendingReconfigure {
                                                    capture: new_capture,
                                                    topology: prev
                                                        .as_ref()
                                                        .and_then(|p| p.topology.clone()),
                                                    target: prev.and_then(|p| p.target),
                                                });
                                            }
                                            next = now;
                                            next_repeat = now;
                                        }
                                        ReconfigureOutcome::Recoverable(error) => {
                                            record_recoverable_rebind(
                                                error,
                                                &desktop_policy,
                                                &mut transition_streak,
                                                &mut lost_streak,
                                            )?;
                                            display_lost = true;
                                            continue;
                                        }
                                        ReconfigureOutcome::KeptExisting(error) => {
                                            eprintln!(
                                                "MioCube host bitrate reopen failed (codec={} {}kbps): {error}; keeping active encoder ({}kbps)",
                                                active_codec.label(),
                                                next_kbps,
                                                active_bitrate_kbps,
                                            );
                                            applied_settings.max_bitrate =
                                                prev_applied_settings.max_bitrate;
                                            rate_ctrl.on_settings_changed(
                                                now,
                                                applied_settings,
                                                active_width,
                                                active_height,
                                                telemetry.route(),
                                            );
                                            rate_ctrl.mark_applied(
                                                now,
                                                active_bitrate_kbps,
                                                active_fps,
                                            );
                                            let rollback_notice = format!(
                                                "码率上限切换失败（{} Mbps），已保持当前码率",
                                                (next_kbps + 500) / 1_000,
                                            );
                                            pending_displays =
                                                Some(displays.set_notice(Some(rollback_notice)));
                                        }
                                    }
                                }
                            }
                        }

                        // 2. Transport media backlog feedback + periodic telemetry
                        // sampling for congestion rate control.
                        let now = Instant::now();
                        let observed_resets = media_backlog_resets.load(Ordering::Acquire);
                        let mut poll_rate_ctrl = false;
                        if observed_resets != seen_media_backlog_resets {
                            d_backlog_seen += observed_resets.saturating_sub(seen_media_backlog_resets);
                            seen_media_backlog_resets = observed_resets;
                            rate_ctrl.on_media_backlog_reset(now);
                            poll_rate_ctrl = true;
                        }
                        if now.duration_since(last_telemetry) >= TELEMETRY_INTERVAL {
                            last_telemetry = now;
                            let rc_elapsed_ms = now.duration_since(rc_window_at).as_millis() as u64;
                            if rc_elapsed_ms > 0 {
                                let actual_kbps = u32::try_from(
                                    rc_window_bytes.saturating_mul(8) / rc_elapsed_ms,
                                )
                                .unwrap_or(u32::MAX);
                                rate_ctrl.record_actual_send_kbps(now, actual_kbps);
                            }
                            rc_window_at = now;
                            rc_window_bytes = 0;
                            rate_ctrl.set_live_bitrate(supports_in_place_bitrate);
                            telemetry.observe(now, &mut rate_ctrl);
                            poll_rate_ctrl = true;
                        }
                        if poll_rate_ctrl {
                            match rate_ctrl.poll_action(now, supports_in_place_bitrate) {
                                RateAction::None => {}
                                RateAction::UpdateBitrateInPlace {
                                    bitrate_kbps,
                                    vbv_buffer_bits,
                                } => {
                                    let applied = match encoder
                                        .as_mut()
                                        .ok_or_else(|| {
                                            io::Error::other("hardware encoder unavailable")
                                        })?
                                        .set_bitrate(bitrate_kbps, vbv_buffer_bits)
                                    {
                                        Ok(applied) => applied,
                                        Err(error)
                                            if is_recoverable_encoder_error(
                                                &error,
                                                &desktop_policy,
                                            ) =>
                                        {
                                            record_recoverable_rebind(
                                                error,
                                                &desktop_policy,
                                                &mut transition_streak,
                                                &mut lost_streak,
                                            )?;
                                            display_lost = true;
                                            continue;
                                        }
                                        Err(error) => return Err(error),
                                    };
                                    if applied {
                                        d_in_place += 1;
                                        if super::diag_log::enabled() {
                                            super::diag_log::emit(
                                                "host-capture",
                                                &format!(
                                                    "\"event\":\"in_place_br\",\"applied\":true,\"old_kbps\":{},\"new_kbps\":{}",
                                                    active_bitrate_kbps, bitrate_kbps
                                                ),
                                            );
                                        }
                                        active_bitrate_kbps = bitrate_kbps;
                                        active_vbv_buffer_bits = vbv_buffer_bits;
                                        rate_ctrl.mark_applied(
                                            now,
                                            active_bitrate_kbps,
                                            active_fps,
                                        );
                                    } else {
                                        if super::diag_log::enabled() {
                                            super::diag_log::emit(
                                                "host-capture",
                                                &format!(
                                                    "\"event\":\"in_place_br\",\"applied\":false,\"old_kbps\":{},\"new_kbps\":{}",
                                                    active_bitrate_kbps, bitrate_kbps
                                                ),
                                            );
                                        }
                                        supports_in_place_bitrate = false;
                                    }
                                }
                                RateAction::ReopenEncoder {
                                    bitrate_kbps,
                                    vbv_buffer_bits,
                                    fps,
                                } => {
                                    let reopen_t0 = Instant::now();
                                    let old_fps = active_fps.as_u32();
                                    let old_br = active_bitrate_kbps;
                                    let desktop_ref = open_capture(&desktop)?;
                                    match reopen_encoder_with_rollback(
                                        &mut encoder,
                                        || {
                                            open_validated(
                                                desktop_ref,
                                                active_codec,
                                                active_width,
                                                active_height,
                                                fps,
                                                bitrate_kbps,
                                                vbv_buffer_bits,
                                            )
                                        },
                                        || {
                                            open_validated(
                                                desktop_ref,
                                                active_codec,
                                                active_width,
                                                active_height,
                                                active_fps,
                                                active_bitrate_kbps,
                                                active_vbv_buffer_bits,
                                            )
                                        },
                                        &desktop_policy,
                                    ) {
                                        ReconfigureOutcome::Replaced {
                                            encoder: reopened,
                                            params: new_params,
                                            capture: new_capture,
                                            in_place,
                                        } => {
                                            let new_encoder_name = reopened
                                                .hardware_session()
                                                .implementation
                                                .clone();
                                            let seamless = can_use_seamless_bitrate_idr(
                                                active_codec,
                                                active_fps,
                                                fps,
                                                (active_width, active_height),
                                                &new_capture,
                                                active_rotation,
                                                &active_encoder_name,
                                                &new_encoder_name,
                                                pending_reconfigure.is_some(),
                                            );
                                            d_reopens += 1;
                                            if super::diag_log::enabled() {
                                                super::diag_log::emit(
                                                    "host-capture",
                                                    &format!(
                                                        "\"event\":\"reopen\",\"outcome\":\"replaced\",\"seamless\":{},\"reopen_ms\":{},\"old_fps\":{},\"new_fps\":{},\"old_br\":{},\"new_br\":{},\"in_place\":{}",
                                                        seamless,
                                                        reopen_t0.elapsed().as_millis(),
                                                        old_fps,
                                                        fps.as_u32(),
                                                        old_br,
                                                        new_params.bitrate_kbps,
                                                        in_place
                                                    ),
                                                );
                                            }
                                            active_rotation = new_capture.rotation;
                                            active_encoder_name = new_encoder_name;
                                            encoder = Some(reopened);
                                            active_fps = fps;
                                            if active_fps.as_u32() != old_fps {
                                                frame_gate.reset();
                                            }
                                            active_bitrate_kbps = new_params.bitrate_kbps;
                                            active_vbv_buffer_bits = new_params.vbv_buffer_bits;
                                            supports_in_place_bitrate = in_place;
                                            period = Duration::from_secs_f64(
                                                1.0 / f64::from(active_fps.as_u32()),
                                            );
                                            rate_ctrl.mark_applied(
                                                now,
                                                active_bitrate_kbps,
                                                active_fps,
                                            );
                                            if seamless {
                                                keyframe.store(true, Ordering::Release);
                                            } else {
                                                let prev = pending_reconfigure.take();
                                                pending_reconfigure = Some(PendingReconfigure {
                                                    capture: new_capture,
                                                    topology: prev
                                                        .as_ref()
                                                        .and_then(|p| p.topology.clone()),
                                                    target: prev.and_then(|p| p.target),
                                                });
                                            }
                                            next = now;
                                            next_repeat = now;
                                        }
                                        ReconfigureOutcome::Recoverable(error) => {
                                            record_recoverable_rebind(
                                                error,
                                                &desktop_policy,
                                                &mut transition_streak,
                                                &mut lost_streak,
                                            )?;
                                            display_lost = true;
                                            continue;
                                        }
                                        ReconfigureOutcome::KeptExisting(error) => {
                                            eprintln!(
                                                "MioCube host rate-control reopen failed (codec={} {}fps {}kbps): {error}; keeping active encoder ({}fps {}kbps)",
                                                active_codec.label(),
                                                fps.as_u32(),
                                                bitrate_kbps,
                                                active_fps.as_u32(),
                                                active_bitrate_kbps,
                                            );
                                            rate_ctrl.mark_applied(
                                                now,
                                                active_bitrate_kbps,
                                                active_fps,
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        // 2b. Read-only desktop-switch polling, hot-plug detection, and deferred display list delivery.
                        // Never call `SetThreadDesktop` while DXGI duplication / encoder are alive:
                        // detect the switch read-only here, then drop capture + encoder before rebinding.
                        if now >= next_desktop_poll {
                            next_desktop_poll = now + desktop_policy.poll_interval;
                            match InputDesktopBinder::query_active_desktop() {
                                Ok((kind, name)) => {
                                    let changed = desktop_binder.current_kind() != Some(&kind)
                                        || desktop_binder.current_name() != Some(name.as_str());
                                    if changed && desktop_policy.is_desktop_allowed(&kind) {
                                        display_lost = true;
                                        continue;
                                    }
                                }
                                Err(_) if desktop_policy.allow_secure_desktops => {
                                    display_lost = true;
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                        if now >= next_poll && !scanning {
                            next_poll = now + DISPLAY_POLL_INTERVAL;
                            if let Some(name) = desktop_binder.current_name() {
                                scan_tx.send((revision.load(Ordering::Acquire), name.to_owned()))
                                    .map_err(|_| io::Error::other("display scanner stopped"))?;
                                scanning = true;
                            }
                        }
                        if scanning && let Ok((version, name, result)) = result_rx.try_recv() {
                            scanning = false;
                            if revision.load(Ordering::Acquire) != version
                                || desktop_binder.current_name() != Some(name.as_str()) {
                                continue;
                            }
                            let infos = match result {
                                Ok(None) => continue,
                                Ok(Some(infos)) => Ok(infos),
                                Err(err) => Err(err),
                            };
                            match displays.poll(&display, infos) {
                                DisplayPoll::Unchanged => {}
                                DisplayPoll::ActiveGone => {
                                    display_lost = true;
                                    // Reopen right away instead of waiting a frame.
                                    continue;
                                }
                                DisplayPoll::Changed(topology, fresh) => {
                                    if display.origin != fresh.origin {
                                        // An origin move is a geometry change, not a list refresh.
                                        display_lost = true;
                                        continue;
                                    }
                                    display.primary = fresh.primary;
                                    display.refresh_hz = fresh.refresh_hz;
                                    pending_displays = Some(topology);
                                }
                            }
                        }
                        if let Some(topology) = pending_displays.take() {
                            match controls_tx.try_send(HostControlItem::Displays(topology)) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(HostControlItem::Displays(
                                    topology,
                                ))) => pending_displays = Some(topology),
                                Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
                            }
                        }

                        if !cursor.flush(&controls_tx) {
                            return Ok(());
                        }

                        // 3. DWM-native pacing + event-driven DXGI capture / constant-FPS cadence.
                        let need_keyframe =
                            keyframe.load(Ordering::Acquire) || pending_reconfigure.is_some();
                        let constant_fps = applied_settings.constant_fps;
                        let display_refresh_hz = display.refresh_hz.max(1);
                        let down_stepping = active_fps.as_u32() < display_refresh_hz;
                        let repeat_fps = effective_constant_fps_repeat_rate(
                            active_fps.as_u32(),
                            display_refresh_hz,
                            rate_ctrl.target_bitrate_kbps(),
                            u64::from(active_width).saturating_mul(u64::from(active_height)),
                        );
                        let repeat_period = if repeat_fps == active_fps.as_u32() {
                            period
                        } else {
                            Duration::from_secs_f64(1.0 / f64::from(repeat_fps))
                        };
                        let repeat_base = constant_fps_repeat_base(
                            next,
                            next_repeat,
                            active_fps.as_u32(),
                            repeat_fps,
                        );
                        if !need_keyframe
                            && down_stepping
                            && let Some(wait) = next.checked_duration_since(Instant::now())
                        {
                            let mut remaining = wait.min(period);
                            while !worker_cancel.is_cancelled() && !keyframe.load(Ordering::Acquire)
                                && !settings_rx.has_changed().unwrap_or(false) {
                                pacer.wait(remaining.min(Duration::from_millis(4)));
                                let Some(left) = next.checked_duration_since(Instant::now()) else { break };
                                remaining = left.min(period);
                            }
                        }
                        if worker_cancel.is_cancelled() {
                            break;
                        }
                        let acquire_started = Instant::now();
                        let acquire_budget = period.min(MAX_IDLE_ACQUIRE_WAIT);
                        let mut lost = None;
                        let capture = desktop
                            .as_mut()
                            .ok_or_else(|| io::Error::other("desktop capture unavailable"))?;
                        if need_keyframe
                            && !capture.has_cached_frame()
                            && !initial_frame.accept_unchanged()
                        {
                            initial_frame.rearm(Instant::now());
                        }
                        let acquired = if need_keyframe {
                            let quick_poll = if frames.capacity() == 0 {
                                Duration::from_millis(2)
                            } else {
                                Duration::ZERO
                            };
                            match capture.next_frame_or_cached_recovery(quick_poll, acquire_budget)
                            {
                                Ok(acquired) => acquired,
                                Err(error)
                                    if desktop_policy
                                        .should_rebind_for_error(error.kind(), None) =>
                                {
                                    lost = Some(error);
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        } else if constant_fps {
                            let repeat_deadline = constant_fps_repeat_deadline(
                                repeat_base,
                                last_vblank_at,
                                repeat_fps,
                                display_refresh_hz,
                            );
                            match capture.next_frame_constant(
                                repeat_deadline,
                                acquire_budget,
                                initial_frame.accept_unchanged(),
                            ) {
                                Ok(acquired) => acquired,
                                Err(error)
                                    if desktop_policy
                                        .should_rebind_for_error(error.kind(), None) =>
                                {
                                    lost = Some(error);
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        } else {
                            let acquired = if initial_frame.accept_unchanged() {
                                capture.next_frame_with_initial(acquire_budget, true)
                            } else {
                                let budget = MAX_IDLE_ACQUIRE_WAIT
                                    .min(next_desktop_poll.saturating_duration_since(acquire_started))
                                    .min(if scanning { MAX_IDLE_ACQUIRE_WAIT } else { next_poll.saturating_duration_since(acquire_started) })
                                    .min((last_telemetry + TELEMETRY_INTERVAL).saturating_duration_since(acquire_started));
                                capture.next_frame_change_driven(acquire_budget, budget)
                            };
                            match acquired {
                                Ok(acquired) => acquired,
                                Err(error)
                                    if desktop_policy
                                        .should_rebind_for_error(error.kind(), None) =>
                                {
                                    lost = Some(error);
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        };
                        let mut captured = match acquired {
                            Some(captured) => captured,
                            None => {
                            // Release the (empty) capture borrow before reading the
                            // pointer news back from the capture itself.
                            drop(acquired);
                            // Pointer-only acquisitions carry cursor news but no
                            // pixels: forward it at once, never as a video frame.
                            if let Some(update) = desktop
                                .as_mut()
                                .and_then(|capture| capture.take_pointer_update())
                            {
                                cursor.observe(update);
                                if !cursor.flush(&controls_tx) {
                                    return Ok(());
                                }
                            }
                            if let Some(error) = lost {
                                // ACCESS_LOST / desktop transition: drop capture + encoder first
                                // on the next iteration, then force_rebind and reopen with
                                // cancellation-aware bounded backoff. In service_agent mode,
                                // desktop-switch errors must not tear down the QUIC stream.
                                if desktop_policy.allow_secure_desktops
                                    && is_desktop_switch_error(&error)
                                {
                                    transition_streak = transition_streak.saturating_add(1);
                                } else {
                                    lost_streak += 1;
                                    if lost_streak > DISPLAY_OPEN_ATTEMPTS {
                                        return Err(error);
                                    }
                                }
                                display_lost = true;
                                continue;
                            }
                            if initial_frame.should_nudge(Instant::now()) {
                                nudge_initial_desktop_frame();
                            }
                            continue;
                            }
                        };
                        lost_streak = 0;
                        if let Some(update) = captured.take_pointer_update() {
                            cursor.observe(update);
                            if !cursor.flush(&controls_tx) {
                                let _ = captured.finish();
                                return Ok(());
                            }
                        }
                        let is_repeat = captured.is_repeat();
                        if need_keyframe || sequence == 0 {
                            if is_repeat {
                                frame_gate.reset();
                            } else {
                                frame_gate.record_admitted(captured.captured_at);
                            }
                        } else if !is_repeat
                            && (!constant_fps || down_stepping)
                            && !frame_gate.admit(captured.captured_at, period)
                        {
                            d_gated += 1;
                            if let Err(error) = captured.finish() {
                                if is_recoverable_encoder_error(&error, &desktop_policy)
                                    || desktop_policy.should_rebind_for_error(error.kind(), None)
                                {
                                    record_recoverable_rebind(
                                        error,
                                        &desktop_policy,
                                        &mut transition_streak,
                                        &mut lost_streak,
                                    )?;
                                    display_lost = true;
                                } else {
                                    return Err(error);
                                }
                            }
                            continue;
                        }
                        if constant_fps
                            && is_repeat
                            && !need_keyframe
                            && let Some(sub_ms) = repeat_base.checked_duration_since(Instant::now())
                        {
                            pacer.wait(sub_ms);
                        }
                        let paced_at = if constant_fps && is_repeat && !need_keyframe {
                            Instant::now()
                        } else {
                            captured.captured_at
                        };
                        if !is_repeat {
                            last_vblank_at = Some(captured.captured_at);
                        }
                        let acquire = acquire_started.elapsed();
                        if worker_cancel.is_cancelled() {
                            // ACCESS_LOST while leaving is irrelevant.
                            let _ = captured.finish();
                            break;
                        }
                        // An early recovery attempt consumes no future ordinary slot.
                        (next, next_repeat) = advance_constant_fps_deadlines(
                            next,
                            next_repeat,
                            paced_at,
                            period,
                            repeat_period,
                            active_fps.as_u32(),
                            repeat_fps,
                            display_refresh_hz,
                            constant_fps,
                            need_keyframe,
                            is_repeat,
                        );
                        let pts_ms =
                            i64::try_from(paced_at.duration_since(clock).as_millis())
                                .map_err(io::Error::other)?;
                        let encode_started = Instant::now();
                        let had_keyframe_request = keyframe.swap(false, Ordering::AcqRel);
                        let force_random_access =
                            sequence == 0 || pending_reconfigure.is_some() || had_keyframe_request;
                        let active = encoder.as_mut().ok_or_else(|| io::Error::other("hardware encoder unavailable"))?;
                        let submitted = active.begin_encode(&captured, pts_ms, force_random_access);
                        // begin has copied the source; never retain the duplication lease while polling.
                        let released = captured.finish();
                        let result = released.and(submitted).and_then(|mut pending| {
                            loop {
                                if let Some(packets) = pending { return Ok(packets); }
                                if worker_cancel.is_cancelled() {
                                    return Ok(Vec::new());
                                }
                                if encode_started.elapsed() >= Duration::from_secs(2) {
                                    return Err(io::Error::new(io::ErrorKind::TimedOut, "GPU staging timed out"));
                                }
                                if !cursor.flush(&controls_tx) {
                                    return Err(io::ErrorKind::BrokenPipe.into());
                                }
                                pacer.wait(Duration::from_millis(1));
                                pending = active.poll_encode()?;
                            }
                        });
                        let packets = match result {
                            Ok(packets) => {
                                transition_streak = 0;
                                packets
                            }
                            Err(error) if is_recoverable_encoder_error(&error, &desktop_policy)
                                || desktop_policy.should_rebind_for_error(error.kind(), None) => {
                                record_recoverable_rebind(error, &desktop_policy, &mut transition_streak, &mut lost_streak)?;
                                if had_keyframe_request { keyframe.store(true, Ordering::Release); }
                                display_lost = true;
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        let encode_us = micros(encode_started.elapsed());
                        let acquire_us = micros(acquire);
                        d_enc_max_us = d_enc_max_us.max(encode_us);
                        d_acq_max_us = d_acq_max_us.max(acquire_us);
                        if is_repeat {
                            d_rep += 1;
                        } else {
                            d_new += 1;
                        }
                        if let Some(captures) = &mut captures {
                            captures.record(CapturePoint {
                                sender_capture_us: (pts_ms as u64).saturating_mul(1000),
                                acquire_wait_us: micros(acquire),
                                encode_call_us: encode_us,
                                output_packets: packets.len(),
                            });
                        }
                        if packets.is_empty() {
                            if had_keyframe_request {
                                keyframe.store(true, Ordering::Release);
                            }
                            continue;
                        }
                        encode_latency.record(encode_us);
                        if let Some(report_us) = encode_latency.take_due(Instant::now()) {
                            match controls_tx.try_send(HostControlItem::Telemetry {
                                encode_us: report_us,
                            }) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
                            }
                        }
                        let mut repeat_hit_full = false;
                        let mut emitted_random_access = false;
                        for unit in map_encoded_video(encoder_codec, packets)?.frames {
                            if unit.random_access {
                                emitted_random_access = true;
                            }
                            let time = u64::try_from(unit.pts_ms).map_err(io::Error::other)?;
                            let frame = Frame {
                                sequence,
                                capture_us: time.saturating_mul(1000),
                                random_access: unit.random_access,
                                data: unit.data,
                            };
                            if worker_cancel.is_cancelled() {
                                return Ok(());
                            }
                            let queue_started = Instant::now();
                            let occupied_slots_before = frames.max_capacity() - frames.capacity();
                            let encoded_bytes = frame.data.len();
                            let sender_capture_us = frame.capture_us;
                            let (enqueued, closed) =
                                if let Some(reconf) = pending_reconfigure.take() {
                                    if !frame.random_access {
                                        pending_reconfigure = Some(reconf);
                                        continue;
                                    }
                                    d_enc += 1;
                                    d_bytes += encoded_bytes as u64;
                                    d_idr += 1;
                                    d_idr_bytes += encoded_bytes as u64;
                                    let on_epoch_switch = reconf.target.map(
                                        |(generation, rect)| {
                                            let monitor = worker_monitor.clone();
                                            Box::new(move || {
                                                monitor.commit(generation, rect);
                                            })
                                                as Box<dyn FnOnce() + Send + Sync>
                                        },
                                    );
                                    let mut pending_item = Ok(HostStreamItem::Reconfigured {
                                        capture: reconf.capture,
                                        topology: reconf.topology,
                                        first_frame: frame,
                                        on_epoch_switch,
                                    });
                                    let mut sent = false;
                                    let mut channel_closed = false;
                                    while !worker_cancel.is_cancelled() {
                                        match frames.try_send(pending_item) {
                                            Ok(()) => {
                                                sent = true;
                                                break;
                                            }
                                            Err(mpsc::error::TrySendError::Full(item)) => {
                                                pending_item = item;
                                                // Let the media loop drain without spamming repeated
                                                // backlog resets during reconfigure handoff.
                                                pacer.wait(Duration::from_millis(2));
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                channel_closed = true;
                                                break;
                                            }
                                        }
                                    }
                                    (sent, channel_closed)
                                } else {
                                    d_enc += 1;
                                    d_bytes += encoded_bytes as u64;
                                    if frame.random_access {
                                        d_idr += 1;
                                        d_idr_bytes += encoded_bytes as u64;
                                    } else if is_repeat {
                                        d_rep_bytes += encoded_bytes as u64;
                                    } else {
                                        d_new_bytes += encoded_bytes as u64;
                                    }
                                    let frame_idr = frame.random_access;
                                    match frames.try_send(Ok(HostStreamItem::Frame(frame))) {
                                        Ok(()) => (true, false),
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            d_full += 1;
                                            if super::diag_log::enabled() {
                                                super::diag_log::emit(
                                                    "host-capture",
                                                    &format!(
                                                        "\"event\":\"handoff_full\",\"seq\":{},\"rep\":{},\"idr\":{},\"bytes\":{}",
                                                        sequence, is_repeat, frame_idr, encoded_bytes
                                                    ),
                                                );
                                            }
                                            // Non-blocking handoff: never stall desktop capture.
                                            // Always re-arm keyframe so a dropped IDR (after
                                            // `keyframe.swap(false)`) cannot leave the media loop's
                                            // `awaiting_idr` gate permanently starved.
                                            keyframe.store(true, Ordering::Release);
                                            backlog.signal();
                                            rate_ctrl.on_backlog_reset(Instant::now());
                                            if is_repeat {
                                                repeat_hit_full = true;
                                                d_rep_full += 1;
                                            }
                                            (false, false)
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => (false, true),
                                    }
                                };
                            if let Some(queue) = &mut queue {
                                queue.record(QueuePoint {
                                    video_sequence: sequence,
                                    sender_capture_us,
                                    encoded_bytes,
                                    occupied_slots_before,
                                    enqueue_wait_us: micros(queue_started.elapsed()),
                                    enqueued,
                                });
                            }
                            if closed {
                                return Ok(());
                            }
                            if enqueued {
                                rc_window_bytes =
                                    rc_window_bytes.saturating_add(encoded_bytes as u64);
                                if force_random_access && emitted_random_access {
                                    let emitted_at = Instant::now();
                                    next = emitted_at + period;
                                    next_repeat = emitted_at + repeat_period;
                                }
                                initial_frame.mark_emitted();
                            }
                            sequence = sequence.checked_add(1).ok_or_else(|| {
                                io::Error::other("desktop frame sequence exhausted")
                            })?;
                        }
                        if had_keyframe_request && !emitted_random_access {
                            keyframe.store(true, Ordering::Release);
                        }
                        if repeat_hit_full && !worker_cancel.is_cancelled() {
                            // Back off one frame period when a cached repeat hit a full
                            // video queue during IDR recovery so a static desktop never
                            // spins at hundreds of Hz while the media loop drains.
                            pacer.wait(period);
                            let backed_off = Instant::now();
                            next = backed_off + period;
                            next_repeat = backed_off + repeat_period;
                        }
                    }
                    Ok::<_, io::Error>(())
                })();
                // Release physical capture, encoder, wake guard, and desktop binder before evidence I/O.
                drop(encoder);
                drop(desktop);
                displays.restore();
                drop(display_wake);
                drop(desktop_binder);
                drop(scan_tx);
                let _ = scanner.join();
                if let (Some(directory), Some(captures), Some(queue)) = (evidence, captures, queue)
                {
                    let capture_written = captures.write(&directory.join("captured.json"));
                    let queue_written = queue.write_attempt(&directory.join("queued.json"), VIDEO_HANDOFF_CAPACITY);
                    return run.and(capture_written).and(queue_written);
                }
                run
            });
        })?;
    Ok(SpawnedCapturePipeline {
        ready,
        frames: source,
        controls: controls_rx,
        active_monitor,
        worker_done,
    })
}

impl<F, E> DesktopStreamHost for WindowsCaptureHost<F>
where
    F: Fn(&DesktopCapture, EncoderParameters) -> io::Result<E> + Clone + Send + Sync + 'static,
    E: WindowsVideoEncoder + 'static,
{
    fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
        if let Some(dispatcher) = &self.sas_dispatcher {
            dispatcher.send_ctrl_alt_del()
        } else {
            StandaloneSasDispatcher.send_ctrl_alt_del()
        }
    }

    fn serve(
        &self,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let mut session = session;
            let desktop_policy = self.desktop_policy;
            let candidates = session.offer().initial_profiles().collect();
            let (
                topology,
                capture,
                mut worker_done_rx,
                source,
                controls_rx,
                active_monitor,
                cancel,
                _stop_on_drop,
            ) = {
                let initial_settings = session.initial_settings();
                let open = self.open_encoder.clone();
                let evidence = self
                    .evidence
                    .as_ref()
                    .map(|(root, next)| {
                        attempt_directory(root, next.fetch_add(1, Ordering::Relaxed))
                    })
                    .transpose()?;
                let cancel = session.cancellation().child_token();
                let stop_on_drop = cancel.clone().drop_guard();
                let SpawnedCapturePipeline {
                    ready,
                    frames: source,
                    controls: controls_rx,
                    active_monitor,
                    worker_done,
                } = spawn_offered_pipeline(
                    open,
                    self.open_local.clone(),
                    candidates,
                    CapturePipelineInputs {
                        initial_settings,
                        evidence,
                        display_restore: self.display_restore.clone(),
                        desktop_policy,
                        cancel: cancel.clone(),
                        keyframe: session.keyframe_request(),
                        backlog: session.backlog_signal(),
                        media_backlog_resets: session.media_backlog_resets(),
                        settings_rx: session.settings_updates(),
                        telemetry: CaptureTelemetry::Direct(session.telemetry()),
                        session_lease: Some(session.lease.clone()),
                    },
                )?;
                match await_capture_ready(&cancel, ready, worker_done).await {
                    Ok(((topology, capture, profile), done)) => {
                        session.select_profile(|p| p == profile)?;
                        (
                            topology,
                            capture,
                            done,
                            source,
                            controls_rx,
                            active_monitor,
                            cancel,
                            stop_on_drop,
                        )
                    }
                    Err(e) => return Err(e),
                }
            };
            session.set_input_capabilities(super::InputCapabilities::WINDOWS);
            if self.audio_backend.is_some() {
                session.set_audio_capture(windows_audio_host::CAPTURE_KIND);
            }
            session.set_displays(topology);
            // Never block video/input startup waiting for WASAPI initialization:
            // publish provisional audio state immediately and let the dedicated
            // MTA audio worker push `HostControl::AudioState` once ready.
            session.set_initial_audio_state(super::AudioHostState::Unavailable, false);
            let audio_worker = self.audio_backend.clone().map(|audio_backend| {
                let audio_dir = self
                    .display_restore
                    .clone()
                    .unwrap_or_else(std::env::temp_dir);
                let audio_sender = session.audio_sender();
                windows_audio_host::start_host_audio(
                    audio_backend,
                    audio_dir,
                    self.host_mute_rx.clone(),
                    self.audio_exclude_pid_rx.clone(),
                    audio_sender,
                    cancel.clone(),
                )
            });
            let mut input =
                super::windows_control::start_direct(active_monitor, desktop_policy, &session)?;
            let mut input_done = input.completion();
            let mut input_exit = None;
            let session_cancel = session.cancellation();
            let mut worker_exit = None;
            let result = tokio::select! {
                biased;
                finished = &mut input_done => {
                    input_exit = Some(finished);
                    Ok(())
                }
                worker = &mut worker_done_rx => {
                    worker_exit = Some(worker);
                    if session_cancel.is_cancelled() {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "desktop capture worker exited unexpectedly",
                        ))
                    }
                }
                result = session.serve_capture(
                    capture,
                    source,
                    Some(controls_rx),
                    |event| {
                        if let super::ViewerEvent::Key { usage, .. } = &event
                            && !crate::windows_desktop_input::keymap::supports_stream_key(*usage)
                        {
                            return Ok(());
                        }
                        input.enqueue(event)
                    },
                ) => result,
            };
            cancel.cancel();
            if let Some(audio_worker) = audio_worker.as_ref() {
                audio_worker.cancel_now();
            }
            // Release host input FIRST so stuck keys/buttons never wait on WASAPI
            // teardown, then join the audio thread off the async executor while
            // keeping the host session lease alive until speaker mute restores.
            input.stop();
            let released = match input_exit {
                Some(result) => result,
                None => input_done.await,
            }
            .map_err(io::Error::other)?;
            if let Some(audio_worker) = audio_worker {
                audio_worker.stop_async().await;
            }
            let worker = match worker_exit {
                Some(result) => {
                    result.map_err(|_| io::Error::other("desktop capture thread panicked"))?
                }
                None => wait_for_capture_retirement(worker_done_rx).await,
            };
            worker.and(result).and(released)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_windows_media::{
        AdapterInfo, DeviceLostError, VENDOR_AMD, VENDOR_INTEL, VENDOR_NVIDIA,
    };

    #[test]
    fn recovery_does_not_bank_ordinary_capture_periods() {
        let start = Instant::now();
        let period = Duration::from_secs_f64(1.0 / 30.0);
        let mut next = start + period;
        for n in 1..=12 {
            let acquired = start + period * n / 4;
            next = capture_deadline(next, acquired, period, true, false, false);
            assert!(next <= acquired + period);
        }
        let admitted = start + period * 3;
        assert!(
            capture_deadline(next, admitted, period, false, false, false) <= admitted + period
        );
    }

    #[test]
    fn constant_fps_120_on_60hz_stays_locked_at_120_without_early_repeat_drift() {
        let start = Instant::now();
        let period = Duration::from_secs_f64(1.0 / 120.0);
        let vblank_period = Duration::from_secs_f64(1.0 / 60.0);
        assert!(should_rebase_constant_fps(120, 60));
        assert!(should_rebase_constant_fps(60, 60));
        assert!(!should_rebase_constant_fps(120, 144));

        // Repeat frame paced slightly before/at `next` must NOT pull `next` early.
        let slot = start + period;
        let early_sample = slot - Duration::from_micros(800);
        assert_eq!(
            capture_deadline(slot, early_sample, period, false, false, true),
            slot + period
        );
        // Late repeat past `previous + period` rebases to `paced_at + period`.
        let late_sample = slot + period + Duration::from_millis(2);
        assert_eq!(
            capture_deadline(slot, late_sample, period, false, false, true),
            late_sample + period
        );

        // Two-sided VBlank slack: mid-VBlank slot (+8.33ms) gets NO slack,
        // VBlank-aligned slot (+16.67ms) gets vblank.max(next) + CONSTANT_FPS_VBLANK_SLACK.
        let vblank = start;
        let expected_vblank = vblank + vblank_period;
        let mid_slot = vblank + period;
        assert_eq!(
            constant_fps_repeat_deadline(mid_slot, Some(vblank), 120, 60),
            mid_slot
        );
        assert_eq!(
            constant_fps_repeat_deadline(expected_vblank, Some(vblank), 120, 60),
            expected_vblank + CONSTANT_FPS_VBLANK_SLACK
        );
        // Slightly early VBlank-aligned slot (-1.5ms before VBlank) still gets full +2ms
        // margin past expected VBlank (`vblank.max(next) + slack`).
        let early_aligned = expected_vblank - Duration::from_micros(1_500);
        assert_eq!(
            constant_fps_repeat_deadline(early_aligned, Some(vblank), 120, 60),
            expected_vblank + CONSTANT_FPS_VBLANK_SLACK
        );
        // 60Hz -> 60fps static screen (past vblank + slack, or no fresh VBlank) exits slack immediately.
        assert_eq!(
            constant_fps_repeat_deadline(expected_vblank, None, 60, 60),
            expected_vblank
        );
        let static_slot = expected_vblank + CONSTANT_FPS_VBLANK_SLACK + Duration::from_micros(100);
        assert_eq!(
            constant_fps_repeat_deadline(static_slot, Some(vblank), 60, 60),
            static_slot
        );
        assert_eq!(
            constant_fps_repeat_deadline(static_slot, Some(vblank), 120, 60),
            static_slot
        );

        // Multi-frame 1s pacing simulations:
        // (a) 60Hz active scroll @ 120fps with +0.5ms VBlank jitter -> 119..=121 fps.
        let mut t = start;
        let mut next = start + period;
        let mut last_vb = Some(start);
        let mut emitted = 0u32;
        for step in 0..120 {
            let is_vb_slot = step % 2 == 1;
            let dl = constant_fps_repeat_deadline(next, last_vb, 120, 60);
            if is_vb_slot {
                let vb_at = start + vblank_period * ((step / 2) + 1) + Duration::from_micros(500);
                assert!(dl >= vb_at, "VBlank slot must wait for jittered VBlank");
                last_vb = Some(vb_at);
                next = capture_deadline(next, vb_at, period, false, true, false);
                t = vb_at;
            } else {
                let paced = dl;
                next = capture_deadline(next, paced, period, false, false, true);
                t = paced;
            }
            emitted += 1;
        }
        let elapsed_s = t.duration_since(start).as_secs_f64();
        let fps = f64::from(emitted) / elapsed_s;
        assert!((118.0..=122.0).contains(&fps), "60Hz->120fps scroll drifted: {fps}");

        // (b) 120fps static screen (no new VBlanks) -> exact 120 fps.
        let mut next = start + period;
        let mut last = start;
        for _ in 0..120 {
            let dl = constant_fps_repeat_deadline(next, None, 120, 60);
            let paced = dl;
            next = capture_deadline(next, paced, period, false, false, true);
            last = paced;
        }
        let static_fps = 120.0 / last.duration_since(start).as_secs_f64();
        assert!((119.5..=120.5).contains(&static_fps), "static 120fps drifted: {static_fps}");

        // (c) Slow frame (12.5ms > 8.33ms period) recovers cleanly without banking extra bursts.
        let slow_at = start + Duration::from_micros(12_500);
        let after_slow = capture_deadline(start + period, slow_at, period, false, false, true);
        assert_eq!(after_slow, slow_at + period);

        // (d) 144Hz -> 120fps (non-multiple) never adds VBlank slack or rebases.
        assert!(!should_rebase_constant_fps(120, 144));
        assert_eq!(
            constant_fps_repeat_deadline(start + period, Some(start), 120, 144),
            start + period
        );
    }

    #[test]
    fn congestion_caps_redundant_constant_fps_repeats_to_physical_refresh() {
        let px_1080p = 1920u64 * 1080;
        let px_3k = 3072u64 * 1920;

        // 1920x1080 @ 60Hz panel: severe <= 4_000 kbps, super-refresh < 8_709 kbps.
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 50_000, px_1080p), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 18_000, px_1080p), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 6_000, px_1080p), 60);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 4_000, px_1080p), 15);
        assert_eq!(effective_constant_fps_repeat_rate(60, 60, 3_000, px_1080p), 15);
        assert_eq!(effective_constant_fps_repeat_rate(10, 60, 2_000, px_1080p), 10);

        // 3072x1920 @ 60Hz panel: severe <= 5_662 kbps, super-refresh < 24_772 kbps.
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 50_000, px_3k), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 18_000, px_3k), 60);
        assert_eq!(effective_constant_fps_repeat_rate(60, 60, 18_000, px_3k), 60);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 4_705, px_3k), 15);
        assert_eq!(effective_constant_fps_repeat_rate(60, 60, 4_705, px_3k), 15);
        assert_eq!(effective_constant_fps_repeat_rate(10, 60, 2_000, px_3k), 10);

        // Zero frame_pixels normalizes to 1920x1080 defaults.
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 18_000, 0), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 6_000, 0), 60);
        assert_eq!(effective_constant_fps_repeat_rate(120, 60, 4_000, 0), 15);

        // 144Hz 3K@120 caps severe_kbps base_fps at 60 (severe_kbps = 5_662, not 11_324):
        // an uncongested 10 Mbps preset stays at 120 (refresh >= active_fps), while <= 5_662 drops to 15.
        assert_eq!(effective_constant_fps_repeat_rate(120, 144, 10_000, px_3k), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 144, 5_663, px_3k), 120);
        assert_eq!(effective_constant_fps_repeat_rate(120, 144, 5_662, px_3k), 15);

        // Zero active_fps never returns 0 across all branches.
        assert_eq!(effective_constant_fps_repeat_rate(0, 60, 2_000, px_1080p), 1);
        assert_eq!(effective_constant_fps_repeat_rate(0, 60, 50_000, px_1080p), 1);
    }

    #[test]
    fn constant_fps_throttled_repeats_do_not_throttle_real_motion_under_down_stepping() {
        let start = Instant::now();

        // 1. 144Hz panel down-stepping to 60fps with severe repeat throttling (15fps):
        // real motion (!is_repeat) must keep `next` paced at 60fps (`16.67ms`), NEVER `66.67ms`,
        // while static repeats stay spaced by `66.67ms` (15fps).
        let period_60 = Duration::from_secs_f64(1.0 / 60.0);
        let repeat_15 = Duration::from_secs_f64(1.0 / 15.0);
        let mut next = start;
        let mut next_repeat = start;
        let mut t = start;
        for _ in 0..60 {
            let sleep_wait = next.saturating_duration_since(t);
            assert!(
                sleep_wait <= period_60 + Duration::from_micros(50),
                "down_stepping real motion slept {sleep_wait:?} > period {period_60:?}"
            );
            t = t.max(next);
            (next, next_repeat) = advance_constant_fps_deadlines(
                next,
                next_repeat,
                t,
                period_60,
                repeat_15,
                60,
                15,
                144,
                true,
                false,
                false,
            );
            assert_eq!(next_repeat, t + repeat_15);
            t += period_60;
        }
        let motion_fps = 60.0 / t.duration_since(start).as_secs_f64();
        assert!(
            (59.5..=60.5).contains(&motion_fps),
            "144Hz->60fps real motion throttled to {motion_fps} fps"
        );

        // Screen goes static after last real frame: repeats fire at exact 15fps (`repeat_15`).
        let static_start = next_repeat - repeat_15;
        let mut last_rep = static_start;
        for _ in 0..15 {
            let base = constant_fps_repeat_base(next, next_repeat, 60, 15);
            let dl = constant_fps_repeat_deadline(base, Some(static_start), 15, 144);
            assert_eq!(dl, next_repeat);
            last_rep = dl;
            (next, next_repeat) = advance_constant_fps_deadlines(
                next,
                next_repeat,
                last_rep,
                period_60,
                repeat_15,
                60,
                15,
                144,
                true,
                false,
                true,
            );
        }
        let static_fps = 15.0 / last_rep.duration_since(static_start).as_secs_f64();
        assert!(
            (14.8..=15.2).contains(&static_fps),
            "static repeat rate drifted to {static_fps} fps"
        );

        // 2. 60Hz panel down-stepping to 30fps with 15fps static repeat throttling:
        // real motion keeps `next` at 30fps (`33.33ms`), not `66.67ms`.
        let period_30 = Duration::from_secs_f64(1.0 / 30.0);
        let (next_30, repeat_30) = advance_constant_fps_deadlines(
            start,
            start,
            start,
            period_30,
            repeat_15,
            30,
            15,
            60,
            true,
            false,
            false,
        );
        assert_eq!(next_30, start + period_30);
        assert_eq!(repeat_30, start + repeat_15);
    }

    #[test]
    fn seamless_bitrate_idr_guards_codec_fps_size_rotation_encoder_and_pending() {
        let capture = VerifiedCapture::new(
            Codec::Hevc,
            3072,
            1920,
            Some(TargetFps::Fps120),
            Some("hevc_amf".into()),
        )
        .unwrap();
        assert!(can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R0,
            "hevc_amf",
            "hevc_amf",
            false,
        ));
        // Any structural/codec/encoder/pending mismatch must require full EpochReset.
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Av1,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R0,
            "av1_amf",
            "av1_amf",
            false,
        ));
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps60,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R0,
            "hevc_amf",
            "hevc_amf",
            false,
        ));
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (1920, 1080),
            &capture,
            super::wire::Rotation::R0,
            "hevc_amf",
            "hevc_amf",
            false,
        ));
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R90,
            "hevc_amf",
            "hevc_amf",
            false,
        ));
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R0,
            "hevc_amf",
            "hevc_nvenc",
            false,
        ));
        assert!(!can_use_seamless_bitrate_idr(
            Codec::Hevc,
            TargetFps::Fps120,
            TargetFps::Fps120,
            (3072, 1920),
            &capture,
            super::wire::Rotation::R0,
            "hevc_amf",
            "hevc_amf",
            true,
        ));
    }

    #[test]
    fn only_matching_physical_hardware_sessions_can_publish_capture() {
        for (vendor_id, names) in [
            (VENDOR_AMD, ["h264_amf", "hevc_amf", "av1_amf"]),
            (VENDOR_NVIDIA, ["h264_nvenc", "hevc_nvenc", "av1_nvenc"]),
            (VENDOR_INTEL, ["h264_qsv", "hevc_qsv", "av1_qsv"]),
        ] {
            for (codec, name) in [Codec::H264, Codec::Hevc, Codec::Av1]
                .into_iter()
                .zip(names)
            {
                let mut info = HardwareSessionInfo {
                    codec: media_codec(codec),
                    implementation: name.into(),
                    adapter: AdapterInfo {
                        name: "GPU".into(),
                        luid: 1,
                        vendor_id,
                        device_id: 1,
                    },
                    ffmpeg_version: String::new(),
                    hardware_frame_format: if vendor_id == VENDOR_INTEL {
                        "qsv/nv12".into()
                    } else {
                        "d3d11/nv12".into()
                    },
                    visible_width: 1920,
                    visible_height: 1080,
                    coded_width: 1920,
                    coded_height: 1088,
                    alignment: String::new(),
                };
                let verify = |info: &HardwareSessionInfo| {
                    qualify_capture(codec, 1920, 1080, TargetFps::Fps60, info)
                };
                let (capture, in_place) = verify(&info).unwrap();
                assert_eq!(capture.encoder_name.as_deref(), Some(name));
                assert_eq!(capture.fps, Some(TargetFps::Fps60));
                assert_eq!(in_place, vendor_id != VENDOR_AMD);
                info.adapter.luid = 0;
                assert!(verify(&info).is_err());
                info.adapter.luid = 1;
                info.visible_height = 720;
                assert!(verify(&info).is_err());
                info.visible_height = 1080;
                let surface = info.hardware_frame_format.clone();
                for wrong in ["yuv420p", "d3d11/nv12", "qsv/nv12"] {
                    if wrong != surface {
                        info.hardware_frame_format = wrong.into();
                        assert!(verify(&info).is_err());
                    }
                }
                info.hardware_frame_format = surface;
                for rejected in [
                    "libx264",
                    "libx265",
                    "libaom-av1",
                    "libsvtav1",
                    "libopenh264",
                ] {
                    info.implementation = rejected.into();
                    assert!(verify(&info).is_err());
                }
                info.implementation = names[if codec == Codec::H264 { 1 } else { 0 }].into();
                assert!(verify(&info).is_err());
            }
        }
    }

    #[test]
    fn validate_monitor_bounds_rejects_zero_and_overflow_geometry() {
        assert!(validate_monitor_bounds((0, 0), 1920, 1080).is_ok());
        assert!(validate_monitor_bounds((-1920, 0), 1920, 1080).is_ok());
        assert_eq!(
            validate_monitor_bounds((0, 0), 0, 1080).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            validate_monitor_bounds((i32::MAX, 0), 1920, 1080)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn recoverable_encoder_error_recognizes_device_lost_and_policy_rebind() {
        let user_policy = DesktopSwitchPolicy::standalone();
        let service_policy = DesktopSwitchPolicy::service_agent();

        let device_lost = io::Error::other(DeviceLostError("DXGI_ERROR_DEVICE_REMOVED".into()));
        assert!(is_recoverable_encoder_error(&device_lost, &user_policy));
        assert!(is_recoverable_encoder_error(&device_lost, &service_policy));

        let reset = io::Error::new(io::ErrorKind::ConnectionReset, "access lost");
        assert!(is_recoverable_encoder_error(&reset, &user_policy));

        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "secure desktop");
        assert!(!is_recoverable_encoder_error(&denied, &user_policy));
        assert!(is_recoverable_encoder_error(&denied, &service_policy));

        let unsupported = io::Error::new(io::ErrorKind::Unsupported, "no codec");
        assert!(!is_recoverable_encoder_error(&unsupported, &user_policy));
        assert!(!is_recoverable_encoder_error(&unsupported, &service_policy));
    }

    #[test]
    fn record_recoverable_rebind_bounds_user_session_attempts() {
        let user_policy = DesktopSwitchPolicy::standalone();
        let mut transition = 0;
        let mut lost = 0;
        for _ in 0..DISPLAY_OPEN_ATTEMPTS {
            record_recoverable_rebind(
                io::Error::new(io::ErrorKind::ConnectionReset, "lost"),
                &user_policy,
                &mut transition,
                &mut lost,
            )
            .expect("within attempt limit");
        }
        assert_eq!(lost, DISPLAY_OPEN_ATTEMPTS);
        assert!(
            record_recoverable_rebind(
                io::Error::new(io::ErrorKind::ConnectionReset, "lost"),
                &user_policy,
                &mut transition,
                &mut lost,
            )
            .is_err()
        );
    }

    #[test]
    fn encode_latency_tracker_ewma_and_500ms_throttle() {
        let mut tracker = EncodeLatencyTracker::new();
        let t0 = Instant::now();
        assert_eq!(tracker.take_due(t0), None);

        // First sample seeds EWMA directly and is immediately eligible for reporting.
        assert_eq!(tracker.record(4_000), 4_000);
        assert_eq!(tracker.take_due(t0), Some(4_000));
        // Without a fresh sample, subsequent ticks must not emit duplicates.
        assert_eq!(tracker.take_due(t0 + Duration::from_secs(1)), None);

        // 1/8 EWMA update: (4000 * 7 + 12000) / 8 = 5000.
        assert_eq!(tracker.record(12_000), 5_000);
        assert_eq!(tracker.take_due(t0 + Duration::from_millis(499)), None);

        // Next update: (5000 * 7 + 13000) / 8 = 6000; eligible once 500 ms elapsed.
        assert_eq!(tracker.record(13_000), 6_000);
        assert_eq!(
            tracker.take_due(t0 + Duration::from_millis(500)),
            Some(6_000)
        );
        assert_eq!(tracker.take_due(t0 + Duration::from_millis(500)), None);

        // Reset clears both EWMA history and throttle window.
        tracker.reset();
        assert_eq!(tracker.take_due(t0 + Duration::from_millis(510)), None);
        assert_eq!(tracker.record(2_400), 2_400);
        assert_eq!(
            tracker.take_due(t0 + Duration::from_millis(510)),
            Some(2_400)
        );
    }

    struct StubProbeEncoder {
        info: HardwareSessionInfo,
        active_sessions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for StubProbeEncoder {
        fn drop(&mut self) {
            self.active_sessions.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl WindowsVideoEncoder for StubProbeEncoder {
        fn hardware_session(&self) -> &HardwareSessionInfo {
            &self.info
        }

        fn encode(
            &mut self,
            _frame: &CapturedFrame<'_>,
            _pts_ms: i64,
            _force_random_access: bool,
        ) -> io::Result<Vec<BackendPacket>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn probe_supported_codecs_probes_serially_and_respects_cacheability() {
        let policy = DesktopSwitchPolicy::standalone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_concurrent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let luid_cacheable = 0x5011_i64;

        let probed = probe_supported_codecs_with(
            luid_cacheable,
            &|params| {
                // Probe baseline must be 1280x720@30 (64-px width, 16-px height aligned).
                assert_eq!((params.width, params.height), (1280, 720));
                assert_eq!(params.width % 64, 0);
                assert_eq!(params.height % 16, 0);
                assert_eq!(params.fps, 30);
                open_count.fetch_add(1, Ordering::SeqCst);
                let prev = active.fetch_add(1, Ordering::SeqCst);
                let current = prev + 1;
                max_concurrent.fetch_max(current, Ordering::SeqCst);
                if current > 1 {
                    active.fetch_sub(1, Ordering::SeqCst);
                    return Err(io::Error::other("concurrent encoder session limit"));
                }
                let implementation = match params.codec {
                    miocube_windows_media::Codec::Av1 => {
                        active.fetch_sub(1, Ordering::SeqCst);
                        return Err(io::Error::new(io::ErrorKind::Unsupported, "no AV1"));
                    }
                    miocube_windows_media::Codec::Hevc => "hevc_nvenc",
                    miocube_windows_media::Codec::H264 => "h264_nvenc",
                };
                Ok(StubProbeEncoder {
                    info: HardwareSessionInfo {
                        codec: params.codec,
                        implementation: implementation.into(),
                        adapter: AdapterInfo {
                            name: "Mock GPU".into(),
                            luid: luid_cacheable,
                            vendor_id: VENDOR_NVIDIA,
                            device_id: 1,
                        },
                        ffmpeg_version: String::new(),
                        hardware_frame_format: "d3d11/nv12".into(),
                        visible_width: params.width,
                        visible_height: params.height,
                        coded_width: params.width,
                        coded_height: params.height,
                        alignment: String::new(),
                    },
                    active_sessions: active.clone(),
                })
            },
            &policy,
            &cancel,
        );
        assert_eq!(probed, vec![Codec::Hevc, Codec::H264]);
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(open_count.load(Ordering::SeqCst), 3);

        // Second call hits cache without opening any encoder.
        let cached = probe_supported_codecs_with(
            luid_cacheable,
            &|_params| -> io::Result<StubProbeEncoder> {
                panic!("cached LUID must not re-open encoders");
            },
            &policy,
            &cancel,
        );
        assert_eq!(cached, vec![Codec::Hevc, Codec::H264]);

        // Transient non-Unsupported failure must NOT be negative-cached.
        let luid_transient = 0x5012_i64;
        let transient_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = probe_supported_codecs_with(
            luid_transient,
            &|_params| -> io::Result<StubProbeEncoder> {
                transient_calls.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::other("transient session limit"))
            },
            &policy,
            &cancel,
        );
        assert!(first.is_empty());
        assert_eq!(transient_calls.load(Ordering::SeqCst), 3);

        let second = probe_supported_codecs_with(
            luid_transient,
            &|_params| -> io::Result<StubProbeEncoder> {
                transient_calls.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::other("still transient"))
            },
            &policy,
            &cancel,
        );
        assert!(second.is_empty());
        assert_eq!(transient_calls.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn probe_supported_codecs_uses_1280x720_aligned_for_amd_av1_amf() {
        let policy = DesktopSwitchPolicy::standalone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let luid_amd = 0x5013_i64;

        let probed = probe_supported_codecs_with(
            luid_amd,
            &|params| {
                assert_eq!((params.width, params.height), (1280, 720));
                assert_eq!(params.width % 64, 0);
                assert_eq!(params.height % 16, 0);
                // Mirror ffmpeg_bridge.c: AMD av1_amf rejects non-1080p heights not aligned to 16.
                if params.codec == miocube_windows_media::Codec::Av1
                    && params.height != 1080
                    && params.height % 16 != 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "av1_amf requires 16-px height alignment",
                    ));
                }
                active.fetch_add(1, Ordering::SeqCst);
                let implementation = match params.codec {
                    miocube_windows_media::Codec::Av1 => "av1_amf",
                    miocube_windows_media::Codec::Hevc => "hevc_amf",
                    miocube_windows_media::Codec::H264 => "h264_amf",
                };
                Ok(StubProbeEncoder {
                    info: HardwareSessionInfo {
                        codec: params.codec,
                        implementation: implementation.into(),
                        adapter: AdapterInfo {
                            name: "AMD Radeon 780M".into(),
                            luid: luid_amd,
                            vendor_id: VENDOR_AMD,
                            device_id: 1,
                        },
                        ffmpeg_version: String::new(),
                        hardware_frame_format: "d3d11/nv12".into(),
                        visible_width: params.width,
                        visible_height: params.height,
                        coded_width: params.width,
                        coded_height: params.height,
                        alignment: String::new(),
                    },
                    active_sessions: active.clone(),
                })
            },
            &policy,
            &cancel,
        );
        assert_eq!(probed, vec![Codec::Av1, Codec::Hevc, Codec::H264]);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reconfigure_helper_handles_session_limit_and_rolls_back_on_unsupported() {
        let policy = DesktopSwitchPolicy::standalone();
        let dummy_params = EncoderParameters {
            codec: miocube_windows_media::Codec::Hevc,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10_000,
            vbv_buffer_bits: 1_000_000,
            gop: 0,
            min_qp: 0,
        };
        let dummy_capture = VerifiedCapture::from_agent(
            Codec::Hevc,
            1920,
            1080,
            "mock".into(),
        )
        .unwrap()
        .with_supported_codecs(vec![Codec::Hevc, Codec::H264]);

        // 1. Single-slot GPU: hot open fails while active is held, succeeds once dropped.
        let mut active = Some(1u32);
        let attempts = std::cell::Cell::new(0usize);
        let replaced = reopen_encoder_with_rollback(
            &mut active,
            || {
                let n = attempts.get() + 1;
                attempts.set(n);
                if n == 1 {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "concurrent session limit",
                    ))
                } else {
                    Ok((2u32, dummy_params.clone(), dummy_capture.clone(), true))
                }
            },
            || unreachable!("should succeed after releasing active encoder"),
            &policy,
        );
        assert!(matches!(replaced, ReconfigureOutcome::Replaced { encoder: 2, .. }));
        assert_eq!(attempts.get(), 2);

        // 2. Truly unsupported codec: releases active, retries, fails, and restores old encoder.
        let mut active = Some(10u32);
        let unsupported = reopen_encoder_with_rollback(
            &mut active,
            || Err(io::Error::new(io::ErrorKind::Unsupported, "AV1 unsupported")),
            || Ok((11u32, dummy_params.clone(), dummy_capture.clone(), true)),
            &policy,
        );
        assert!(matches!(unsupported, ReconfigureOutcome::KeptExisting(_)));
        assert_eq!(active, Some(11u32));

        // 3. Recoverable device-lost error propagates immediately.
        let mut active = Some(20u32);
        let recoverable = reopen_encoder_with_rollback(
            &mut active,
            || Err(io::Error::other(DeviceLostError("DXGI_ERROR_DEVICE_REMOVED".into()))),
            || unreachable!("recoverable error must not roll back locally"),
            &policy,
        );
        assert!(matches!(recoverable, ReconfigureOutcome::Recoverable(_)));
        assert_eq!(active, Some(20u32));
    }

    #[test]
    fn display_host_without_controller_reports_honest_notice_for_mode_requests() {
        let mut host = DisplayHost::new(None);
        let mut settings = StreamSettings::with_codec(Codec::H264);

        settings.host_display_mode = HostDisplayMode::KeepHost;
        assert!(!host.apply_mode(r"\\.\DISPLAY1", &settings));
        assert_eq!(host.notice, None);

        settings.host_display_mode = HostDisplayMode::UseClient;
        assert!(!host.apply_mode(r"\\.\DISPLAY1", &settings));
        assert!(
            host.notice
                .as_deref()
                .is_some_and(|n| n.contains("保持主机分辨率"))
        );

        for mode in [
            HostDisplayMode::P1440,
            HostDisplayMode::P1080,
            HostDisplayMode::P720,
        ] {
            settings.host_display_mode = mode;
            assert!(!host.apply_mode(r"\\.\DISPLAY1", &settings));
            let notice = host.notice.as_deref().expect("preset fallback notice");
            assert!(notice.contains(mode.label()), "{notice}");
            assert!(notice.contains("降级为编码缩放"), "{notice}");
        }

        let topology = host.set_notice(Some("编码器切换失败".to_owned()));
        assert_eq!(topology.mode_notice.as_deref(), Some("编码器切换失败"));
        assert_eq!(host.topology.mode_notice.as_deref(), Some("编码器切换失败"));
    }

    #[test]
    fn frame_rate_gate_allows_vblank_jitter_and_caps_over_rate_monitors() {
        let t0 = Instant::now();
        let period_60 = Duration::from_secs_f64(1.0 / 60.0);

        // 1. Steady 60Hz VBlank with natural +/-1ms jitter: every frame passes (>= 0.7x period).
        let mut gate = FrameRateGate::new();
        let mut t = t0;
        let deltas_ms = [0.0, 16.0, 17.3, 15.5, 16.8, 15.9, 17.1];
        for d in deltas_ms {
            t += Duration::from_secs_f64(d / 1000.0);
            assert!(gate.admit(t, period_60), "60Hz jitter {d}ms should admit");
        }

        // 2. 60Hz monitor with a spurious 3ms DWM double-update: skipped cleanly,
        // and the next real VBlank with negative jitter (16.0ms >= 0.92 * 16.67ms)
        // STILL passes without turning into a 33ms stall; after admit, threshold
        // returns to 0.7x.
        let mut gate_burst = FrameRateGate::new();
        assert!(gate_burst.admit(t0, period_60));
        assert!(!gate_burst.admit(t0 + Duration::from_millis(3), period_60));
        assert!(gate_burst.admit(t0 + Duration::from_millis(16), period_60));
        // Back to 0.7x threshold (~11.67ms): 12.0ms passes after clean admit.
        assert!(gate_burst.admit(t0 + Duration::from_millis(28), period_60));

        // 3. High-refresh 144Hz monitor (6.94ms VBlank) streaming at 60fps:
        // t=0 admit -> t=6.94 (< 0.7x) skip -> t=13.88 (< 0.92x hysteresis!) skip -> t=20.82 admit!
        let mut gate144 = FrameRateGate::new();
        let step_144 = Duration::from_secs_f64(1.0 / 144.0);
        assert!(gate144.admit(t0, period_60));
        assert!(!gate144.admit(t0 + step_144, period_60));
        assert!(!gate144.admit(t0 + step_144 * 2, period_60));
        assert!(gate144.admit(t0 + step_144 * 3, period_60));

        // Simulate 144 frames (1 second) on 144Hz monitor targeting 60fps:
        // admitted count is exact 48 (= 144/3), never overshooting 60fps.
        let mut gate_sim = FrameRateGate::new();
        let mut admitted = 0u32;
        for i in 0..144u32 {
            if gate_sim.admit(t0 + step_144 * i, period_60) {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 48);

        // 4. reset(), record_admitted(), and equal/zero delta edge cases.
        gate144.record_admitted(t0);
        assert!(!gate144.admit(t0, period_60)); // 0ms delta skipped
        gate144.reset();
        assert!(gate144.admit(t0, period_60)); // post-reset admits immediately
    }

    #[test]
    fn match_display_refresh_hz_handles_exact_fallback_and_headless() {
        use crate::desktop_input::Rect;

        let primary = Rect::new(0, 0, 2560, 1440);
        let secondary = Rect::new(2560, 0, 4480, 1080);
        let enumerated = vec![(primary, Some(120u16)), (secondary, Some(60u16))];

        // Exact match preserves requested monitor order.
        assert_eq!(
            match_display_refresh_hz_for_rects(&[secondary, primary], &enumerated),
            vec![Some(60), Some(120)]
        );
        // Size fallback handles shifted virtual desktop coordinates.
        let shifted = Rect::new(-1920, 0, 0, 1080);
        assert_eq!(
            match_display_refresh_hz_for_rects(&[primary, shifted], &enumerated),
            vec![Some(120), Some(60)]
        );
        // Headless / empty enumeration yields None per requested monitor.
        assert_eq!(
            match_display_refresh_hz_for_rects(&[primary, secondary], &[]),
            vec![None, None]
        );
    }
}

//! Windows WASAPI system audio loopback capture, shared-mode playback, and
//! default render endpoint mute primitives for MioCube desktop streaming.
//!
//! Cross-platform types, build-number checks, HRESULT classifiers, and RMS/dBFS
//! helpers are compiled and unit-tested on every target. All Win32 Core Audio
//! COM calls live under `#[cfg(windows)]`.

use std::io;

use serde::{Deserialize, Serialize};

use crate::audio_mute_store::AudioMuteError;

#[cfg(any(windows, test))]
fn remaining_render_wait(
    started: std::time::Instant,
    timeout: std::time::Duration,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    timeout
        .checked_sub(now.saturating_duration_since(started))
        .filter(|remaining| !remaining.is_zero())
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderStallAction {
    WaitMore,
    Rebind,
    Timeout,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug)]
struct RenderStallTracker {
    max_stall_waits: u32,
    max_rebinds: u32,
    stall_waits: u32,
    rebind_attempts: u32,
}

#[cfg(any(windows, test))]
impl RenderStallTracker {
    fn new(max_stall_waits: u32, max_rebinds: u32) -> Self {
        Self {
            max_stall_waits,
            max_rebinds,
            stall_waits: 0,
            rebind_attempts: 0,
        }
    }

    fn can_rebind(&self) -> bool {
        self.rebind_attempts < self.max_rebinds
    }

    fn record_rebind(&mut self) {
        self.rebind_attempts += 1;
        // A freshly bound endpoint gets a full stall budget.
        self.stall_waits = 0;
    }

    fn record_progress(&mut self) {
        self.stall_waits = 0;
    }

    fn record_no_progress(&mut self) -> RenderStallAction {
        self.stall_waits += 1;
        if self.stall_waits >= self.max_stall_waits {
            if self.can_rebind() {
                RenderStallAction::Rebind
            } else {
                RenderStallAction::Timeout
            }
        } else {
            RenderStallAction::WaitMore
        }
    }
}

/// Canonical MioCube desktop stream audio sample rate (matches Opus 48 kHz).
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Canonical stereo channel count (interleaved L, R).
pub const AUDIO_CHANNELS: u16 = 2;
/// Canonical sample bit depth (`WAVE_FORMAT_IEEE_FLOAT` 32-bit float).
pub const AUDIO_BITS_PER_SAMPLE: u16 = 32;
/// Minimum Windows OS build supporting `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`
/// (Windows Server 2022 / Windows 11 21H2+).
pub const AUDIO_PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;
/// `AUDCLNT_E_DEVICE_INVALIDATED` (`0x88890004`).
pub const AUDCLNT_E_DEVICE_INVALIDATED_HR: i32 = 0x8889_0004_u32 as i32;
/// `AUDCLNT_E_SERVICE_NOT_RUNNING` (`0x88890010`).
pub const AUDCLNT_E_SERVICE_NOT_RUNNING_HR: i32 = 0x8889_0010_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)` (`0x80070490`), returned by
/// `IMMDeviceEnumerator::GetDefaultAudioEndpoint` when no active endpoint exists
/// or `IMMDeviceEnumerator::GetDevice` when an endpoint ID is gone.
pub const E_NOTFOUND_HR: i32 = 0x8007_0490_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_DEVICE_NOT_CONNECTED)` (`0x8007048F`).
pub const ERROR_DEVICE_NOT_CONNECTED_HR: i32 = 0x8007_048F_u32 as i32;
/// Finite floor used by [`compute_rms_dbfs`] for digital silence so JSON
/// telemetry never emits `-Infinity` / `null`.
pub const SILENCE_DBFS_FLOOR: f32 = -120.0;

/// Active Windows loopback capture strategy.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCaptureMode {
    /// Windows Build 20348+ `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` excluding
    /// MioCube's own process tree, capturing upstream of endpoint master mute.
    ProcessLoopback,
    /// Legacy fallback on the default `eRender`/`eConsole` endpoint. Host
    /// master mute must be disabled in this mode to avoid capturing silence.
    EndpointLoopback,
}

/// Structured audio degradation reason surfaced to the session without
/// interrupting video streaming or input control.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDegradeReason {
    NoOutputDevice,
    InitFailed,
    LegacyOsNoHostMute,
    DeviceLost,
}

/// One captured WASAPI loopback audio packet in 48 kHz interleaved stereo f32.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedAudioPacket {
    /// Interleaved stereo 32-bit float PCM (`L0, R0, L1, R1, ...`).
    /// Zero-filled when `silent` is `true` without reading invalid WASAPI memory.
    pub pcm_f32: Vec<f32>,
    /// `true` when WASAPI flagged `AUDCLNT_BUFFERFLAGS_SILENT`.
    pub silent: bool,
    /// Monotonic time of the packet or idle observation, in microseconds
    /// since this capture opened. A replacement device starts a new clock.
    pub capture_us: u64,
}

impl CapturedAudioPacket {
    #[cfg(any(windows, test))]
    fn record_idle(&mut self, capture_us: u64) {
        self.pcm_f32.clear();
        // A timeout has no WASAPI buffer, not even a flagged silent one.
        self.silent = false;
        self.capture_us = capture_us;
    }

    #[cfg(any(windows, test))]
    fn fill(&mut self, sample_count: usize, bytes: Option<&[u8]>, capture_us: u64) {
        self.pcm_f32.clear();
        self.silent = bytes.is_none();
        self.capture_us = capture_us;
        if let Some(bytes) = bytes {
            self.pcm_f32.extend(
                bytes
                    .chunks_exact(4)
                    .map(|chunk| f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])),
            );
        } else {
            self.pcm_f32.resize(sample_count, 0.0);
        }
    }

    /// Number of stereo audio frames contained in this packet.
    pub fn frames(&self) -> usize {
        self.pcm_f32.len() / usize::from(AUDIO_CHANNELS)
    }
}

/// Structured diagnostic report emitted by `wasapi_audio_probe`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostAudioProbeReport {
    pub os_build: u32,
    pub device_id: Option<String>,
    pub capture_mode: AudioCaptureMode,
    pub initial_muted: bool,
    pub unmuted_rms: f32,
    pub unmuted_dbfs: f32,
    pub unmuted_packets: u64,
    pub muted_rms: f32,
    pub muted_dbfs: f32,
    pub muted_packets: u64,
    pub non_silent_muted_packets: u64,
    pub restored_muted: bool,
}

/// Errors produced by Windows WASAPI capture, playback, and endpoint mute calls.
#[derive(Debug, thiserror::Error)]
pub enum AudioWasapiError {
    #[error("未检测到可用的音频输出设备")]
    NoOutputDevice,
    #[error("音频设备已失效或重启 ({context}, HRESULT {hresult:#010x})")]
    DeviceInvalidated { context: String, hresult: u32 },
    #[error("WASAPI 调用失败 ({context}, HRESULT {hresult:#010x}): {message}")]
    Win32 {
        context: String,
        hresult: u32,
        message: String,
    },
    #[error("WASAPI 操作超时：{0}")]
    Timeout(String),
    #[error("WASAPI 音频参数无效：{0}")]
    InvalidInput(String),
}

impl AudioWasapiError {
    /// Returns `true` when the error indicates the WASAPI client is invalidated
    /// and should be torn down and reopened on the current default device.
    pub fn is_device_invalidated(&self) -> bool {
        matches!(self, Self::DeviceInvalidated { .. })
    }

    /// Maps this low-level error into the session-facing audio degrade reason.
    pub fn degrade_reason(&self) -> AudioDegradeReason {
        match self {
            Self::NoOutputDevice => AudioDegradeReason::NoOutputDevice,
            Self::DeviceInvalidated { .. } => AudioDegradeReason::DeviceLost,
            Self::Win32 { .. } | Self::Timeout(_) | Self::InvalidInput(_) => {
                AudioDegradeReason::InitFailed
            }
        }
    }
}

impl From<AudioWasapiError> for io::Error {
    fn from(error: AudioWasapiError) -> Self {
        let kind = match &error {
            AudioWasapiError::NoOutputDevice => io::ErrorKind::NotFound,
            AudioWasapiError::DeviceInvalidated { .. } => io::ErrorKind::ConnectionReset,
            AudioWasapiError::Timeout(_) => io::ErrorKind::TimedOut,
            AudioWasapiError::InvalidInput(_) => io::ErrorKind::InvalidInput,
            AudioWasapiError::Win32 { .. } => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    }
}

pub type AudioWasapiResult<T> = std::result::Result<T, AudioWasapiError>;

/// Returns `true` when the Windows OS build supports WASAPI Process Loopback
/// (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`, Build 20348+).
pub const fn supports_process_loopback(build_number: u32) -> bool {
    build_number >= AUDIO_PROCESS_LOOPBACK_MIN_BUILD
}

/// Resolve the target PID to exclude from WASAPI Process Loopback.
/// Falls back to `current_pid` when `explicit_pid` is `None` or `Some(0)`.
pub const fn resolve_exclude_pid(explicit_pid: Option<u32>, current_pid: u32) -> u32 {
    match explicit_pid {
        Some(pid) if pid != 0 => pid,
        _ => current_pid,
    }
}

/// Returns `true` when `hr` indicates the audio client is invalidated
/// (`AUDCLNT_E_DEVICE_INVALIDATED` or `AUDCLNT_E_SERVICE_NOT_RUNNING`).
pub const fn is_device_invalidated_hr(hr: i32) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED_HR || hr == AUDCLNT_E_SERVICE_NOT_RUNNING_HR
}

/// Returns `true` when `hr` is `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)` (`0x80070490`).
pub const fn is_no_output_device_hr(hr: i32) -> bool {
    hr == E_NOTFOUND_HR
}

/// Streaming accumulator for linear RMS amplitude and finite dBFS
/// (`>= SILENCE_DBFS_FLOOR`) across one or more interleaved float PCM buffers.
///
/// Empty inputs and digital silence yield `(0.0, SILENCE_DBFS_FLOOR)`.
/// Non-finite samples are ignored so a single corrupt sample cannot poison RMS.
#[derive(Clone, Debug, Default)]
pub struct RmsAccumulator {
    sum_sq: f64,
    sample_count: u64,
}

impl RmsAccumulator {
    pub const fn new() -> Self {
        Self {
            sum_sq: 0.0,
            sample_count: 0,
        }
    }

    pub fn push_samples(&mut self, pcm: &[f32]) {
        for &sample in pcm {
            if sample.is_finite() {
                let v = f64::from(sample);
                self.sum_sq += v * v;
                self.sample_count += 1;
            }
        }
    }

    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    pub fn finish(&self) -> (f32, f32) {
        if self.sample_count == 0 {
            return (0.0, SILENCE_DBFS_FLOOR);
        }
        let rms = (self.sum_sq / self.sample_count as f64).sqrt() as f32;
        let dbfs = if rms <= 1e-6_f32 {
            SILENCE_DBFS_FLOOR
        } else {
            (20.0_f32 * rms.log10()).max(SILENCE_DBFS_FLOOR)
        };
        (rms, dbfs)
    }
}

/// Computes linear RMS amplitude and finite dBFS (`>= SILENCE_DBFS_FLOOR`) for
/// an interleaved float PCM buffer.
///
/// Empty buffers and digital silence return `(0.0, SILENCE_DBFS_FLOOR)`.
/// Non-finite samples are ignored so a single corrupt sample cannot poison RMS.
pub fn compute_rms_dbfs(pcm: &[f32]) -> (f32, f32) {
    let mut acc = RmsAccumulator::new();
    acc.push_samples(pcm);
    acc.finish()
}

/// Maps a low-level [`AudioWasapiError`] from a default render device lookup
/// into [`AudioMuteError`].
pub(crate) fn map_default_device_mute_error(err: AudioWasapiError) -> AudioMuteError {
    match err {
        AudioWasapiError::NoOutputDevice => AudioMuteError::NoDefaultDevice,
        other => AudioMuteError::Query(other.to_string()),
    }
}

/// Maps a low-level [`AudioWasapiError`] from a per-endpoint mute query or
/// mutation into [`AudioMuteError`].
///
/// Distinguishes endpoint-gone errors (`NoOutputDevice` / `E_NOTFOUND` /
/// `ERROR_DEVICE_NOT_CONNECTED` / `AUDCLNT_E_DEVICE_INVALIDATED`) from
/// transient service failures (`AUDCLNT_E_SERVICE_NOT_RUNNING`) so a temporary
/// Windows Audio service restart does not discard a persisted restore record.
pub(crate) fn map_endpoint_mute_error(
    device_id: &str,
    is_apply: bool,
    err: AudioWasapiError,
) -> AudioMuteError {
    let is_device_gone = match &err {
        AudioWasapiError::NoOutputDevice => true,
        AudioWasapiError::DeviceInvalidated { hresult, .. } => {
            *hresult == (AUDCLNT_E_DEVICE_INVALIDATED_HR as u32)
        }
        AudioWasapiError::Win32 { hresult, .. } => {
            *hresult == (E_NOTFOUND_HR as u32) || *hresult == (ERROR_DEVICE_NOT_CONNECTED_HR as u32)
        }
        AudioWasapiError::Timeout(_) | AudioWasapiError::InvalidInput(_) => false,
    };
    if is_device_gone {
        return AudioMuteError::DeviceGone(device_id.to_owned());
    }
    if is_apply {
        AudioMuteError::Apply(err.to_string())
    } else {
        AudioMuteError::Query(err.to_string())
    }
}

/// Generates one interleaved stereo f32 sine-wave chunk with smooth edge fades.
pub fn generate_stereo_sine_chunk(
    start_frame: u64,
    total_frames: u64,
    chunk_frames: usize,
    sample_rate: u32,
    freq_hz: f32,
    amplitude: f32,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(chunk_frames * usize::from(AUDIO_CHANNELS));
    if chunk_frames == 0 || total_frames == 0 || sample_rate == 0 {
        return out;
    }
    let fade_frames = ((u64::from(sample_rate) * 5) / 1000).max(1);
    let omega = std::f64::consts::TAU * f64::from(freq_hz) / f64::from(sample_rate);
    for offset in 0..chunk_frames {
        let idx = start_frame.saturating_add(offset as u64);
        let mut envelope = 1.0_f64;
        if idx < fade_frames {
            envelope = (idx as f64) / (fade_frames as f64);
        }
        let remaining = total_frames.saturating_sub(idx);
        if remaining < fade_frames {
            envelope = envelope.min((remaining as f64) / (fade_frames as f64));
        }
        let sample = ((omega * (idx as f64)).sin() * f64::from(amplitude) * envelope) as f32;
        out.push(sample);
        out.push(sample);
    }
    out
}

#[cfg(windows)]
pub use win32::{
    WasapiAudioPlayer, WasapiLoopbackCapture, Win32MuteEndpoint, play_test_tone_blocking,
    windows_build_number,
};

#[cfg(windows)]
mod win32 {
    use std::{
        marker::PhantomData,
        mem::ManuallyDrop,
        rc::Rc,
        slice,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, ERROR_NOT_FOUND, HANDLE,
                PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
            },
            Media::{
                Audio::{
                    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    AUDIO_VOLUME_NOTIFICATION_DATA, AUDIOCLIENT_ACTIVATION_PARAMS,
                    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, DEVICE_STATE,
                    EDataFlow, ERole,
                    Endpoints::{
                        IAudioEndpointVolume, IAudioEndpointVolumeCallback,
                        IAudioEndpointVolumeCallback_Impl,
                    },
                    IActivateAudioInterfaceAsyncOperation,
                    IActivateAudioInterfaceCompletionHandler,
                    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
                    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
                    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eConsole, eRender,
                },
                Multimedia::WAVE_FORMAT_IEEE_FLOAT,
            },
            System::{
                Com::{
                    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                    CoTaskMemFree, CoUninitialize,
                    StructuredStorage::{
                        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                    },
                },
                LibraryLoader::{GetModuleHandleW, GetProcAddress},
                Threading::{CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject},
                Variant::VT_BLOB,
            },
        },
        core::{Error, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, implement, s, w},
    };

    use crate::audio_mute_store::{AudioMuteError, MuteEndpointBackend};

    use super::{
        AUDIO_BITS_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioCaptureMode,
        AudioWasapiError, AudioWasapiResult, CapturedAudioPacket, generate_stereo_sine_chunk,
        is_device_invalidated_hr, is_no_output_device_hr, map_default_device_mute_error,
        map_endpoint_mute_error, resolve_exclude_pid, supports_process_loopback,
    };

    const PROCESS_LOOPBACK_ACTIVATE_TIMEOUT: Duration = Duration::from_secs(3);
    /// 30 ms shared-mode WASAPI render buffer duration in 100-nanosecond units.
    const PLAYER_BUFFER_DURATION_HNS: i64 = 300_000;
    const PLAYER_EVENT_WAIT_TIMEOUT: Duration = Duration::from_millis(50);
    const PLAYER_MAX_STALL_WAITS: u32 = 20;
    const PLAYER_MAX_REBINDS_PER_WRITE: u32 = 3;
    const REGDB_E_CLASSNOTREG_HR: i32 = 0x8004_0154_u32 as i32;

    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    /// Queries the true Windows build number via `ntdll.dll!RtlGetVersion`,
    /// avoiding legacy `GetVersionExW` manifest version lies on Windows 10/11.
    pub fn windows_build_number() -> u32 {
        type RtlGetVersionFn = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;
        let Ok(ntdll) = (unsafe { GetModuleHandleW(w!("ntdll.dll")) }) else {
            return 0;
        };
        let Some(proc) = (unsafe { GetProcAddress(ntdll, s!("RtlGetVersion")) }) else {
            return 0;
        };
        // SAFETY: `RtlGetVersion` in `ntdll.dll` uses the `system` ABI and takes
        // a pointer to `RTL_OSVERSIONINFOW` (layout-identical to `RtlOsVersionInfoW`).
        let rtl_get_version: RtlGetVersionFn = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, RtlGetVersionFn>(proc)
        };
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        let status = unsafe { rtl_get_version(&mut info) };
        if status == 0 { info.dw_build_number } else { 0 }
    }

    /// Scoped COM MTA initializer (`CoInitializeEx(COINIT_MULTITHREADED)`).
    ///
    /// Always keep this as the LAST field of any struct holding COM interfaces
    /// so every interface is released before `CoUninitialize()` runs.
    struct ComMtaGuard {
        should_uninit: bool,
        is_mta: bool,
        _not_send: PhantomData<Rc<()>>,
    }

    impl ComMtaGuard {
        fn init() -> AudioWasapiResult<Self> {
            // SAFETY: Standard per-thread COM MTA initialization.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                    is_mta: true,
                    _not_send: PhantomData,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                // Thread already initialized COM in STA; do not pair with CoUninitialize.
                Ok(Self {
                    should_uninit: false,
                    is_mta: false,
                    _not_send: PhantomData,
                })
            } else {
                Err(map_hresult("CoInitializeEx(COINIT_MULTITHREADED)", hr))
            }
        }

        fn is_mta(&self) -> bool {
            self.is_mta
        }
    }

    impl Drop for ComMtaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Balanced with `CoInitializeEx` on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// RAII Win32 Event handle safe to share with agile COM callbacks via `Arc`.
    struct OwnedEvent {
        handle: HANDLE,
    }

    // SAFETY: Win32 Event `HANDLE`s (`SetEvent`/`WaitForSingleObject`/`CloseHandle`)
    // are kernel objects safe to signal and wait on across threads.
    unsafe impl Send for OwnedEvent {}
    unsafe impl Sync for OwnedEvent {}

    impl OwnedEvent {
        fn create(manual_reset: bool, initial_state: bool) -> AudioWasapiResult<Self> {
            // SAFETY: Anonymous event with default security attributes.
            let handle = unsafe { CreateEventW(None, manual_reset, initial_state, PCWSTR::null()) }
                .map_err(|err| map_wasapi_error("CreateEventW", err))?;
            Ok(Self { handle })
        }

        fn raw(&self) -> HANDLE {
            self.handle
        }

        fn set(&self) -> AudioWasapiResult<()> {
            // SAFETY: `self.handle` is a valid event handle until `Drop`.
            unsafe { SetEvent(self.handle) }.map_err(|err| map_wasapi_error("SetEvent", err))
        }

        fn wait(&self, timeout: Duration) -> AudioWasapiResult<bool> {
            let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: `self.handle` is a valid event handle until `Drop`.
            let status = unsafe { WaitForSingleObject(self.handle, timeout_ms) };
            if status == WAIT_OBJECT_0 {
                Ok(true)
            } else if status == WAIT_TIMEOUT {
                Ok(false)
            } else {
                Err(map_wasapi_error(
                    "WaitForSingleObject",
                    Error::from_thread(),
                ))
            }
        }
    }

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                // SAFETY: Owned kernel event handle, closed once on final drop.
                let _ = unsafe { CloseHandle(self.handle) };
            }
        }
    }

    struct CoTaskMemPwstr(PWSTR);

    impl CoTaskMemPwstr {
        fn to_string_lossy(&self) -> AudioWasapiResult<String> {
            if self.0.is_null() {
                return Err(AudioWasapiError::Win32 {
                    context: "IMMDevice::GetId".to_owned(),
                    hresult: E_INVALIDARG.0 as u32,
                    message: "device id pointer was null".to_owned(),
                });
            }
            // SAFETY: `IMMDevice::GetId` returns a NUL-terminated UTF-16 buffer
            // allocated via `CoTaskMemAlloc`.
            let wide = unsafe { self.0.as_wide() };
            Ok(String::from_utf16_lossy(wide))
        }
    }

    impl Drop for CoTaskMemPwstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `IMMDevice::GetId` requires freeing with `CoTaskMemFree`.
                unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
            }
        }
    }

    fn wide_nul(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pcm_f32_48k_stereo_format() -> WAVEFORMATEX {
        let block_align = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8);
        let avg_bytes_per_sec = AUDIO_SAMPLE_RATE * u32::from(block_align);
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: AUDIO_CHANNELS,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: AUDIO_BITS_PER_SAMPLE,
            cbSize: 0,
        }
    }

    fn map_hresult(context: &str, hr: HRESULT) -> AudioWasapiError {
        let code = hr.0;
        if is_no_output_device_hr(code) || hr == HRESULT::from_win32(ERROR_NOT_FOUND.0) {
            return AudioWasapiError::NoOutputDevice;
        }
        if is_device_invalidated_hr(code) {
            return AudioWasapiError::DeviceInvalidated {
                context: context.to_owned(),
                hresult: code as u32,
            };
        }
        AudioWasapiError::Win32 {
            context: context.to_owned(),
            hresult: code as u32,
            message: hr.message(),
        }
    }

    fn map_wasapi_error(context: &str, err: Error) -> AudioWasapiError {
        let hr = err.code();
        let code = hr.0;
        if is_no_output_device_hr(code) || hr == HRESULT::from_win32(ERROR_NOT_FOUND.0) {
            return AudioWasapiError::NoOutputDevice;
        }
        if is_device_invalidated_hr(code) {
            return AudioWasapiError::DeviceInvalidated {
                context: context.to_owned(),
                hresult: code as u32,
            };
        }
        AudioWasapiError::Win32 {
            context: context.to_owned(),
            hresult: code as u32,
            message: err.message(),
        }
    }

    fn is_process_loopback_unsupported_hr(hr: i32) -> bool {
        hr == E_INVALIDARG.0
            || hr == E_NOTIMPL.0
            || hr == E_NOINTERFACE.0
            || hr == REGDB_E_CLASSNOTREG_HR
    }

    fn create_device_enumerator() -> AudioWasapiResult<IMMDeviceEnumerator> {
        // SAFETY: COM is initialized on the calling thread; `MMDeviceEnumerator`
        // is the standard Core Audio device enumerator CLSID.
        unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(
                &MMDeviceEnumerator,
                None::<&IUnknown>,
                CLSCTX_ALL,
            )
        }
        .map_err(|err| map_wasapi_error("CoCreateInstance(MMDeviceEnumerator)", err))
    }

    fn default_render_device(enumerator: &IMMDeviceEnumerator) -> AudioWasapiResult<IMMDevice> {
        // SAFETY: Valid COM enumerator pointer.
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|err| map_wasapi_error("IMMDeviceEnumerator::GetDefaultAudioEndpoint", err))
    }

    fn device_id_of(device: &IMMDevice) -> AudioWasapiResult<String> {
        // SAFETY: Valid `IMMDevice` pointer; returned `PWSTR` freed by `CoTaskMemPwstr`.
        let raw =
            unsafe { device.GetId() }.map_err(|err| map_wasapi_error("IMMDevice::GetId", err))?;
        CoTaskMemPwstr(raw).to_string_lossy()
    }

    /// Transfers an activated `IAudioClient` from the MTA completion callback
    /// back to the MTA caller thread without COM proxy/stub marshaling
    /// (`IAudioClient` has no registered proxy/stub and returns `0x80040155`
    /// under `AgileReference`).
    struct MtaAudioClient(IAudioClient);

    // SAFETY: Both `activate_process_loopback_client()` (caller initialized
    // with `COINIT_MULTITHREADED`) and `ProcessLoopbackCompletionHandler`
    // (agile MTA COM callback) execute in the process MTA. Ownership moves
    // once from the callback slot to the caller after `done_event` signals.
    unsafe impl Send for MtaAudioClient {}

    /// Heap-owned activation parameters + `ManuallyDrop<PROPVARIANT>` kept alive
    /// via `Box::into_raw` inside the COM-retained `ProcessLoopbackCompletionHandler`
    /// so no `Box` ever moves after deriving FFI pointers and Windows async
    /// activation can never observe dangling storage even after timeout.
    struct OwnedActivationInputs {
        params_ptr: *mut AUDIOCLIENT_ACTIVATION_PARAMS,
        propvar_ptr: *mut ManuallyDrop<PROPVARIANT>,
    }

    impl OwnedActivationInputs {
        fn new_exclude_process_tree(target_pid: u32) -> Self {
            let params_ptr = Box::into_raw(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: target_pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            }));
            // CRITICAL: Wrap `VT_BLOB` in `ManuallyDrop` so `PROPVARIANT`'s
            // `Drop` impl (`PropVariantClear`) NEVER calls `CoTaskMemFree` on
            // `Box::into_raw` memory.
            let propvar_ptr = Box::into_raw(Box::new(ManuallyDrop::new(PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                                pBlobData: params_ptr.cast::<u8>(),
                            },
                        },
                    }),
                },
            })));
            Self {
                params_ptr,
                propvar_ptr,
            }
        }

        #[allow(dead_code)]
        fn new_exclude_current_process_tree() -> Self {
            // SAFETY: `GetCurrentProcessId` has no preconditions.
            Self::new_exclude_process_tree(unsafe { GetCurrentProcessId() })
        }

        fn propvar_ptr(&self) -> *const PROPVARIANT {
            // `ManuallyDrop<PROPVARIANT>` is `#[repr(transparent)]`.
            self.propvar_ptr.cast::<PROPVARIANT>().cast_const()
        }
    }

    impl Drop for OwnedActivationInputs {
        fn drop(&mut self) {
            // SAFETY: Both pointers were allocated with `Box::into_raw` in
            // `new_exclude_current_process_tree`, never aliased mutably after
            // creation, and `Drop` runs only after COM releases the completion
            // handler (drop `propvar_ptr` before `params_ptr`).
            unsafe {
                drop(Box::from_raw(self.propvar_ptr));
                drop(Box::from_raw(self.params_ptr));
            }
        }
    }

    // SAFETY: Immutable heap-allocated activation inputs read only by Windows
    // during `ActivateAudioInterfaceAsync` and dropped only after COM releases
    // the completion handler.
    unsafe impl Send for OwnedActivationInputs {}
    unsafe impl Sync for OwnedActivationInputs {}

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct ProcessLoopbackCompletionHandler {
        done_event: Arc<OwnedEvent>,
        result: Arc<Mutex<Option<windows::core::Result<MtaAudioClient>>>>,
        _inputs: OwnedActivationInputs,
    }

    impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackCompletionHandler_Impl {
        fn ActivateCompleted(
            &self,
            activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let outcome = (|| -> windows::core::Result<MtaAudioClient> {
                let operation = activateoperation.ok()?;
                let mut activate_hr = S_OK;
                let mut activated_unknown: Option<IUnknown> = None;
                // SAFETY: `ActivateCompleted` guarantees `GetActivateResult` is ready.
                unsafe { operation.GetActivateResult(&mut activate_hr, &mut activated_unknown)? };
                activate_hr.ok()?;
                let unknown =
                    activated_unknown.ok_or_else(|| Error::from_hresult(E_NOINTERFACE))?;
                let audio_client: IAudioClient = unknown.cast()?;
                Ok(MtaAudioClient(audio_client))
            })();
            if let Ok(mut guard) = self.result.lock() {
                *guard = Some(outcome);
            }
            let _ = self.done_event.set();
            Ok(())
        }
    }

    fn activate_process_loopback_client(
        exclude_pid: Option<u32>,
    ) -> AudioWasapiResult<(IAudioClient, u32)> {
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let target_pid = resolve_exclude_pid(exclude_pid, unsafe { GetCurrentProcessId() });
        let inputs = OwnedActivationInputs::new_exclude_process_tree(target_pid);
        let propvar_ptr = inputs.propvar_ptr();

        let done_event = Arc::new(OwnedEvent::create(true, false)?);
        let result_slot: Arc<Mutex<Option<windows::core::Result<MtaAudioClient>>>> =
            Arc::new(Mutex::new(None));
        let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackCompletionHandler {
            done_event: Arc::clone(&done_event),
            result: Arc::clone(&result_slot),
            _inputs: inputs,
        }
        .into();

        // SAFETY: `propvar_ptr` points into stable heap storage owned by the
        // COM-retained `handler` (no ref cycle with `_operation`), so it stays
        // valid for the entire async activation even if the 3s wait times out.
        let _operation = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(propvar_ptr),
                &handler,
            )
        }
        .map_err(|err| map_wasapi_error("ActivateAudioInterfaceAsync", err))?;

        let signaled = done_event.wait(PROCESS_LOOPBACK_ACTIVATE_TIMEOUT)?;
        if !signaled {
            return Err(AudioWasapiError::Timeout(
                "ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK) timed out after 3s"
                    .to_owned(),
            ));
        }

        let outcome = result_slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .ok_or_else(|| {
                AudioWasapiError::Timeout(
                    "ActivateAudioInterfaceAsync signaled without storing a result".to_owned(),
                )
            })?;
        outcome
            .map(|wrapped| (wrapped.0, target_pid))
            .map_err(|err| map_wasapi_error("ActivateAudioInterfaceAsync result", err))
    }

    /// Windows WASAPI system audio loopback capture (48 kHz stereo f32).
    ///
    /// Create and use on one thread. Prefers Windows Build 20348+ Process
    /// Loopback (`EXCLUDE_TARGET_PROCESS_TREE`) and falls back cleanly to
    /// default `eRender`/`eConsole` endpoint loopback on older Windows builds.
    pub struct WasapiLoopbackCapture {
        capture_client: IAudioCaptureClient,
        audio_client: IAudioClient,
        sample_event: OwnedEvent,
        mode: AudioCaptureMode,
        excluded_pid: Option<u32>,
        started_at: Instant,
        // Dropped LAST so all COM objects are released before `CoUninitialize`.
        _com: ComMtaGuard,
    }

    impl WasapiLoopbackCapture {
        /// Opens system audio loopback capture using Process Loopback on
        /// Windows Build 20348+ and endpoint loopback on older builds,
        /// excluding the current process tree.
        pub fn open() -> AudioWasapiResult<Self> {
            Self::open_excluding_pid(None)
        }

        /// Opens system audio loopback capture excluding `exclude_pid`'s process
        /// tree when `Some(pid)` (`pid != 0`), or the current process tree when
        /// `None` / `Some(0)`. Used in service mode so the `SYSTEM` Desktop agent
        /// excludes the logged-in User companion viewer PID.
        pub fn open_excluding_pid(exclude_pid: Option<u32>) -> AudioWasapiResult<Self> {
            Self::open_with_mode_preference_and_exclude_pid(
                supports_process_loopback(windows_build_number()),
                exclude_pid,
            )
        }

        /// Opens loopback capture with an explicit preference for Process Loopback
        /// vs Endpoint Loopback (primarily for diagnostics and fallback testing).
        pub fn open_with_mode_preference(prefer_process_loopback: bool) -> AudioWasapiResult<Self> {
            Self::open_with_mode_preference_and_exclude_pid(prefer_process_loopback, None)
        }

        /// Opens loopback capture with both explicit mode preference and explicit
        /// Process Loopback exclusion PID.
        pub fn open_with_mode_preference_and_exclude_pid(
            prefer_process_loopback: bool,
            exclude_pid: Option<u32>,
        ) -> AudioWasapiResult<Self> {
            let com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            // Headless hosts with zero active render endpoints have no audio engine
            // clock anchor; classify cleanly as `NoOutputDevice` before activation.
            let default_device = default_render_device(&enumerator)?;

            if prefer_process_loopback {
                if !com.is_mta() {
                    return Err(map_hresult(
                        "WasapiLoopbackCapture::open_process_loopback requires COM MTA",
                        RPC_E_CHANGED_MODE,
                    ));
                }
                match Self::open_process_loopback(exclude_pid) {
                    Ok((audio_client, capture_client, sample_event, resolved_pid)) => {
                        return Ok(Self {
                            capture_client,
                            audio_client,
                            sample_event,
                            mode: AudioCaptureMode::ProcessLoopback,
                            excluded_pid: Some(resolved_pid),
                            started_at: Instant::now(),
                            _com: com,
                        });
                    }
                    Err(AudioWasapiError::Win32 { hresult, .. })
                        if is_process_loopback_unsupported_hr(hresult as i32) =>
                    {
                        // Unsupported OS/runtime activation: fall through to endpoint loopback.
                    }
                    Err(err) => return Err(err),
                }
            }

            let (audio_client, capture_client, sample_event) =
                Self::open_endpoint_loopback(&default_device)?;
            Ok(Self {
                capture_client,
                audio_client,
                sample_event,
                mode: AudioCaptureMode::EndpointLoopback,
                excluded_pid: None,
                started_at: Instant::now(),
                _com: com,
            })
        }

        fn init_process_loopback_client(
            audio_client: &IAudioClient,
            stream_flags: u32,
            wfx: &WAVEFORMATEX,
        ) -> windows::core::Result<()> {
            // NEVER call `GetMixFormat()` or `IsFormatSupported()` on a Process
            // Loopback virtual `IAudioClient` — Windows returns `E_NOTIMPL`.
            // SAFETY: Valid virtual `IAudioClient` and explicit 48 kHz stereo f32 `WAVEFORMATEX`.
            unsafe {
                audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, stream_flags, 0, 0, wfx, None)
            }
        }

        fn open_process_loopback(
            exclude_pid: Option<u32>,
        ) -> AudioWasapiResult<(IAudioClient, IAudioCaptureClient, OwnedEvent, u32)> {
            let wfx = pcm_f32_48k_stereo_format();
            let autoconvert_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let basic_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

            let (mut audio_client, mut resolved_pid) =
                activate_process_loopback_client(exclude_pid)?;
            if let Err(err) =
                Self::init_process_loopback_client(&audio_client, autoconvert_flags, &wfx)
            {
                // If an OS build rejects `AUTOCONVERTPCM`/`SRC_DEFAULT_QUALITY` on the
                // virtual process-loopback client with `E_INVALIDARG`, reactivate a clean
                // client and retry with baseline `LOOPBACK | EVENTCALLBACK`.
                if err.code() == E_INVALIDARG {
                    (audio_client, resolved_pid) = activate_process_loopback_client(exclude_pid)?;
                    Self::init_process_loopback_client(&audio_client, basic_flags, &wfx).map_err(
                        |err| map_wasapi_error("IAudioClient::Initialize(process)", err),
                    )?;
                } else {
                    return Err(map_wasapi_error(
                        "IAudioClient::Initialize(process, autoconvert)",
                        err,
                    ));
                }
            }

            let sample_event = OwnedEvent::create(false, false)?;
            // SAFETY: Valid initialized `IAudioClient` and Win32 event handle.
            unsafe {
                audio_client
                    .SetEventHandle(sample_event.raw())
                    .map_err(|err| {
                        map_wasapi_error("IAudioClient::SetEventHandle(process)", err)
                    })?;
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|err| map_wasapi_error("IAudioClient::GetService(capture)", err))?;
                audio_client
                    .Start()
                    .map_err(|err| map_wasapi_error("IAudioClient::Start(process)", err))?;
                Ok((audio_client, capture_client, sample_event, resolved_pid))
            }
        }

        fn open_endpoint_loopback(
            device: &IMMDevice,
        ) -> AudioWasapiResult<(IAudioClient, IAudioCaptureClient, OwnedEvent)> {
            let wfx = pcm_f32_48k_stereo_format();
            let sample_event = OwnedEvent::create(false, false)?;
            // SAFETY: Standard shared-mode endpoint loopback with automatic PCM
            // conversion to 48 kHz stereo f32.
            unsafe {
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|err| map_wasapi_error("IMMDevice::Activate(IAudioClient)", err))?;
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK
                            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        0,
                        0,
                        &wfx,
                        None,
                    )
                    .map_err(|err| map_wasapi_error("IAudioClient::Initialize(endpoint)", err))?;
                audio_client
                    .SetEventHandle(sample_event.raw())
                    .map_err(|err| {
                        map_wasapi_error("IAudioClient::SetEventHandle(endpoint)", err)
                    })?;
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|err| map_wasapi_error("IAudioClient::GetService(capture)", err))?;
                audio_client
                    .Start()
                    .map_err(|err| map_wasapi_error("IAudioClient::Start(endpoint)", err))?;
                Ok((audio_client, capture_client, sample_event))
            }
        }

        /// Active loopback capture mode (`ProcessLoopback` or `EndpointLoopback`).
        pub fn mode(&self) -> AudioCaptureMode {
            self.mode
        }

        /// Process ID whose process tree is excluded from Process Loopback capture,
        /// or `None` when running in Endpoint Loopback mode.
        pub fn excluded_pid(&self) -> Option<u32> {
            self.excluded_pid
        }

        /// Attempts to read one already-queued WASAPI packet without blocking.
        ///
        /// Calls `GetBuffer` directly (avoiding any `GetNextPacketSize` vs `GetBuffer`
        /// race) and pairs every non-empty acquisition with an RAII `ReleaseBuffer`
        /// guard so buffer locks can never leak across early returns or panics.
        fn try_read_packet(
            &mut self,
            output: Option<&mut CapturedAudioPacket>,
        ) -> AudioWasapiResult<bool> {
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: Valid output pointers; `CaptureBufferGuard` guarantees
            // `ReleaseBuffer` whenever `num_frames > 0`.
            unsafe {
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )
            }
            .map_err(|err| map_wasapi_error("IAudioCaptureClient::GetBuffer", err))?;

            if num_frames == 0 {
                // `AUDCLNT_S_BUFFER_EMPTY` is a success HRESULT (`>= 0`) with 0 frames;
                // WASAPI specifies NOT calling `ReleaseBuffer` when no frames were acquired.
                return Ok(false);
            }

            let guard = CaptureBufferGuard::new(&self.capture_client, num_frames);
            if let Some(output) = output {
                let count = num_frames as usize * usize::from(AUDIO_CHANNELS);
                let bytes =
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data_ptr.is_null() {
                        // Silent buffers need not have initialized backing memory.
                        None
                    } else {
                        // SAFETY: Stereo f32 bytes are valid until guard.release().
                        Some(unsafe { slice::from_raw_parts(data_ptr, count * size_of::<f32>()) })
                    };
                output.fill(count, bytes, self.started_at.elapsed().as_micros() as u64);
            }
            guard.release()?;
            Ok(true)
        }

        /// Waits up to `timeout` for the next captured audio packet.
        ///
        /// Multiple packets queued behind a single event wake are returned on
        /// consecutive calls without blocking; stale or spurious event wakes
        /// resume waiting until `timeout` expires. Returns `Ok(None)` when no
        /// packet arrived before `timeout`, or `Err(AudioWasapiError::DeviceInvalidated { .. })`
        /// when WASAPI reports `AUDCLNT_E_DEVICE_INVALIDATED` or `AUDCLNT_E_SERVICE_NOT_RUNNING`.
        pub fn capture_next(
            &mut self,
            timeout: Duration,
        ) -> AudioWasapiResult<Option<CapturedAudioPacket>> {
            let mut packet = CapturedAudioPacket {
                pcm_f32: Vec::new(),
                silent: false,
                capture_us: 0,
            };
            Ok(self
                .capture_next_into(timeout, &mut packet)?
                .then_some(packet))
        }

        /// On success, report either PCM (`true`) or an idle tick (`false`,
        /// no samples). Both update `capture_us` on the same clock. A framer
        /// must retire any partial frame before emitting an idle heartbeat.
        pub fn capture_next_into(
            &mut self,
            timeout: Duration,
            packet: &mut CapturedAudioPacket,
        ) -> AudioWasapiResult<bool> {
            let deadline = Instant::now() + timeout;
            loop {
                if self.try_read_packet(Some(packet))? {
                    return Ok(true);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || !self.sample_event.wait(remaining)? {
                    packet.record_idle(self.started_at.elapsed().as_micros() as u64);
                    return Ok(false);
                }
            }
        }

        /// Drains any already-queued packets without blocking, returning how
        /// many packets were discarded. Useful after toggling host mute so
        /// stale pre-mute packets are not attributed to the muted window.
        pub fn drain_pending(&mut self) -> AudioWasapiResult<usize> {
            let mut drained = 0;
            while self.try_read_packet(None)? {
                drained += 1;
            }
            Ok(drained)
        }
    }

    struct CaptureBufferGuard<'a> {
        capture_client: &'a IAudioCaptureClient,
        num_frames: u32,
        released: bool,
    }

    impl<'a> CaptureBufferGuard<'a> {
        fn new(capture_client: &'a IAudioCaptureClient, num_frames: u32) -> Self {
            Self {
                capture_client,
                num_frames,
                released: false,
            }
        }

        fn release(mut self) -> AudioWasapiResult<()> {
            self.released = true;
            // SAFETY: Matches the preceding `IAudioCaptureClient::GetBuffer`.
            unsafe { self.capture_client.ReleaseBuffer(self.num_frames) }
                .map_err(|err| map_wasapi_error("IAudioCaptureClient::ReleaseBuffer", err))
        }
    }

    impl Drop for CaptureBufferGuard<'_> {
        fn drop(&mut self) {
            if !self.released {
                // SAFETY: Best-effort buffer unlock on unwind so WASAPI does not
                // stay locked with `AUDCLNT_E_OUT_OF_ORDER`.
                let _ = unsafe { self.capture_client.ReleaseBuffer(self.num_frames) };
            }
        }
    }

    struct RenderBufferGuard<'a> {
        render_client: &'a IAudioRenderClient,
        released: bool,
    }

    impl<'a> RenderBufferGuard<'a> {
        fn new(render_client: &'a IAudioRenderClient) -> Self {
            Self {
                render_client,
                released: false,
            }
        }

        fn commit(mut self, num_frames: u32, flags: u32) -> windows::core::Result<()> {
            self.released = true;
            // SAFETY: Matches the preceding `IAudioRenderClient::GetBuffer`.
            unsafe { self.render_client.ReleaseBuffer(num_frames, flags) }
        }
    }

    impl Drop for RenderBufferGuard<'_> {
        fn drop(&mut self) {
            if !self.released {
                // SAFETY: Release locked render buffer with 0 frames committed on unwind.
                let _ = unsafe { self.render_client.ReleaseBuffer(0, 0) };
            }
        }
    }

    impl Drop for WasapiLoopbackCapture {
        fn drop(&mut self) {
            // SAFETY: Best-effort stream stop prior to COM interface release.
            let _ = unsafe { self.audio_client.Stop() };
        }
    }

    #[implement(IMMNotificationClient)]
    struct DefaultRenderDeviceNotifier {
        default_changed: Arc<AtomicBool>,
        wake_event: Arc<OwnedEvent>,
    }

    impl IMMNotificationClient_Impl for DefaultRenderDeviceNotifier_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> windows::core::Result<()> {
            // CRITICAL: Never rebuild COM or call WASAPI inside the notification
            // callback thread (deadlock risk). Only flag and wake the render thread.
            if flow == eRender && role == eConsole {
                self.default_changed.store(true, Ordering::Release);
                let _ = self.wake_event.set();
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn default_device_change_wakes_once_without_an_open_stream() {
        use windows::Win32::Media::Audio::eCapture;

        let event = Arc::new(OwnedEvent::create(false, false).unwrap());
        let changed = Arc::new(AtomicBool::new(false));
        let notifier: IMMNotificationClient = DefaultRenderDeviceNotifier {
            wake_event: event.clone(),
            default_changed: changed.clone(),
        }
        .into();
        for (flow, expected) in [(eCapture, false), (eRender, true)] {
            // SAFETY: Local callback; a null id signifies no default device.
            unsafe {
                notifier
                    .OnDefaultDeviceChanged(flow, eConsole, PCWSTR::null())
                    .unwrap()
            };
            assert_eq!(changed.load(Ordering::Acquire), expected);
            assert_eq!(event.wait(Duration::ZERO).unwrap(), expected);
            assert!(!event.wait(Duration::ZERO).unwrap());
        }
    }

    struct RenderChanges {
        notification_client: IMMNotificationClient,
        enumerator: IMMDeviceEnumerator,
        render_event: Arc<OwnedEvent>,
        default_changed: Arc<AtomicBool>,
        // Release all interfaces before CoUninitialize.
        _com: ComMtaGuard,
    }

    impl RenderChanges {
        fn register() -> AudioWasapiResult<Self> {
            let com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            let render_event = Arc::new(OwnedEvent::create(false, false)?);
            let default_changed = Arc::new(AtomicBool::new(false));
            let notification_client: IMMNotificationClient = DefaultRenderDeviceNotifier {
                default_changed: Arc::clone(&default_changed),
                wake_event: Arc::clone(&render_event),
            }
            .into();

            // SAFETY: Valid enumerator and agile `IMMNotificationClient` implementation.
            unsafe { enumerator.RegisterEndpointNotificationCallback(&notification_client) }
                .map_err(|err| {
                    map_wasapi_error(
                        "IMMDeviceEnumerator::RegisterEndpointNotificationCallback",
                        err,
                    )
                })?;

            Ok(Self {
                notification_client,
                enumerator,
                render_event,
                default_changed,
                _com: com,
            })
        }

        fn wait(&self, timeout: Duration) -> AudioWasapiResult<bool> {
            self.render_event.wait(timeout)
        }
    }

    impl Drop for RenderChanges {
        fn drop(&mut self) {
            // SAFETY: Unregister callback before dropping `enumerator` and `_com`.
            let _ = unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&self.notification_client)
            };
        }
    }

    /// Event-driven shared-mode Windows WASAPI audio player (48 kHz stereo f32).
    ///
    /// Automatically rebinds to the new default `eRender`/`eConsole` device on
    /// `IMMNotificationClient::OnDefaultDeviceChanged` or
    /// `AUDCLNT_E_DEVICE_INVALIDATED`.
    pub struct WasapiAudioPlayer {
        render_client: Option<IAudioRenderClient>,
        audio_client: Option<IAudioClient>,
        changes: RenderChanges,
        buffer_frames: u32,
        device_id: Option<String>,
    }

    impl WasapiAudioPlayer {
        /// Opens an event-driven shared-mode WASAPI render stream on the current
        /// default `eRender`/`eConsole` output endpoint.
        pub fn open() -> AudioWasapiResult<Self> {
            let mut player = Self {
                render_client: None,
                audio_client: None,
                changes: RenderChanges::register()?,
                buffer_frames: 0,
                device_id: None,
            };
            player.rebind()?;
            Ok(player)
        }

        /// Active output endpoint ID, if currently bound.
        pub fn device_id(&self) -> Option<&str> {
            self.device_id.as_deref()
        }

        /// Waits up to `timeout` for WASAPI render buffer space to become
        /// available, returning the exact number of stereo frames currently
        /// demanded by the output device (`0` on timeout). Automatically
        /// rebinds on default device change or `AUDCLNT_E_DEVICE_INVALIDATED`.
        pub fn wait_available_frames(&mut self, timeout: Duration) -> AudioWasapiResult<usize> {
            let started = Instant::now();
            let mut rebind_attempts = 0u32;
            loop {
                if rebind_attempts != 0
                    && super::remaining_render_wait(started, timeout, Instant::now()).is_none()
                {
                    return Ok(0);
                }
                if self.changes.default_changed.load(Ordering::Acquire)
                    || self.audio_client.is_none()
                    || self.render_client.is_none()
                {
                    if rebind_attempts >= PLAYER_MAX_REBINDS_PER_WRITE {
                        return Err(AudioWasapiError::DeviceInvalidated {
                            context:
                                "WasapiAudioPlayer::wait_available_frames exceeded rebind limit"
                                    .to_owned(),
                            hresult: super::AUDCLNT_E_DEVICE_INVALIDATED_HR as u32,
                        });
                    }
                    rebind_attempts += 1;
                    self.rebind()?;
                    continue;
                }

                let padding = {
                    let audio_client = self.audio_client.as_ref().expect("checked above");
                    // SAFETY: Valid initialized `IAudioClient`.
                    unsafe { audio_client.GetCurrentPadding() }
                };
                let padding = match padding {
                    Ok(padding) => padding,
                    Err(err) => {
                        let mapped = map_wasapi_error("IAudioClient::GetCurrentPadding", err);
                        if mapped.is_device_invalidated()
                            && rebind_attempts < PLAYER_MAX_REBINDS_PER_WRITE
                        {
                            rebind_attempts += 1;
                            self.rebind()?;
                            continue;
                        }
                        return Err(mapped);
                    }
                };

                let available = self.buffer_frames.saturating_sub(padding) as usize;
                if available > 0 {
                    return Ok(available);
                }

                let Some(remaining) =
                    super::remaining_render_wait(started, timeout, Instant::now())
                else {
                    return Ok(0);
                };
                if !self.changes.render_event.wait(remaining)?
                    || super::remaining_render_wait(started, timeout, Instant::now()).is_none()
                {
                    return Ok(0);
                }
            }
        }

        /// Stops any existing render stream and binds to the current default
        /// `eRender`/`eConsole` output endpoint.
        pub fn rebind(&mut self) -> AudioWasapiResult<()> {
            if let Some(audio_client) = self.audio_client.take() {
                // SAFETY: Stop stream and drop render client before releasing `audio_client`.
                let _ = unsafe { audio_client.Stop() };
                drop(self.render_client.take());
                drop(audio_client);
            } else {
                self.render_client = None;
            }
            self.buffer_frames = 0;
            self.device_id = None;
            // Atomically consume any prior change flag BEFORE querying the new
            // default device so a notification arriving mid-rebind sets it back
            // to `true` and is picked up on the very next `write_pcm`.
            let _ = self.changes.default_changed.swap(false, Ordering::AcqRel);

            let device = default_render_device(&self.changes.enumerator)?;
            let device_id = device_id_of(&device)?;
            let wfx = pcm_f32_48k_stereo_format();

            // SAFETY: Standard event-driven shared-mode WASAPI render init with
            // 30 ms buffer and `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`.
            unsafe {
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|err| map_wasapi_error("IMMDevice::Activate(render)", err))?;
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        PLAYER_BUFFER_DURATION_HNS,
                        0,
                        &wfx,
                        None,
                    )
                    .map_err(|err| map_wasapi_error("IAudioClient::Initialize(render)", err))?;
                audio_client
                    .SetEventHandle(self.changes.render_event.raw())
                    .map_err(|err| map_wasapi_error("IAudioClient::SetEventHandle(render)", err))?;
                let buffer_frames = audio_client
                    .GetBufferSize()
                    .map_err(|err| map_wasapi_error("IAudioClient::GetBufferSize", err))?;
                let render_client: IAudioRenderClient = audio_client
                    .GetService()
                    .map_err(|err| map_wasapi_error("IAudioClient::GetService(render)", err))?;

                // Pre-fill initial buffer with silence before Start() to avoid clicks.
                if buffer_frames > 0 {
                    let _ = render_client.GetBuffer(buffer_frames).map_err(|err| {
                        map_wasapi_error("IAudioRenderClient::GetBuffer(prefill)", err)
                    })?;
                    let guard = RenderBufferGuard::new(&render_client);
                    guard
                        .commit(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                        .map_err(|err| {
                            map_wasapi_error("IAudioRenderClient::ReleaseBuffer(prefill)", err)
                        })?;
                }

                audio_client
                    .Start()
                    .map_err(|err| map_wasapi_error("IAudioClient::Start(render)", err))?;

                self.audio_client = Some(audio_client);
                self.render_client = Some(render_client);
                self.buffer_frames = buffer_frames;
                self.device_id = Some(device_id);
            }
            Ok(())
        }

        /// Writes interleaved 48 kHz stereo f32 PCM samples to the output device,
        /// automatically rebinding if the default endpoint changed or was invalidated.
        pub fn write_pcm(&mut self, interleaved_f32: &[f32]) -> AudioWasapiResult<()> {
            let channels = usize::from(AUDIO_CHANNELS);
            if !interleaved_f32.len().is_multiple_of(channels) {
                return Err(AudioWasapiError::InvalidInput(format!(
                    "stereo PCM sample count {} is not a multiple of {}",
                    interleaved_f32.len(),
                    channels
                )));
            }
            if interleaved_f32.is_empty() {
                return Ok(());
            }

            let total_frames = interleaved_f32.len() / channels;
            let mut frames_written = 0usize;
            let mut stall = super::RenderStallTracker::new(
                PLAYER_MAX_STALL_WAITS,
                PLAYER_MAX_REBINDS_PER_WRITE,
            );

            while frames_written < total_frames {
                if self.changes.default_changed.load(Ordering::Acquire)
                    || self.audio_client.is_none()
                    || self.render_client.is_none()
                {
                    if !stall.can_rebind() {
                        return Err(AudioWasapiError::DeviceInvalidated {
                            context: "WasapiAudioPlayer::write_pcm exceeded rebind limit"
                                .to_owned(),
                            hresult: super::AUDCLNT_E_DEVICE_INVALIDATED_HR as u32,
                        });
                    }
                    self.rebind()?;
                    stall.record_rebind();
                    continue;
                }

                let padding = {
                    let audio_client = self.audio_client.as_ref().expect("checked above");
                    // SAFETY: Valid initialized `IAudioClient`.
                    unsafe { audio_client.GetCurrentPadding() }
                };
                let padding = match padding {
                    Ok(padding) => padding,
                    Err(err) => {
                        let mapped = map_wasapi_error("IAudioClient::GetCurrentPadding", err);
                        if mapped.is_device_invalidated() && stall.can_rebind() {
                            self.rebind()?;
                            stall.record_rebind();
                            continue;
                        }
                        return Err(mapped);
                    }
                };

                let available_frames = self.buffer_frames.saturating_sub(padding) as usize;
                if available_frames == 0 {
                    let signaled = self.changes.render_event.wait(PLAYER_EVENT_WAIT_TIMEOUT)?;
                    if signaled {
                        // Re-check padding after a signaled wake before counting
                        // it as a stall: normal playback wakes with freed space.
                        let post_padding = {
                            let audio_client = self.audio_client.as_ref().expect("checked above");
                            // SAFETY: Valid initialized `IAudioClient`.
                            unsafe { audio_client.GetCurrentPadding() }
                        };
                        match post_padding {
                            Ok(post) if self.buffer_frames.saturating_sub(post) as usize > 0 => {
                                stall.record_progress();
                                continue;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let mapped = map_wasapi_error(
                                    "IAudioClient::GetCurrentPadding(post-wait)",
                                    err,
                                );
                                if mapped.is_device_invalidated() && stall.can_rebind() {
                                    self.rebind()?;
                                    stall.record_rebind();
                                    continue;
                                }
                                return Err(mapped);
                            }
                        }
                    }
                    match stall.record_no_progress() {
                        super::RenderStallAction::WaitMore => continue,
                        super::RenderStallAction::Rebind => {
                            self.rebind()?;
                            stall.record_rebind();
                            continue;
                        }
                        super::RenderStallAction::Timeout => {
                            return Err(AudioWasapiError::Timeout(
                                "WASAPI render buffer remained full across consecutive waits"
                                    .to_owned(),
                            ));
                        }
                    }
                }

                let chunk_frames = (total_frames - frames_written).min(available_frames);
                let sample_start = frames_written * channels;
                let sample_end = sample_start + chunk_frames * channels;
                let samples = &interleaved_f32[sample_start..sample_end];

                let write_res = {
                    let render_client = self.render_client.as_ref().expect("checked above");
                    // SAFETY: `chunk_frames <= available_frames`; `GetBuffer` returns
                    // `chunk_frames * 8` writable bytes valid until `ReleaseBuffer`.
                    unsafe {
                        render_client
                            .GetBuffer(chunk_frames as u32)
                            .and_then(|ptr| {
                                let guard = RenderBufferGuard::new(render_client);
                                let byte_len = chunk_frames * channels * size_of::<f32>();
                                debug_assert_eq!(samples.len() * size_of::<f32>(), byte_len);
                                // SAFETY: `GetBuffer` returns `byte_len` writable (possibly
                                // uninitialized) bytes valid until `ReleaseBuffer`; write via
                                // raw pointer without constructing a `&mut [u8]` over uninit.
                                std::ptr::copy_nonoverlapping(
                                    samples.as_ptr().cast::<u8>(),
                                    ptr,
                                    byte_len,
                                );
                                guard.commit(chunk_frames as u32, 0)
                            })
                    }
                };

                match write_res {
                    Ok(()) => {
                        frames_written += chunk_frames;
                        // The loop invariant and available buffer space ensure
                        // this successful write advanced by at least one frame.
                        stall.record_progress();
                    }
                    Err(err) => {
                        let mapped = map_wasapi_error("IAudioRenderClient::write", err);
                        if mapped.is_device_invalidated() && stall.can_rebind() {
                            self.rebind()?;
                            stall.record_rebind();
                            continue;
                        }
                        return Err(mapped);
                    }
                }
            }

            Ok(())
        }
    }

    impl Drop for WasapiAudioPlayer {
        fn drop(&mut self) {
            if let Some(audio_client) = self.audio_client.take() {
                // SAFETY: Stop stream and drop render client before audio client.
                let _ = unsafe { audio_client.Stop() };
                drop(self.render_client.take());
                drop(audio_client);
            } else {
                drop(self.render_client.take());
            }
        }
    }

    const MUTE_CONTEXT: GUID = GUID::from_u128(0xe4ee3002_778c4708_873ef934_b8231e0a);

    #[implement(IAudioEndpointVolumeCallback)]
    struct EndpointMuteNotifier {
        unmuted: Arc<AtomicBool>,
    }

    impl IAudioEndpointVolumeCallback_Impl for EndpointMuteNotifier_Impl {
        fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
            // SAFETY: Core Audio owns the notification for this call only.
            // Never call COM, touch the journal or block on the callback thread.
            if let Some(data) = unsafe { data.as_ref() }
                && data.guidEventContext != MUTE_CONTEXT
                && !data.bMuted.as_bool()
            {
                self.unmuted.store(true, Ordering::Release);
            }
            Ok(())
        }
    }

    struct EndpointMuteWatch {
        volume: IAudioEndpointVolume,
        callback: IAudioEndpointVolumeCallback,
        unmuted: Arc<AtomicBool>,
        _com: ComMtaGuard,
    }

    impl EndpointMuteWatch {
        fn register(device_id: &str) -> AudioWasapiResult<Self> {
            let com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            let volume = Win32MuteEndpoint::activate_volume(&enumerator, device_id)?;
            let unmuted = Arc::new(AtomicBool::new(false));
            let callback: IAudioEndpointVolumeCallback = EndpointMuteNotifier {
                unmuted: Arc::clone(&unmuted),
            }
            .into();
            // SAFETY: Both interfaces stay alive through unregistration.
            unsafe { volume.RegisterControlChangeNotify(&callback) }.map_err(|err| {
                map_wasapi_error("IAudioEndpointVolume::RegisterControlChangeNotify", err)
            })?;
            Ok(Self {
                volume,
                callback,
                unmuted,
                _com: com,
            })
        }
    }

    impl Drop for EndpointMuteWatch {
        fn drop(&mut self) {
            // SAFETY: Same registration, on the owning control thread before COM teardown.
            let _ = unsafe { self.volume.UnregisterControlChangeNotify(&self.callback) };
        }
    }

    #[test]
    fn endpoint_notification_latches_external_unmute_only() {
        let unmuted = Arc::new(AtomicBool::new(false));
        let callback: IAudioEndpointVolumeCallback = EndpointMuteNotifier {
            unmuted: Arc::clone(&unmuted),
        }
        .into();
        for (context, muted, expected) in [
            (MUTE_CONTEXT, true, false),
            (MUTE_CONTEXT, false, false),
            (GUID::zeroed(), true, false),
            (GUID::zeroed(), false, true),
            (GUID::zeroed(), true, true),
        ] {
            let mut data = AUDIO_VOLUME_NOTIFICATION_DATA {
                guidEventContext: context,
                bMuted: muted.into(),
                ..Default::default()
            };
            // SAFETY: Local callback; the notification outlives this call.
            unsafe { callback.OnNotify(&mut data).unwrap() };
            assert_eq!(unmuted.load(Ordering::Acquire), expected);
        }
    }

    /// Stateless Win32 Core Audio endpoint mute helper (`IMMDeviceEnumerator` +
    /// `IAudioEndpointVolume`). Each call scopes COM MTA on the calling thread.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Win32MuteEndpoint;

    impl Win32MuteEndpoint {
        /// Register before probing. Wait on this thread for a default render
        /// change (true) or a control/reconciliation deadline (false). Dropping
        /// the waiter unregisters it; no audio stream or endpoint is required.
        pub fn watch_default_render_device()
        -> AudioWasapiResult<impl FnMut(Duration) -> AudioWasapiResult<bool>> {
            let changes = RenderChanges::register()?;
            Ok(move |timeout| changes.wait(timeout))
        }

        /// Returns the device ID of the current default `eRender`/`eConsole`
        /// output endpoint, or `Ok(None)` when no active output device exists.
        pub fn default_render_device_id() -> AudioWasapiResult<Option<String>> {
            let _com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            let device = match default_render_device(&enumerator) {
                Ok(device) => device,
                Err(AudioWasapiError::NoOutputDevice) => return Ok(None),
                Err(err) => return Err(err),
            };
            let id = device_id_of(&device)?;
            Ok(Some(id))
        }

        /// Queries the master mute state of `device_id` via `IAudioEndpointVolume`.
        pub fn get_mute(device_id: &str) -> AudioWasapiResult<bool> {
            let _com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            let volume = Self::activate_volume(&enumerator, device_id)?;
            // SAFETY: Valid `IAudioEndpointVolume` pointer.
            let muted = unsafe { volume.GetMute() }
                .map_err(|err| map_wasapi_error("IAudioEndpointVolume::GetMute", err))?;
            Ok(muted.as_bool())
        }

        /// Sets the master mute state of `device_id` via `IAudioEndpointVolume`.
        pub fn set_mute(device_id: &str, muted: bool) -> AudioWasapiResult<()> {
            let _com = ComMtaGuard::init()?;
            let enumerator = create_device_enumerator()?;
            let volume = Self::activate_volume(&enumerator, device_id)?;
            // SAFETY: Valid interface and event context for the duration of SetMute.
            unsafe { volume.SetMute(muted, &MUTE_CONTEXT) }
                .map_err(|err| map_wasapi_error("IAudioEndpointVolume::SetMute", err))
        }

        fn activate_volume(
            enumerator: &IMMDeviceEnumerator,
            device_id: &str,
        ) -> AudioWasapiResult<IAudioEndpointVolume> {
            let wide = wide_nul(device_id);
            // SAFETY: `wide` is NUL-terminated UTF-16 and outlives `GetDevice`.
            let device = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
                .map_err(|err| map_wasapi_error("IMMDeviceEnumerator::GetDevice", err))?;
            // SAFETY: Valid `IMMDevice`; activates `IAudioEndpointVolume`.
            unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }
                .map_err(|err| map_wasapi_error("IMMDevice::Activate(IAudioEndpointVolume)", err))
        }
    }

    impl MuteEndpointBackend for Win32MuteEndpoint {
        fn default_render_device_id(&mut self) -> Result<String, AudioMuteError> {
            Self::default_render_device_id()
                .map_err(map_default_device_mute_error)?
                .ok_or(AudioMuteError::NoDefaultDevice)
        }

        fn is_muted(&mut self, device_id: &str) -> Result<bool, AudioMuteError> {
            Self::get_mute(device_id).map_err(|err| map_endpoint_mute_error(device_id, false, err))
        }

        fn watch_unmute(
            &mut self,
            device_id: &str,
        ) -> Result<Box<dyn Fn() -> bool>, AudioMuteError> {
            let watch = EndpointMuteWatch::register(device_id)
                .map_err(|err| map_endpoint_mute_error(device_id, false, err))?;
            Ok(Box::new(move || watch.unmuted.load(Ordering::Acquire)))
        }

        fn set_muted(&mut self, device_id: &str, muted: bool) -> Result<(), AudioMuteError> {
            Self::set_mute(device_id, muted)
                .map_err(|err| map_endpoint_mute_error(device_id, true, err))
        }
    }

    /// Plays a 48 kHz stereo sine wave via [`WasapiAudioPlayer`] for
    /// `duration_ms` milliseconds at `freq_hz` Hz.
    ///
    /// Intended for external sibling `--play-tone` probe runs so `WasapiLoopbackCapture`'s
    /// `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` does not exclude the tone source.
    pub fn play_test_tone_blocking(duration_ms: u64, freq_hz: f32) -> AudioWasapiResult<()> {
        if duration_ms == 0 {
            return Ok(());
        }
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return Err(AudioWasapiError::InvalidInput(format!(
                "tone frequency must be finite and > 0 Hz, got {freq_hz}"
            )));
        }

        let mut player = WasapiAudioPlayer::open()?;
        let total_frames = (u64::from(AUDIO_SAMPLE_RATE) * duration_ms) / 1000;
        let chunk_frames = (AUDIO_SAMPLE_RATE as usize) / 50; // 20 ms = 960 frames
        let amplitude = 0.25_f32;
        let mut played_frames = 0_u64;

        while played_frames < total_frames {
            let this_frames = ((total_frames - played_frames) as usize).min(chunk_frames);
            let pcm = generate_stereo_sine_chunk(
                played_frames,
                total_frames,
                this_frames,
                AUDIO_SAMPLE_RATE,
                freq_hz,
                amplitude,
            );
            player.write_pcm(&pcm)?;
            played_frames += this_frames as u64;
        }

        // Write a short trailing silence tail (40 ms) so the final tone frames
        // flush cleanly through the shared-mode mixer before `Drop` stops the client.
        let tail = vec![0.0_f32; chunk_frames * 2 * usize::from(AUDIO_CHANNELS)];
        player.write_pcm(&tail)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_distinguishes_idle_ticks_from_silent_pcm_without_reallocating() {
        let mut packet = CapturedAudioPacket {
            pcm_f32: Vec::with_capacity(960),
            silent: true,
            capture_us: 0,
        };
        let ptr = packet.pcm_f32.as_ptr();
        packet.fill(960, Some(&0.1_f32.to_ne_bytes().repeat(960)), 10_000);
        assert_eq!(packet.pcm_f32, [0.1; 960]);
        assert!(!packet.silent);
        for tick in 1..=40 {
            let now = 10_000 + tick * 25_000;
            packet.record_idle(now);
            assert_eq!(packet.capture_us, now);
            assert_eq!(packet.frames(), 0);
            assert!(!packet.silent);
        }
        packet.fill(960, None, 1_020_000);
        assert_eq!(packet.pcm_f32, [0.0; 960]);
        assert!(packet.silent);
        assert_eq!(packet.capture_us, 1_020_000);
        packet.record_idle(1_045_000);
        assert!(!packet.silent);
        assert_eq!(packet.pcm_f32.as_ptr(), ptr);
    }

    #[test]
    fn render_wait_keeps_the_original_budget_across_empty_wakes() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let timeout = Duration::from_millis(50);
        for (elapsed, remaining) in [(0, 50), (23, 27), (49, 1)] {
            assert_eq!(
                remaining_render_wait(started, timeout, started + Duration::from_millis(elapsed)),
                Some(Duration::from_millis(remaining)),
            );
        }
        assert_eq!(
            remaining_render_wait(started, timeout, started + timeout),
            None
        );
        assert_eq!(
            remaining_render_wait(started, Duration::ZERO, started),
            None
        );
    }

    #[test]
    fn process_loopback_requires_windows_build_20348_or_newer() {
        assert!(!supports_process_loopback(0));
        assert!(!supports_process_loopback(19_041));
        assert!(!supports_process_loopback(19_045));
        assert!(!supports_process_loopback(20_347));
        assert!(supports_process_loopback(20_348));
        assert!(supports_process_loopback(22_000));
        assert!(supports_process_loopback(22_631));
        assert!(supports_process_loopback(26_100));
    }

    #[test]
    fn hresult_classifiers_match_wasapi_device_loss_and_missing_endpoint() {
        assert!(is_device_invalidated_hr(AUDCLNT_E_DEVICE_INVALIDATED_HR));
        assert!(is_device_invalidated_hr(AUDCLNT_E_SERVICE_NOT_RUNNING_HR));
        assert!(is_device_invalidated_hr(0x8889_0004_u32 as i32));
        assert!(!is_device_invalidated_hr(0));
        assert!(!is_device_invalidated_hr(E_NOTFOUND_HR));
        assert!(!is_device_invalidated_hr(0x8007_0057_u32 as i32));

        assert!(is_no_output_device_hr(E_NOTFOUND_HR));
        assert!(is_no_output_device_hr(0x8007_0490_u32 as i32));
        assert!(!is_no_output_device_hr(AUDCLNT_E_DEVICE_INVALIDATED_HR));
    }

    #[test]
    fn compute_rms_dbfs_handles_silence_signals_and_non_finite_samples() {
        assert_eq!(compute_rms_dbfs(&[]), (0.0, SILENCE_DBFS_FLOOR));
        assert_eq!(
            compute_rms_dbfs(&[0.0, 0.0, 0.0, 0.0]),
            (0.0, SILENCE_DBFS_FLOOR)
        );

        let (rms_full, dbfs_full) = compute_rms_dbfs(&[1.0, -1.0, 1.0, -1.0]);
        assert!((rms_full - 1.0).abs() < 1e-6);
        assert!(dbfs_full.abs() < 1e-4);

        let (rms_half, dbfs_half) = compute_rms_dbfs(&[0.5, -0.5, 0.5, -0.5]);
        assert!((rms_half - 0.5).abs() < 1e-6);
        assert!((dbfs_half - (-6.0206)).abs() < 0.01);

        // Non-finite samples are skipped and tiny values stay JSON-safe finite.
        let (rms_nan, dbfs_nan) = compute_rms_dbfs(&[f32::NAN, 0.5, f32::INFINITY, -0.5]);
        assert!((rms_nan - 0.5).abs() < 1e-6);
        assert!(dbfs_nan.is_finite());

        let (rms_tiny, dbfs_tiny) = compute_rms_dbfs(&[1e-9, -1e-9]);
        assert!(rms_tiny >= 0.0);
        assert_eq!(dbfs_tiny, SILENCE_DBFS_FLOOR);
    }

    #[test]
    fn sine_chunk_generator_produces_expected_stereo_rms() {
        let total_frames = u64::from(AUDIO_SAMPLE_RATE); // 1 second
        let chunk = generate_stereo_sine_chunk(
            0,
            total_frames,
            AUDIO_SAMPLE_RATE as usize,
            AUDIO_SAMPLE_RATE,
            440.0,
            0.25,
        );
        assert_eq!(chunk.len(), AUDIO_SAMPLE_RATE as usize * 2);
        // L and R channels are identical.
        for frame in chunk.chunks_exact(2) {
            assert_eq!(frame[0], frame[1]);
        }
        let (rms, dbfs) = compute_rms_dbfs(&chunk);
        let expected_rms = 0.25_f32 / 2.0_f32.sqrt();
        assert!((rms - expected_rms).abs() < 0.005, "rms={rms}");
        assert!(dbfs > -16.0 && dbfs < -14.5, "dbfs={dbfs}");
    }

    #[test]
    fn captured_packet_frames_and_error_degrade_mapping() {
        let packet = CapturedAudioPacket {
            pcm_f32: vec![0.0; 960 * 2],
            silent: true,
            capture_us: 20_000,
        };
        assert_eq!(packet.frames(), 960);

        assert_eq!(
            AudioWasapiError::NoOutputDevice.degrade_reason(),
            AudioDegradeReason::NoOutputDevice
        );
        assert_eq!(
            AudioWasapiError::DeviceInvalidated {
                context: "test".to_owned(),
                hresult: AUDCLNT_E_DEVICE_INVALIDATED_HR as u32,
            }
            .degrade_reason(),
            AudioDegradeReason::DeviceLost
        );
        assert_eq!(
            AudioWasapiError::Timeout("timeout".to_owned()).degrade_reason(),
            AudioDegradeReason::InitFailed
        );

        let io_err: io::Error = AudioWasapiError::NoOutputDevice.into();
        assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn host_audio_probe_report_serializes_required_json_fields() {
        let report = HostAudioProbeReport {
            os_build: 26_100,
            device_id: Some("{0.0.0.00000000}.{test-guid}".to_owned()),
            capture_mode: AudioCaptureMode::ProcessLoopback,
            initial_muted: false,
            unmuted_rms: 0.176,
            unmuted_dbfs: -15.08,
            unmuted_packets: 100,
            muted_rms: 0.175,
            muted_dbfs: -15.13,
            muted_packets: 100,
            non_silent_muted_packets: 98,
            restored_muted: false,
        };
        let value = serde_json::to_value(&report).expect("serialize HostAudioProbeReport");
        for key in [
            "os_build",
            "device_id",
            "capture_mode",
            "initial_muted",
            "unmuted_rms",
            "unmuted_packets",
            "muted_rms",
            "muted_packets",
            "non_silent_muted_packets",
            "restored_muted",
        ] {
            assert!(value.get(key).is_some(), "missing JSON key {key}");
        }
        assert_eq!(value["capture_mode"], "process_loopback");
        let round_trip: HostAudioProbeReport =
            serde_json::from_value(value).expect("deserialize HostAudioProbeReport");
        assert_eq!(round_trip, report);
    }

    #[test]
    fn rms_accumulator_matches_single_shot_compute_rms_dbfs() {
        let mut acc = RmsAccumulator::new();
        assert_eq!(acc.sample_count(), 0);
        assert_eq!(acc.finish(), (0.0, SILENCE_DBFS_FLOOR));

        let a = [0.5_f32, -0.5, f32::NAN];
        let b = [0.25_f32, -0.25, f32::NEG_INFINITY];
        acc.push_samples(&a);
        acc.push_samples(&b);
        assert_eq!(acc.sample_count(), 4);

        let combined = [0.5_f32, -0.5, f32::NAN, 0.25, -0.25, f32::NEG_INFINITY];
        assert_eq!(acc.finish(), compute_rms_dbfs(&combined));
    }

    #[test]
    fn mute_error_mapping_distinguishes_no_default_device_gone_and_transient_errors() {
        assert!(matches!(
            map_default_device_mute_error(AudioWasapiError::NoOutputDevice),
            AudioMuteError::NoDefaultDevice
        ));
        assert!(matches!(
            map_default_device_mute_error(AudioWasapiError::Timeout("x".into())),
            AudioMuteError::Query(_)
        ));

        assert!(matches!(
            map_endpoint_mute_error("spk-1", false, AudioWasapiError::NoOutputDevice),
            AudioMuteError::DeviceGone(id) if id == "spk-1"
        ));
        assert!(matches!(
            map_endpoint_mute_error(
                "spk-1",
                true,
                AudioWasapiError::DeviceInvalidated {
                    context: "GetDevice".into(),
                    hresult: AUDCLNT_E_DEVICE_INVALIDATED_HR as u32,
                },
            ),
            AudioMuteError::DeviceGone(id) if id == "spk-1"
        ));
        assert!(matches!(
            map_endpoint_mute_error(
                "spk-1",
                true,
                AudioWasapiError::Win32 {
                    context: "Activate".into(),
                    hresult: ERROR_DEVICE_NOT_CONNECTED_HR as u32,
                    message: "not connected".into(),
                },
            ),
            AudioMuteError::DeviceGone(id) if id == "spk-1"
        ));
        // Transient AudioSrv restart must NOT be treated as DeviceGone so the
        // crash-recovery restore file stays intact for retry.
        assert!(matches!(
            map_endpoint_mute_error(
                "spk-1",
                true,
                AudioWasapiError::DeviceInvalidated {
                    context: "SetMute".into(),
                    hresult: AUDCLNT_E_SERVICE_NOT_RUNNING_HR as u32,
                },
            ),
            AudioMuteError::Apply(_)
        ));
        assert!(matches!(
            map_endpoint_mute_error(
                "spk-1",
                false,
                AudioWasapiError::Win32 {
                    context: "GetMute".into(),
                    hresult: 0x8000_4005,
                    message: "E_FAIL".into(),
                },
            ),
            AudioMuteError::Query(_)
        ));
    }

    #[test]
    fn resolve_exclude_pid_prefers_nonzero_explicit_pid_and_falls_back_to_current() {
        assert_eq!(resolve_exclude_pid(Some(4242), 1001), 4242);
        assert_eq!(resolve_exclude_pid(None, 1001), 1001);
        assert_eq!(resolve_exclude_pid(Some(0), 1001), 1001);
    }

    #[test]
    fn render_stall_tracker_resets_stall_budget_after_rebind() {
        let mut tracker = RenderStallTracker::new(3, 2);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::Rebind);
        tracker.record_rebind();
        // After rebind, a freshly pre-filled endpoint must receive a full stall
        // budget instead of immediately burning the remaining rebind attempts.
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::Rebind);
        tracker.record_rebind();
        assert!(!tracker.can_rebind());
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::Timeout);
    }

    #[test]
    fn render_stall_tracker_progress_clears_accumulated_stalls() {
        let mut tracker = RenderStallTracker::new(3, 1);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        tracker.record_progress();
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::WaitMore);
        assert_eq!(tracker.record_no_progress(), RenderStallAction::Rebind);
    }
}

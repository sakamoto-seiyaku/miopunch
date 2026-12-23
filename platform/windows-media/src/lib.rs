//! RustDesk-derived Windows media primitives, without its product session or UI.
//!
//! Capture requires an interactive Windows desktop and a hardware D3D11 adapter.
//! See `UPSTREAM.md` for source provenance and the intentionally excluded codecs.

#[cfg(windows)]
mod capture;
#[cfg(windows)]
pub use capture::{
    AdapterInfo, BgraFrame, CapturedFrame, DesktopCapture, DisplayInfo, NO_DISPLAY_MESSAGE,
    is_desktop_switch_error,
};

#[cfg(windows)]
mod backend;
#[cfg(windows)]
pub use backend::{
    AudioResampler, BRIDGE_ABI_VERSION, DecodedFrame, DeviceLostError, HardwareFrameEvidence,
    HardwareSessionInfo, HwBackend, HwDecoder, HwEncoder, HwPresenter, HwZeroCopyDecoder,
    OpusDecoder, OpusEncodedPacket, OpusEncoder, PresentedFrame, PresenterInfo, is_device_lost,
};

pub mod audio_mute_store;
pub use audio_mute_store::{
    AUDIO_MUTE_RESTORE_FILE_NAME, AudioMuteError, AudioMuteRestoreRecord, AudioMuteRestoreStore,
    HostAudioMuteController, MuteAction, MuteEndpointBackend,
};

mod audio_wasapi;
pub use audio_wasapi::{
    AUDCLNT_E_DEVICE_INVALIDATED_HR, AUDCLNT_E_SERVICE_NOT_RUNNING_HR, AUDIO_BITS_PER_SAMPLE,
    AUDIO_CHANNELS, AUDIO_PROCESS_LOOPBACK_MIN_BUILD, AUDIO_SAMPLE_RATE, AudioCaptureMode,
    AudioDegradeReason, AudioWasapiError, AudioWasapiResult, CapturedAudioPacket, E_NOTFOUND_HR,
    ERROR_DEVICE_NOT_CONNECTED_HR, HostAudioProbeReport, RmsAccumulator, SILENCE_DBFS_FLOOR,
    compute_rms_dbfs, generate_stereo_sine_chunk, is_device_invalidated_hr,
    is_no_output_device_hr, resolve_exclude_pid, supports_process_loopback,
};
#[cfg(windows)]
pub use audio_wasapi::{
    WasapiAudioPlayer, WasapiLoopbackCapture, Win32MuteEndpoint, play_test_tone_blocking,
    windows_build_number,
};

mod display_mode;
pub use display_mode::{
    DISPLAY_RESTORE_FILE_NAME, DisplayMode, DisplayModeBackend, DisplayModeController,
    DisplayModeError, DisplayModeRecord, DisplayRestoreStore, ModeChoice, ModeOutcome,
    display_id_from_device_name, select_closest_mode,
};
#[cfg(windows)]
pub use display_mode::{GdiDisplayModeBackend, current_display_mode};

mod pointer;
pub use pointer::{
    MAX_POINTER_SHAPE_BUFFER, POINTER_SHAPE_COLOR, POINTER_SHAPE_MASKED_COLOR,
    POINTER_SHAPE_MONOCHROME, PointerObservation, PointerShape, PointerShapeKind, PointerUpdate,
    is_pointer_only_frame, observe_pointer,
};

mod initial_frame;
pub use initial_frame::{
    INITIAL_FRAME_NUDGE_DELAY, INITIAL_FRAME_NUDGE_INTERVAL, InitialFrameWaiter,
    constant_fps_acquire_timeout, constant_fps_repeat_due, should_accept_acquired_frame,
};

pub mod desktop_switch;
pub use desktop_switch::{
    DEFAULT_DESKTOP_POLL_INTERVAL, DISPLAY_WAKE_REASON, DXGI_ERROR_ACCESS_LOST_HR,
    DesktopAccessMode, DesktopKind, DesktopSwitchPolicy, DesktopSwitchResult, DesktopTransition,
    E_ACCESSDENIED_HR, decode_uoi_name_utf16,
};
#[cfg(windows)]
pub use desktop_switch::{DisplayWakeGuard, InputDesktopBinder, pulse_display_wake};

mod media;
pub use media::{BackendPacket, Codec, EncodedAccessUnit, EncodedVideo, map_encoded_video};

mod config;
pub use config::{
    CodecCandidate, DEFAULT_LONG_GOP_SECONDS, DEFAULT_MIN_QP, DEFAULT_MIN_VBV_BITS, EncoderConfig,
    EncoderParameters, HardwareEncoderCandidate, HardwareVendor, MAX_VBV_BUFFER_BITS,
    MIN_LONG_GOP_FRAMES, MIN_VBV_BUFFER_BITS, VENDOR_AMD, VENDOR_INTEL, VENDOR_NVIDIA,
    long_gop_frames, qualify_encoder_session, select_hardware_encoder, select_texture_codec,
    tight_vbv_buffer_bits, vbv_buffer_bits_for_ceiling,
};

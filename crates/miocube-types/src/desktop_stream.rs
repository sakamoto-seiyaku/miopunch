use serde::{Deserialize, Serialize};

pub const MAX_STREAM_WIDTH: u32 = 3840;
pub const MAX_STREAM_HEIGHT: u32 = 2160;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum EncoderBackend {
    Amf = 1,
    Nvenc = 2,
    Qsv = 3,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamIssue {
    Denied,
    Busy,
    Interrupted,
    Hardware,
    InvalidMedia,
    HostFailed,
    Connection,
    Window,
    /// The host has no active unrotated SDR display to capture.
    NoDisplay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyframeReason {
    SequenceGap,
    DecoderError,
    EpochMismatch,
    Explicit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaResetReason {
    SendBacklog,
    KeyframeRequested,
    SettingsChanged,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    /// Stable host display id (trailing number of the GDI name, e.g. 2 for DISPLAY2).
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub refresh_hz: u32,
    /// Physical desktop-rectangle origin (may be negative).
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
    pub primary: bool,
    /// Windows GDI device name used for display-mode changes.
    #[serde(default)]
    pub device_name: String,
}

/// Host display topology advertised in `HostReady` and `HostControl::DisplaysUpdated`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopology {
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u32>,
    pub mode_notice: Option<String>,
}

/// Host display mode, independent from `EncodeResolutionCap`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDisplayMode {
    /// Keep the host's physical resolution; only GPU-scale the encode.
    #[default]
    KeepHost,
    /// Switch the captured host display to the closest mode not larger than the
    /// viewer window's physical monitor.
    UseClient,
}

impl HostDisplayMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::KeepHost => "保持主机",
            Self::UseClient => "跟随观看端",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::KeepHost => Self::UseClient,
            Self::UseClient => Self::KeepHost,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncodeResolutionCap {
    #[default]
    Original,
    P1440,
    P1080,
    P720,
}

impl EncodeResolutionCap {
    pub fn max_dimensions(self) -> (u32, u32) {
        match self {
            Self::Original => (MAX_STREAM_WIDTH, MAX_STREAM_HEIGHT),
            Self::P1440 => (2560, 1440),
            Self::P1080 => (1920, 1080),
            Self::P720 => (1280, 720),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetFps {
    Fps30,
    #[default]
    Fps60,
    Fps120,
}

impl TargetFps {
    pub fn as_u16(self) -> u16 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
        }
    }

    pub fn as_u32(self) -> u32 {
        u32::from(self.as_u16())
    }

    pub fn from_u16(fps: u16) -> Option<Self> {
        match fps {
            30 => Some(Self::Fps30),
            60 => Some(Self::Fps60),
            120 => Some(Self::Fps120),
            _ => None,
        }
    }

    pub fn step_down(self) -> Option<Self> {
        match self {
            Self::Fps120 => Some(Self::Fps60),
            Self::Fps60 => Some(Self::Fps30),
            Self::Fps30 => None,
        }
    }

    pub fn step_up(self) -> Option<Self> {
        match self {
            Self::Fps30 => Some(Self::Fps60),
            Self::Fps60 => Some(Self::Fps120),
            Self::Fps120 => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxBitrate {
    Auto,
    Mbps3,
    Mbps5,
    #[default]
    Mbps10,
    Mbps20,
    Mbps30,
    Mbps50,
}

impl MaxBitrate {
    pub fn cap_kbps(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Mbps3 => Some(3_000),
            Self::Mbps5 => Some(5_000),
            Self::Mbps10 => Some(10_000),
            Self::Mbps20 => Some(20_000),
            Self::Mbps30 => Some(30_000),
            Self::Mbps50 => Some(50_000),
        }
    }
}

fn default_audio_enabled() -> bool {
    true
}

/// Host audio capture capability / live status reported in `HostReady` and
/// `HostControl::AudioState`. Audio degradation or unavailability never
/// disrupts video or input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioHostState {
    /// Host has no active audio capture (no output device, unattached, or init failed).
    #[default]
    Unavailable,
    /// Active via process-tree loopback (supports local host speaker mute).
    ProcessLoopback,
    /// Active via endpoint loopback fallback (local host speaker mute unavailable).
    EndpointLoopbackNoMute,
    /// Paused because viewer disabled audio (`audio_enabled == false`).
    DisabledByViewer,
}

/// Reason a host-side resettable audio stream advanced its `audio_epoch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioResetReason {
    /// Audio QUIC stream exceeded its 150 ms send backlog budget or errored.
    SendBacklog,
    /// Viewer toggled `audio_enabled` from `false` back to `true`.
    ViewerResumed,
    /// Host audio output device changed or recovered mid-session.
    DeviceChanged,
}

/// Viewer-selected streaming profile carried in `ClientHello` and live
/// `ViewerControl::UpdateSettings`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamSettings {
    pub codec: Codec,
    #[serde(default)]
    pub resolution_cap: EncodeResolutionCap,
    #[serde(default)]
    pub target_fps: TargetFps,
    #[serde(default)]
    pub max_bitrate: MaxBitrate,
    #[serde(default)]
    pub host_display_mode: HostDisplayMode,
    /// Requested host display id; `None` selects the primary display.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Viewer window's physical monitor size, used by `HostDisplayMode::UseClient`.
    #[serde(default)]
    pub client_monitor_size: Option<(u32, u32)>,
    /// Parsec-style Constant FPS (`恒定帧率`): repeat the last desktop frame
    /// on the GPU when nothing changed so a static desktop still encodes at
    /// the target rate. Off by default; hot-applied without a media reset.
    #[serde(default)]
    pub constant_fps: bool,
    /// Whether the viewer wants the host's desktop audio stream (`true` by default).
    #[serde(default = "default_audio_enabled")]
    pub audio_enabled: bool,
}

impl StreamSettings {
    pub fn with_codec(codec: Codec) -> Self {
        Self {
            codec,
            resolution_cap: EncodeResolutionCap::default(),
            target_fps: TargetFps::default(),
            max_bitrate: MaxBitrate::default(),
            host_display_mode: HostDisplayMode::default(),
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        }
    }
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self::with_codec(Codec::Av1)
    }
}

/// Non-fatal outcome of a viewer `SendCtrlAltDel` request on the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtrlAltDelOutcome {
    /// `SendSAS(FALSE)` succeeded (or was dispatched by the Session 0 Host service).
    Sent,
    /// Blocked by Windows policy (`SoftwareSASGeneration` missing/disabled) or
    /// running in unprivileged standalone mode without the Host service.
    PolicyBlocked,
    /// Host platform or current runtime does not support SAS dispatch.
    Unavailable,
}

impl EncoderBackend {
    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Amf),
            2 => Some(Self::Nvenc),
            3 => Some(Self::Qsv),
            _ => None,
        }
    }

    pub fn implementation_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Self::Amf, Codec::H264) => "h264_amf",
            (Self::Amf, Codec::Hevc) => "hevc_amf",
            (Self::Amf, Codec::Av1) => "av1_amf",
            (Self::Nvenc, Codec::H264) => "h264_nvenc",
            (Self::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Self::Nvenc, Codec::Av1) => "av1_nvenc",
            (Self::Qsv, Codec::H264) => "h264_qsv",
            (Self::Qsv, Codec::Hevc) => "hevc_qsv",
            (Self::Qsv, Codec::Av1) => "av1_qsv",
        }
    }
}

impl Codec {
    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    pub fn hardware_encoder_name(self) -> &'static str {
        EncoderBackend::Amf.implementation_name(self)
    }

    pub fn hardware_encoder_backend(self, implementation: &str) -> Option<EncoderBackend> {
        [
            EncoderBackend::Amf,
            EncoderBackend::Nvenc,
            EncoderBackend::Qsv,
        ]
        .into_iter()
        .find(|backend| backend.implementation_name(self) == implementation)
    }

    pub fn hardware_decoder_name(self) -> &'static str {
        match self {
            Self::H264 => "h264/d3d11va",
            Self::Hevc => "hevc/d3d11va",
            Self::Av1 => "av1/d3d11va",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewerEvent {
    Presented {
        media_epoch: u64,
        sequence: u64,
    },
    RequestKeyframe {
        media_epoch: u64,
        reason: KeyframeReason,
    },
    Pointer {
        x: u16,
        y: u16,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    Key {
        usage: u16,
        down: bool,
    },
    Wheel {
        delta: i16,
    },
    ReleaseInput,
    SendCtrlAltDel,
    KeepAlive,
}

use crate::links::MemberPathKind;

/// Clamps any volume percentage to the discrete UI steps `{25, 50, 75, 100}`.
pub fn clamp_audio_volume_percent(percent: u8) -> u8 {
    match percent {
        0..=37 => 25,
        38..=62 => 50,
        63..=87 => 75,
        _ => 100,
    }
}

/// Viewer control values, independent of preference storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewerPrefs {
    pub codec: Codec,
    pub resolution_cap: EncodeResolutionCap,
    pub target_fps: TargetFps,
    pub max_bitrate: MaxBitrate,
    pub vsync: bool,
    pub hide_floating_button: bool,
    /// Host display resolution policy (`保持主机` / `跟随观看端`), independent
    /// of the encode-resolution cap.
    pub host_display_mode: HostDisplayMode,
    /// Last viewer-picked host display (`None` = host primary). The host
    /// falls back to its primary display when this one is gone.
    pub display_id: Option<u32>,
    /// Optional immersive system-key passthrough: while the viewer window is
    /// focused, `Win`, `Alt+Tab` and `Alt+Esc` go to the remote host.
    pub immersive_keys: bool,
    /// Parsec-style constant FPS (`恒定帧率`): the host repeats the last
    /// desktop frame (GPU-only) so the encoder keeps the target cadence on a
    /// static desktop. Off by default.
    pub constant_fps: bool,
    /// Whether viewer requests desktop audio from the host (`true` by default).
    pub audio_enabled: bool,
    /// Viewer local playback volume clamped to `{25, 50, 75, 100}` (`100` by default).
    pub audio_volume_percent: u8,
    /// Host-side preference: mute host local playback while a viewer is connected (`true` by default).
    pub host_mute_enabled: bool,
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        Self {
            codec: Codec::Av1,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            vsync: true,
            hide_floating_button: false,
            host_display_mode: HostDisplayMode::KeepHost,
            display_id: None,
            immersive_keys: false,
            constant_fps: false,
            audio_enabled: true,
            audio_volume_percent: 100,
            host_mute_enabled: true,
        }
    }
}

/// Field-level preference patch so concurrent edits from the NSH panel and
/// the viewer overlay merge cleanly without overwriting unrelated fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerPrefsPatch {
    Codec(Codec),
    ResolutionCap(EncodeResolutionCap),
    TargetFps(TargetFps),
    MaxBitrate(MaxBitrate),
    HostDisplayMode(HostDisplayMode),
    DisplayId(Option<u32>),
    Vsync(bool),
    HideFloatingButton(bool),
    ImmersiveKeys(bool),
    ConstantFps(bool),
    AudioEnabled(bool),
    AudioVolumePercent(u8),
    HostMuteEnabled(bool),
}

impl ViewerPrefsPatch {
    pub fn apply(self, prefs: &mut ViewerPrefs) {
        match self {
            Self::Codec(codec) => prefs.codec = codec,
            Self::ResolutionCap(cap) => prefs.resolution_cap = cap,
            Self::TargetFps(fps) => prefs.target_fps = fps,
            Self::MaxBitrate(bitrate) => prefs.max_bitrate = bitrate,
            Self::HostDisplayMode(mode) => prefs.host_display_mode = mode,
            Self::DisplayId(id) => prefs.display_id = id,
            Self::Vsync(vsync) => prefs.vsync = vsync,
            Self::HideFloatingButton(hide) => prefs.hide_floating_button = hide,
            Self::ImmersiveKeys(enabled) => prefs.immersive_keys = enabled,
            Self::ConstantFps(enabled) => prefs.constant_fps = enabled,
            Self::AudioEnabled(enabled) => prefs.audio_enabled = enabled,
            Self::AudioVolumePercent(percent) => {
                prefs.audio_volume_percent = clamp_audio_volume_percent(percent);
            }
            Self::HostMuteEnabled(enabled) => prefs.host_mute_enabled = enabled,
        }
    }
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
    pub at: std::time::Instant,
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
    pub last_issue_at: Option<std::time::Instant>,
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

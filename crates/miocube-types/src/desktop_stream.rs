use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::links::MemberPathKind;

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

/// Inline diagnostic for the by-value host status snapshot. Never used to
/// select a codec or qualify hardware. The capture adapter reports up to 64 bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct EncoderLabel {
    bytes: [u8; 64],
    len: u8,
}

impl EncoderLabel {
    pub fn new(name: &str) -> Self {
        let mut bytes = [0; 64];
        let name = &name[..name.floor_char_boundary(bytes.len())];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Self {
            bytes,
            len: name.len() as u8,
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("stored UTF-8 label")
    }
}

impl From<String> for EncoderLabel {
    fn from(name: String) -> Self {
        Self::new(&name)
    }
}

impl From<EncoderLabel> for String {
    fn from(label: EncoderLabel) -> Self {
        label.as_str().to_owned()
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    X1,
    X2,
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

/// Supported custom upper frame-rate presets configured in Remote Desktop options.
pub const CUSTOM_MAX_FPS_PRESETS: [u16; 4] = [144, 160, 165, 240];
pub const MIN_CUSTOM_MAX_FPS: u16 = 121;
pub const MAX_CUSTOM_MAX_FPS: u16 = 240;

/// Supported custom upper bitrate presets (Mbps) configured in Remote Desktop options.
pub const CUSTOM_MAX_BITRATE_PRESETS_MBPS: [u16; 4] = [80, 100, 150, 200];
pub const MIN_CUSTOM_MAX_BITRATE_MBPS: u16 = 51;
pub const MAX_CUSTOM_MAX_BITRATE_MBPS: u16 = 200;

pub fn normalize_custom_max_fps(fps: Option<u16>) -> Option<u16> {
    fps.filter(|&v| (MIN_CUSTOM_MAX_FPS..=MAX_CUSTOM_MAX_FPS).contains(&v))
}

pub fn normalize_custom_max_bitrate_mbps(mbps: Option<u16>) -> Option<u16> {
    mbps.filter(|&v| (MIN_CUSTOM_MAX_BITRATE_MBPS..=MAX_CUSTOM_MAX_BITRATE_MBPS).contains(&v))
}

/// Host display mode, supporting keeping the host native mode, matching the
/// viewer monitor, or requesting a specific target host display resolution
/// (falling back to GPU encode scaling when mode switching is unavailable).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDisplayMode {
    /// Keep the host's physical resolution; only GPU-scale the encode if capped.
    #[default]
    KeepHost,
    /// Switch the captured host display to the closest mode not larger than the
    /// viewer window's physical monitor.
    UseClient,
    /// Switch the captured host display to 2560×1440 (2K), or fall back to 1440p encode cap.
    P1440,
    /// Switch the captured host display to 1920×1080 (1080p), or fall back to 1080p encode cap.
    P1080,
    /// Switch the captured host display to 1280×720 (720p), or fall back to 720p encode cap.
    P720,
}

impl HostDisplayMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::KeepHost => "保持主机",
            Self::UseClient => "匹配本机",
            Self::P1440 => "2K",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }

    pub fn target_dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::KeepHost | Self::UseClient => None,
            Self::P1440 => Some((2560, 1440)),
            Self::P1080 => Some((1920, 1080)),
            Self::P720 => Some((1280, 720)),
        }
    }

    pub fn fallback_encode_cap(self) -> EncodeResolutionCap {
        match self {
            Self::KeepHost | Self::UseClient => EncodeResolutionCap::Original,
            Self::P1440 => EncodeResolutionCap::P1440,
            Self::P1080 => EncodeResolutionCap::P1080,
            Self::P720 => EncodeResolutionCap::P720,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::KeepHost => Self::UseClient,
            Self::UseClient | Self::P1440 | Self::P1080 | Self::P720 => Self::KeepHost,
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

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetFps {
    Fps30,
    #[default]
    Fps60,
    Fps120,
    Custom(u16),
}

impl PartialEq for TargetFps {
    fn eq(&self, other: &Self) -> bool {
        self.as_u16() == other.as_u16()
    }
}

impl Eq for TargetFps {}

impl std::hash::Hash for TargetFps {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_u16().hash(state);
    }
}

impl Ord for TargetFps {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_u16().cmp(&other.as_u16())
    }
}

impl PartialOrd for TargetFps {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl TargetFps {
    pub fn as_u16(self) -> u16 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
            Self::Custom(fps) => fps.clamp(MIN_CUSTOM_MAX_FPS, MAX_CUSTOM_MAX_FPS),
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
            MIN_CUSTOM_MAX_FPS..=MAX_CUSTOM_MAX_FPS => Some(Self::Custom(fps)),
            _ => None,
        }
    }

    pub fn normalized(self) -> Self {
        match self {
            Self::Custom(fps) => Self::Custom(fps.clamp(MIN_CUSTOM_MAX_FPS, MAX_CUSTOM_MAX_FPS)),
            other => other,
        }
    }

    pub fn step_down(self) -> Option<Self> {
        match self {
            Self::Custom(_) => Some(Self::Fps120),
            Self::Fps120 => Some(Self::Fps60),
            Self::Fps60 => Some(Self::Fps30),
            Self::Fps30 => None,
        }
    }

    pub fn step_up(self) -> Option<Self> {
        match self {
            Self::Fps30 => Some(Self::Fps60),
            Self::Fps60 => Some(Self::Fps120),
            Self::Fps120 | Self::Custom(_) => None,
        }
    }

    pub fn step_up_toward(self, ceiling: Self) -> Option<Self> {
        let ceiling = ceiling.normalized();
        if self >= ceiling {
            return None;
        }
        match self {
            Self::Fps30 => Some(Self::Fps60.min(ceiling)),
            Self::Fps60 => Some(Self::Fps120.min(ceiling)),
            Self::Fps120 | Self::Custom(_) => Some(ceiling),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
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
    CustomMbps(u16),
}

impl PartialEq for MaxBitrate {
    fn eq(&self, other: &Self) -> bool {
        self.cap_kbps() == other.cap_kbps()
    }
}

impl Eq for MaxBitrate {}

impl std::hash::Hash for MaxBitrate {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.cap_kbps().hash(state);
    }
}

impl MaxBitrate {
    pub fn normalized(self) -> Self {
        match self {
            Self::CustomMbps(mbps) => {
                Self::CustomMbps(mbps.clamp(MIN_CUSTOM_MAX_BITRATE_MBPS, MAX_CUSTOM_MAX_BITRATE_MBPS))
            }
            other => other,
        }
    }

    pub fn cap_kbps(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Mbps3 => Some(3_000),
            Self::Mbps5 => Some(5_000),
            Self::Mbps10 => Some(10_000),
            Self::Mbps20 => Some(20_000),
            Self::Mbps30 => Some(30_000),
            Self::Mbps50 => Some(50_000),
            Self::CustomMbps(mbps) => Some(
                u32::from(mbps.clamp(MIN_CUSTOM_MAX_BITRATE_MBPS, MAX_CUSTOM_MAX_BITRATE_MBPS))
                    * 1_000,
            ),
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
    AndroidPlaybackCapture,
    LinuxPipeWire,
    /// Paused because viewer disabled audio (`audio_enabled == false`).
    DisabledByViewer,
}

/// Playback effects only. A host report never changes the viewer's subscription.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerAudioEffect {
    Ignore,
    Pause,
    Resume,
    Unavailable,
}

impl AudioHostState {
    pub fn viewer_effect(self, viewer_enabled: bool) -> ViewerAudioEffect {
        match self {
            Self::Unavailable => ViewerAudioEffect::Unavailable,
            Self::DisabledByViewer if viewer_enabled => ViewerAudioEffect::Ignore,
            Self::DisabledByViewer => ViewerAudioEffect::Pause,
            _ if viewer_enabled => ViewerAudioEffect::Resume,
            _ => ViewerAudioEffect::Ignore,
        }
    }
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
}

/// Strict decimal JSON: a JS number cannot represent an arbitrary session/epoch.
pub mod decimal {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let s = String::deserialize(deserializer)?;
        let value = s.parse::<u64>().map_err(D::Error::custom)?;
        if s != value.to_string() {
            return Err(D::Error::custom("expected canonical decimal u64"));
        }
        Ok(value)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCaptureKind {
    WindowsLoopback,
    AndroidPlaybackCapture,
    LinuxPipeWire,
    #[default]
    None,
}

impl AudioHostState {
    pub fn capture_kind(self) -> AudioCaptureKind {
        match self {
            Self::ProcessLoopback | Self::EndpointLoopbackNoMute => {
                AudioCaptureKind::WindowsLoopback
            }
            Self::AndroidPlaybackCapture => AudioCaptureKind::AndroidPlaybackCapture,
            Self::LinuxPipeWire => AudioCaptureKind::LinuxPipeWire,
            Self::DisabledByViewer | Self::Unavailable => AudioCaptureKind::None,
        }
    }

    pub fn active(self) -> bool {
        self.capture_kind() != AudioCaptureKind::None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCaptureKind {
    Dxgi,
    MediaProjection,
    ShizukuMirror,
    LinuxPipeWire,
    LinuxX11,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

pub const MAX_CONTACTS: u8 = 10;
pub const MAX_TEXT_BYTES: usize = 1024;

/// An opening intent fixed for the viewer's lifetime, including media retries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewerInputIntent {
    ViewOnly,
    Interactive,
}

impl ViewerInputIntent {
    /// Limit the viewer's offer before negotiation. Interactive viewing still
    /// requires the host's normal input checks and a presentation receipt.
    pub fn offered(self, supported: InputCapabilities) -> InputCapabilities {
        match self {
            Self::ViewOnly => InputCapabilities::default(),
            Self::Interactive => supported,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputCapabilities {
    pub absolute_pointer: bool,
    pub keyboard: bool,
    pub native_touch: bool,
    pub max_contacts: u8,
    pub relative_pointer: bool,
    pub extended_mouse_buttons: bool,
    pub horizontal_scroll: bool,
    pub text_commit: bool,
    pub sas: bool,
}

impl InputCapabilities {
    pub const WINDOWS: Self = Self {
        absolute_pointer: true,
        keyboard: true,
        native_touch: true,
        max_contacts: MAX_CONTACTS,
        relative_pointer: true,
        extended_mouse_buttons: true,
        horizontal_scroll: true,
        text_commit: true,
        sas: true,
    };

    /// Capability check for a stamped input. Session controls use a separate lane.
    pub fn allows(self, event: &ViewerEvent) -> bool {
        let mouse = self.absolute_pointer || self.relative_pointer;
        match event {
            ViewerEvent::Pointer { .. } => self.absolute_pointer,
            ViewerEvent::Button { button, .. } => {
                mouse
                    && (self.extended_mouse_buttons
                        || !matches!(button, MouseButton::X1 | MouseButton::X2))
            }
            ViewerEvent::Wheel { delta_x, .. } => {
                mouse && (*delta_x == 0 || self.horizontal_scroll)
            }
            ViewerEvent::RelativePointer { .. } => self.relative_pointer,
            ViewerEvent::Key { .. } => self.keyboard,
            ViewerEvent::SendCtrlAltDel => self.sas,
            ViewerEvent::ReleaseInput => true,
            ViewerEvent::TextCommit(_) => self.text_commit,
            ViewerEvent::TouchFrame(f) => {
                self.native_touch && f.contacts.len() <= usize::from(self.max_contacts)
            }
            ViewerEvent::Presented { .. }
            | ViewerEvent::RequestKeyframe { .. }
            | ViewerEvent::KeepAlive => false,
        }
    }

    pub fn intersection(self, other: Self) -> Self {
        let limit = self.max_contacts.min(other.max_contacts).min(MAX_CONTACTS);
        let native_touch = self.native_touch && other.native_touch && limit > 0;
        Self {
            absolute_pointer: self.absolute_pointer && other.absolute_pointer,
            keyboard: self.keyboard && other.keyboard,
            native_touch,
            max_contacts: if native_touch { limit } else { 0 },
            relative_pointer: self.relative_pointer && other.relative_pointer,
            extended_mouse_buttons: self.extended_mouse_buttons && other.extended_mouse_buttons,
            horizontal_scroll: self.horizontal_scroll && other.horizontal_scroll,
            text_commit: self.text_commit && other.text_commit,
            sas: self.sas && other.sas,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchTool {
    Finger,
    Stylus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TouchContact {
    pub pointer_id: u8,
    pub phase: TouchPhase,
    pub x: u16,
    pub y: u16,
    pub tool: TouchTool,
    pub pressure: Option<u16>,
}

/// Full snapshot in down order. Up includes the departing contact; cancel covers all contacts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TouchFrame {
    #[serde(with = "decimal")]
    pub geometry_generation: u64,
    #[serde(with = "decimal")]
    pub seq: u64,
    #[serde(with = "decimal")]
    pub gesture_id: u64,
    #[serde(with = "decimal")]
    pub sample_us: u64,
    pub contacts: Vec<TouchContact>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TextCommit {
    #[serde(with = "decimal")]
    pub geometry_generation: u64,
    #[serde(with = "decimal")]
    pub tx: u64,
    pub text: String,
}

impl TextCommit {
    pub fn is_valid(&self) -> bool {
        self.geometry_generation != 0
            && self.tx != 0
            && (1..=MAX_TEXT_BYTES).contains(&self.text.len())
            && !self.text.contains('\0')
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ViewerEvent {
    Presented {
        #[serde(with = "decimal")]
        media_epoch: u64,
        #[serde(with = "decimal")]
        sequence: u64,
    },
    RequestKeyframe {
        #[serde(with = "decimal")]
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
    /// USB HID keyboard-page usage. A host may not map every physical key.
    Key {
        usage: u16,
        down: bool,
    },
    /// Signed Q16.16 notches (positive right/up). The full delta is meaningful;
    /// host injection batch sizes do not limit the represented scroll amount.
    Wheel {
        delta_x: i32,
        delta_y: i32,
    },
    /// Signed Q16.16 device counts.
    RelativePointer {
        dx: i32,
        dy: i32,
    },
    TouchFrame(TouchFrame),
    TextCommit(TextCommit),
    ReleaseInput,
    SendCtrlAltDel,
    KeepAlive,
}

const INPUT_DELTA_SCALE: i64 = 1 << 16;

/// Sub-unit carry for one axis of Q16.16 input. Reset on release or ownership
/// change; the caller delivers all returned whole units in order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputDeltaRemainder(i64);

impl InputDeltaRemainder {
    /// Accumulate a delta and return the entire signed whole-unit portion.
    pub fn take_whole(&mut self, delta: i32) -> i32 {
        let total = self.0 + i64::from(delta);
        self.0 = total % INPUT_DELTA_SCALE;
        (total / INPUT_DELTA_SCALE) as i32
    }
}

impl ViewerEvent {
    /// Send this position reliably before advancing the action's barrier.
    /// Pass None for relative input or an already reliable position.
    pub fn reliable_pointer_before(&self, absolute: Option<(u16, u16)>) -> Option<Self> {
        match self {
            Self::Button { .. } | Self::Wheel { .. } => {
                absolute.map(|(x, y)| Self::Pointer { x, y })
            }
            _ => None,
        }
    }

    pub fn wheel_units(x: i16, y: i16) -> Self {
        let notch = |units: i16| (i64::from(units) * INPUT_DELTA_SCALE / 120) as i32;
        Self::Wheel {
            delta_x: notch(x),
            delta_y: notch(y),
        }
    }
    pub fn is_snapshot(&self) -> bool {
        match self {
            Self::Pointer { .. } => true,
            Self::TouchFrame(f) => {
                !f.contacts.is_empty() && f.contacts.iter().all(|c| c.phase == TouchPhase::Move)
            }
            _ => false,
        }
    }
}

pub type IssueTime = std::time::Instant;

pub const VIEWER_PREFS_FILE_NAME: &str = "desktop-stream-viewer-prefs.json";
pub const AUDIO_VOLUME_STEPS: [u8; 4] = [25, 50, 75, 100];

fn default_audio_volume_percent() -> u8 {
    100
}

fn default_host_mute_enabled() -> bool {
    true
}

/// Clamps any volume percentage to the discrete UI steps `{25, 50, 75, 100}`.
pub fn clamp_audio_volume_percent(percent: u8) -> u8 {
    match percent {
        0..=37 => 25,
        38..=62 => 50,
        63..=87 => 75,
        _ => 100,
    }
}

/// Persisted viewer-side desktop stream preferences stored atomically in
/// `<data_dir>/desktop-stream-viewer-prefs.json`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerPrefs {
    pub codec: Codec,
    pub resolution_cap: EncodeResolutionCap,
    pub target_fps: TargetFps,
    pub max_bitrate: MaxBitrate,
    pub vsync: bool,
    pub hide_floating_button: bool,
    /// Host display resolution policy (`保持主机` / `跟随观看端`), independent
    /// of the encode-resolution cap.
    #[serde(default)]
    pub host_display_mode: HostDisplayMode,
    /// Last viewer-picked host display (`None` = host primary). The host
    /// falls back to its primary display when this one is gone.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional immersive system-key passthrough: while the viewer window is
    /// focused, `Win`, `Alt+Tab` and `Alt+Esc` go to the remote host.
    #[serde(default)]
    pub immersive_keys: bool,
    /// Parsec-style constant FPS (`恒定帧率`): the host repeats the last
    /// desktop frame (GPU-only) so the encoder keeps the target cadence on a
    /// static desktop. Off by default.
    #[serde(default)]
    pub constant_fps: bool,
    /// Whether viewer requests desktop audio from the host (`true` by default).
    #[serde(default = "default_audio_enabled")]
    pub audio_enabled: bool,
    /// Viewer local playback volume clamped to `{25, 50, 75, 100}` (`100` by default).
    #[serde(default = "default_audio_volume_percent")]
    pub audio_volume_percent: u8,
    /// Host-side preference: mute host local playback while a viewer is connected (`true` by default).
    #[serde(default = "default_host_mute_enabled")]
    pub host_mute_enabled: bool,
    /// Whether the click-through performance OSD is visible (`false` by default).
    #[serde(default)]
    pub osd_enabled: bool,
    /// Free-floating orb X position as normalized basis points (`0..=10000`, `None` = default top-left).
    #[serde(default)]
    pub orb_x_bps: Option<u16>,
    /// Free-floating orb Y position as normalized basis points (`0..=10000`, `None` = default top-left).
    #[serde(default)]
    pub orb_y_bps: Option<u16>,
    /// Optional user-configured custom upper FPS tier (`121..=240`). When `None`,
    /// the floating orb stays compact and never shows a custom FPS slot.
    #[serde(default)]
    pub custom_max_fps: Option<u16>,
    /// Optional user-configured custom upper bitrate tier in Mbps (`51..=200`). When `None`,
    /// the floating orb stays compact and never shows a custom bitrate slot.
    #[serde(default)]
    pub custom_max_bitrate_mbps: Option<u16>,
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
            osd_enabled: false,
            orb_x_bps: None,
            orb_y_bps: None,
            custom_max_fps: None,
            custom_max_bitrate_mbps: None,
        }
    }
}

impl ViewerPrefs {
    pub fn clamp_orb_bps(bps: u16) -> u16 {
        bps.min(10_000)
    }

    pub fn ratio_to_orb_bps(ratio: f32) -> u16 {
        if !ratio.is_finite() {
            return 0;
        }
        (ratio.clamp(0.0, 1.0) * 10_000.0).round() as u16
    }

    pub fn orb_bps_to_ratio(bps: u16) -> f32 {
        f32::from(Self::clamp_orb_bps(bps)) / 10_000.0
    }

    pub fn normalized(mut self) -> Self {
        self.audio_volume_percent = clamp_audio_volume_percent(self.audio_volume_percent);
        self.orb_x_bps = self.orb_x_bps.map(Self::clamp_orb_bps);
        self.orb_y_bps = self.orb_y_bps.map(Self::clamp_orb_bps);
        self.custom_max_fps = normalize_custom_max_fps(self.custom_max_fps);
        self.custom_max_bitrate_mbps =
            normalize_custom_max_bitrate_mbps(self.custom_max_bitrate_mbps);
        self.target_fps = match (self.target_fps, self.custom_max_fps) {
            (TargetFps::Custom(_), Some(custom)) => TargetFps::Custom(custom),
            (TargetFps::Custom(_), None) => TargetFps::Fps120,
            (other, _) => other.normalized(),
        };
        self.max_bitrate = match (self.max_bitrate, self.custom_max_bitrate_mbps) {
            (MaxBitrate::CustomMbps(_), Some(custom)) => MaxBitrate::CustomMbps(custom),
            (MaxBitrate::CustomMbps(_), None) => MaxBitrate::Mbps50,
            (other, _) => other.normalized(),
        };
        self
    }

    /// Projects per-peer custom FPS/bitrate caps onto this copy of viewer prefs
    /// and safely clamps `Custom(_)` back to `120 FPS` / `50M` when the target
    /// peer does not configure a custom upper slot.
    pub fn with_peer_caps(mut self, caps: PeerStreamCaps) -> Self {
        let caps = caps.normalized();
        self.custom_max_fps = caps.custom_max_fps;
        self.custom_max_bitrate_mbps = caps.custom_max_bitrate_mbps;
        self.normalized()
    }

    pub fn stream_settings(self) -> StreamSettings {
        StreamSettings {
            codec: self.codec,
            resolution_cap: self.resolution_cap,
            target_fps: self.target_fps,
            max_bitrate: self.max_bitrate,
            host_display_mode: self.host_display_mode,
            display_id: self.display_id,
            client_monitor_size: None,
            constant_fps: self.constant_fps,
            audio_enabled: self.audio_enabled,
        }
    }

    pub fn with_stream_settings(mut self, settings: StreamSettings) -> Self {
        self.codec = settings.codec;
        self.resolution_cap = settings.resolution_cap;
        self.target_fps = settings.target_fps;
        self.max_bitrate = settings.max_bitrate;
        self.host_display_mode = settings.host_display_mode;
        self.display_id = settings.display_id;
        self.constant_fps = settings.constant_fps;
        self.audio_enabled = settings.audio_enabled;
        self
    }

    pub fn path_in(data_dir: &Path) -> PathBuf {
        data_dir.join(VIEWER_PREFS_FILE_NAME)
    }

    /// Loads preferences from `<data_dir>/desktop-stream-viewer-prefs.json`.
    /// Missing, unreadable, or corrupt files safely fall back to defaults.
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path_in(data_dir);
        let Ok(bytes) = fs::read(&path) else {
            return Self::default();
        };
        serde_json::from_slice::<Self>(&bytes)
            .unwrap_or_default()
            .normalized()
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
    OsdEnabled(bool),
    OrbPosition { x_bps: u16, y_bps: u16 },
    /// Atomically selects the unified resolution choice (`host_display_mode` +
    /// corresponding fallback `resolution_cap`).
    UnifiedResolution(HostDisplayMode),
    CustomMaxFps(Option<u16>),
    CustomMaxBitrateMbps(Option<u16>),
}

impl ViewerPrefsPatch {
    pub fn apply(self, prefs: &mut ViewerPrefs) {
        match self {
            Self::Codec(codec) => prefs.codec = codec,
            Self::ResolutionCap(cap) => prefs.resolution_cap = cap,
            Self::TargetFps(fps) => {
                prefs.target_fps = match (fps, prefs.custom_max_fps) {
                    (TargetFps::Custom(_), Some(custom)) => TargetFps::Custom(custom),
                    (TargetFps::Custom(_), None) => TargetFps::Fps120,
                    (other, _) => other.normalized(),
                };
            }
            Self::MaxBitrate(bitrate) => {
                prefs.max_bitrate = match (bitrate, prefs.custom_max_bitrate_mbps) {
                    (MaxBitrate::CustomMbps(_), Some(custom)) => MaxBitrate::CustomMbps(custom),
                    (MaxBitrate::CustomMbps(_), None) => MaxBitrate::Mbps50,
                    (other, _) => other.normalized(),
                };
            }
            Self::HostDisplayMode(mode) => prefs.host_display_mode = mode,
            Self::UnifiedResolution(mode) => {
                prefs.host_display_mode = mode;
                prefs.resolution_cap = mode.fallback_encode_cap();
            }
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
            Self::OsdEnabled(enabled) => prefs.osd_enabled = enabled,
            Self::OrbPosition { x_bps, y_bps } => {
                prefs.orb_x_bps = Some(ViewerPrefs::clamp_orb_bps(x_bps));
                prefs.orb_y_bps = Some(ViewerPrefs::clamp_orb_bps(y_bps));
            }
            Self::CustomMaxFps(fps) => {
                prefs.custom_max_fps = normalize_custom_max_fps(fps);
                if matches!(prefs.target_fps, TargetFps::Custom(_)) {
                    prefs.target_fps = prefs
                        .custom_max_fps
                        .map(TargetFps::Custom)
                        .unwrap_or(TargetFps::Fps120);
                }
            }
            Self::CustomMaxBitrateMbps(mbps) => {
                prefs.custom_max_bitrate_mbps = normalize_custom_max_bitrate_mbps(mbps);
                if matches!(prefs.max_bitrate, MaxBitrate::CustomMbps(_)) {
                    prefs.max_bitrate = prefs
                        .custom_max_bitrate_mbps
                        .map(MaxBitrate::CustomMbps)
                        .unwrap_or(MaxBitrate::Mbps50);
                }
            }
        }
    }
}

/// Per-peer viewer custom upper FPS/bitrate slots persisted by `NodeId`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerStreamCaps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_max_fps: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_max_bitrate_mbps: Option<u16>,
}

impl PeerStreamCaps {
    pub fn normalized(self) -> Self {
        Self {
            custom_max_fps: normalize_custom_max_fps(self.custom_max_fps),
            custom_max_bitrate_mbps: normalize_custom_max_bitrate_mbps(
                self.custom_max_bitrate_mbps,
            ),
        }
    }

    pub fn is_empty(self) -> bool {
        let n = self.normalized();
        n.custom_max_fps.is_none() && n.custom_max_bitrate_mbps.is_none()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerStreamCapsPatch {
    CustomMaxFps(Option<u16>),
    CustomMaxBitrateMbps(Option<u16>),
}

impl PeerStreamCapsPatch {
    pub fn apply(self, caps: &mut PeerStreamCaps) {
        match self {
            Self::CustomMaxFps(fps) => caps.custom_max_fps = normalize_custom_max_fps(fps),
            Self::CustomMaxBitrateMbps(mbps) => {
                caps.custom_max_bitrate_mbps = normalize_custom_max_bitrate_mbps(mbps);
            }
        }
    }
}

/// Scoped to one panel, independent of the store's durable revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewerPrefsEditId(u64);

/// Overlay only unsettled field changes on the latest published preferences.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewerPrefsEdits {
    next: u64,
    pending: Vec<(ViewerPrefsEditId, ViewerPrefsPatch)>,
}

impl ViewerPrefsEdits {
    pub fn begin(&mut self, patch: ViewerPrefsPatch) -> ViewerPrefsEditId {
        let id = ViewerPrefsEditId(self.next);
        self.next = self.next.wrapping_add(1);
        self.pending.push((id, patch));
        id
    }

    /// Settle on submission rejection, save failure, no-op or success. On
    /// success publish the store snapshot with the completion, not the draft.
    pub fn settle(&mut self, id: ViewerPrefsEditId) {
        self.pending.retain(|(pending, _)| *pending != id);
    }

    pub fn effective(&self, mut saved: ViewerPrefs) -> ViewerPrefs {
        for (_, patch) in &self.pending {
            patch.apply(&mut saved);
        }
        saved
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
    pub at: IssueTime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewerStatus {
    pub phase: ViewerPhase,
    pub codec: Option<Codec>,
    pub encoder: Option<Codec>,
    pub encoder_name: Option<String>,
    pub decoder: Option<Codec>,
    pub decoder_name: Option<String>,
    pub fps: usize,
    pub kbps: usize,
    pub encode_us: Option<u64>,
    pub decode_present_us: Option<u64>,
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
    /// Hardware codecs advertised as supported by the connected host (empty when unknown).
    pub supported_codecs: Vec<Codec>,
    /// Active encoded video stream width reported by `HostReady` / `EpochReset`.
    pub stream_width: Option<u32>,
    /// Active encoded video stream height reported by `HostReady` / `EpochReset`.
    pub stream_height: Option<u32>,
}

impl Default for ViewerStatus {
    fn default() -> Self {
        Self {
            phase: ViewerPhase::default(),
            codec: None,
            encoder: None,
            encoder_name: None,
            decoder: None,
            decoder_name: None,
            fps: 0,
            kbps: 0,
            encode_us: None,
            decode_present_us: None,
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
            supported_codecs: Vec::new(),
            stream_width: None,
            stream_height: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_delta_survives_queue_coalescing_and_retains_sub_unit_carry() {
        let run = |deltas: &[i32]| {
            let mut remainder = InputDeltaRemainder::default();
            let ticks: i32 = deltas
                .iter()
                .map(|&delta| remainder.take_whole(delta))
                .sum();
            (ticks, remainder)
        };
        let notch = 1 << 16;
        for sign in [-1, 1] {
            let n = sign * notch;
            let expected = (sign * 40, InputDeltaRemainder::default());
            assert_eq!(run(&[20 * n, 20 * n]), expected);
            assert_eq!(run(&[40 * n]), expected);
            assert_eq!(run(&[32 * n, 8 * n]), expected);
            assert_eq!(run(&[n / 2, n / 2]), (sign, InputDeltaRemainder::default()));
        }
        assert_eq!(run(&[i32::MIN]).0, -32_768);
        assert_eq!(run(&[i32::MAX, 1]).0, 32_768);
        assert_eq!(run(&[notch / 2, -notch]).0, 0);
    }

    #[test]
    fn video_capture_kinds_round_trip_with_stable_wire_names() {
        for (kind, name) in [
            (VideoCaptureKind::Dxgi, "dxgi"),
            (VideoCaptureKind::MediaProjection, "media_projection"),
            (VideoCaptureKind::ShizukuMirror, "shizuku_mirror"),
            (VideoCaptureKind::LinuxPipeWire, "linux_pipe_wire"),
            (VideoCaptureKind::LinuxX11, "linux_x11"),
        ] {
            let json = serde_json::to_value(kind).unwrap();
            assert_eq!(json, name);
            assert_eq!(
                serde_json::from_value::<VideoCaptureKind>(json).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn volume_clamps_at_each_step_boundary() {
        for (percent, expected) in [
            (0, 25),
            (37, 25),
            (38, 50),
            (62, 50),
            (63, 75),
            (87, 75),
            (88, 100),
            (255, 100),
        ] {
            assert_eq!(clamp_audio_volume_percent(percent), expected, "{percent}%");
        }
        assert_eq!(
            AUDIO_VOLUME_STEPS.map(clamp_audio_volume_percent),
            AUDIO_VOLUME_STEPS
        );
    }

    #[test]
    fn late_audio_pause_never_overrides_an_enabled_viewer() {
        use AudioHostState::*;
        assert_eq!(
            DisabledByViewer.viewer_effect(true),
            ViewerAudioEffect::Ignore
        );
        assert_eq!(
            DisabledByViewer.viewer_effect(false),
            ViewerAudioEffect::Pause
        );
        assert_eq!(
            LinuxPipeWire.viewer_effect(false),
            ViewerAudioEffect::Ignore
        );
        assert_eq!(LinuxPipeWire.viewer_effect(true), ViewerAudioEffect::Resume);
        assert_eq!(
            Unavailable.viewer_effect(true),
            ViewerAudioEffect::Unavailable
        );
    }

    #[test]
    fn reliable_pointer_precedes_absolute_buttons_and_both_scroll_axes() {
        let point = Some((11, 42));
        for action in [
            ViewerEvent::wheel_units(0, 120),
            ViewerEvent::wheel_units(-120, 0),
            ViewerEvent::Button {
                button: MouseButton::Left,
                down: true,
            },
        ] {
            assert!(!action.is_snapshot());
            assert_eq!(
                action.reliable_pointer_before(point),
                Some(ViewerEvent::Pointer { x: 11, y: 42 })
            );
            assert_eq!(action.reliable_pointer_before(None), None);
        }
        assert_eq!(ViewerEvent::KeepAlive.reliable_pointer_before(point), None);
    }

    #[test]
    fn failed_pref_edit_drops_only_its_own_patch_even_at_the_same_revision() {
        let mut edits = ViewerPrefsEdits::default();
        let mut saved = ViewerPrefs::default();
        let first = edits.begin(ViewerPrefsPatch::Vsync(false));
        let second = edits.begin(ViewerPrefsPatch::AudioEnabled(false));
        assert!(!edits.effective(saved).vsync);
        edits.settle(first);
        assert!(edits.effective(saved).vsync);
        assert!(!edits.effective(saved).audio_enabled);
        let retry = edits.begin(ViewerPrefsPatch::Vsync(false));
        edits.settle(first);
        assert!(!edits.effective(saved).vsync);
        edits.settle(second);
        saved.vsync = false;
        edits.settle(retry);
        assert_eq!(edits.effective(saved), saved);
    }

    #[test]
    fn viewer_prefs_preserve_defaults_for_older_json() {
        let defaults = ViewerPrefs::default();
        assert_eq!(defaults.stream_settings(), StreamSettings::default());
        assert!(defaults.vsync);
        assert!(!defaults.hide_floating_button && !defaults.immersive_keys);
        assert!(defaults.host_mute_enabled);
        assert_eq!(defaults.audio_volume_percent, 100);
        assert_eq!(serde_json::from_str::<ViewerPrefs>("{}").unwrap(), defaults);

        let prefs: ViewerPrefs = serde_json::from_str(
            r#"{"codec":"hevc","audio_enabled":false,"audio_volume_percent":62}"#,
        )
        .unwrap();
        assert_eq!(
            prefs.normalized(),
            ViewerPrefs {
                codec: Codec::Hevc,
                audio_enabled: false,
                audio_volume_percent: 50,
                ..defaults
            }
        );
        assert_eq!(
            serde_json::from_slice::<ViewerPrefs>(&serde_json::to_vec(&prefs).unwrap()).unwrap(),
            prefs
        );
        assert_eq!(
            ViewerPrefs::path_in(Path::new("data")),
            Path::new("data").join("desktop-stream-viewer-prefs.json")
        );
    }

    #[test]
    fn viewer_prefs_patches_and_stream_settings_preserve_local_choices() {
        use ViewerPrefsPatch as Patch;

        let defaults = ViewerPrefs::default();
        let mut prefs = defaults;
        Patch::AudioVolumePercent(63).apply(&mut prefs);
        assert_eq!(
            prefs,
            ViewerPrefs {
                audio_volume_percent: 75,
                ..defaults
            }
        );

        for patch in [
            Patch::Codec(Codec::H264),
            Patch::ResolutionCap(EncodeResolutionCap::P1080),
            Patch::TargetFps(TargetFps::Fps120),
            Patch::MaxBitrate(MaxBitrate::Mbps20),
            Patch::HostDisplayMode(HostDisplayMode::UseClient),
            Patch::DisplayId(Some(2)),
            Patch::Vsync(false),
            Patch::HideFloatingButton(true),
            Patch::ImmersiveKeys(true),
            Patch::ConstantFps(true),
            Patch::AudioEnabled(false),
            Patch::HostMuteEnabled(false),
        ] {
            patch.apply(&mut prefs);
        }
        let settings = StreamSettings {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::P1080,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps20,
            host_display_mode: HostDisplayMode::UseClient,
            display_id: Some(2),
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: false,
        };
        assert_eq!(prefs.stream_settings(), settings);
        let local = ViewerPrefs {
            vsync: false,
            hide_floating_button: true,
            immersive_keys: true,
            audio_volume_percent: 75,
            host_mute_enabled: false,
            ..defaults
        };
        assert_eq!(prefs.with_stream_settings(StreamSettings::default()), local);
        assert_eq!(
            local.with_stream_settings(StreamSettings {
                client_monitor_size: Some((1920, 1080)),
                ..settings
            }),
            prefs
        );
    }

    #[test]
    fn viewer_status_keeps_codec_independent_of_encoder_diagnostics() {
        let mut status = ViewerStatus::default();
        assert_eq!(status.phase, ViewerPhase::Closed);
        assert_eq!(status.displays, DisplayTopology::default());
        assert_eq!(status.audio_state, AudioHostState::Unavailable);
        assert!(status.audio_enabled && !status.host_muted);
        assert_eq!(status.audio_volume_percent, 100);
        assert_eq!(status.last_issue_at, None);
        assert_eq!(status.ctrl_alt_del_feedback, None);
        assert_eq!(status.encoder_name, None);
        status.encoder = Some(Codec::Hevc);
        assert_eq!(status.encoder_name, None);
        status.encoder_name = Some("custom-encoder".into());
        assert_eq!(status.encoder, Some(Codec::Hevc));
    }

    #[test]
    fn host_encoder_label_is_utf8_text_in_status_snapshots() {
        let name = format!("{}设备", "a".repeat(60));
        let label = EncoderLabel::new(&name);
        assert_eq!(label.as_str(), &name[..63]);
        let text = serde_json::to_string(&label).unwrap();
        assert_eq!(
            serde_json::from_str::<String>(&text).unwrap(),
            label.as_str()
        );
        assert_eq!(serde_json::from_str::<EncoderLabel>(&text).unwrap(), label);
    }

    #[test]
    fn viewer_prefs_patch_applies_osd_and_clamps_orb_position_bps() {
        let mut prefs = ViewerPrefs::default();
        assert!(!prefs.osd_enabled);
        assert_eq!(prefs.orb_x_bps, None);
        assert_eq!(prefs.orb_y_bps, None);

        ViewerPrefsPatch::OsdEnabled(true).apply(&mut prefs);
        ViewerPrefsPatch::OrbPosition {
            x_bps: 3_456,
            y_bps: 15_000,
        }
        .apply(&mut prefs);
        assert!(prefs.osd_enabled);
        assert_eq!(prefs.orb_x_bps, Some(3_456));
        assert_eq!(prefs.orb_y_bps, Some(10_000));

        let json = serde_json::to_string(&prefs).unwrap();
        let decoded: ViewerPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.normalized(), prefs);
        assert_eq!(ViewerPrefs::ratio_to_orb_bps(0.25), 2_500);
        assert_eq!(ViewerPrefs::ratio_to_orb_bps(-0.5), 0);
        assert_eq!(ViewerPrefs::ratio_to_orb_bps(1.5), 10_000);
        assert!((ViewerPrefs::orb_bps_to_ratio(2_500) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn custom_upper_tiers_normalize_fallback_and_unified_resolution_sync() {
        let mut prefs = ViewerPrefs::default();
        assert_eq!(prefs.custom_max_fps, None);
        assert_eq!(prefs.custom_max_bitrate_mbps, None);

        // Selecting custom tiers without configured upper bounds falls back to standard maxima.
        ViewerPrefsPatch::TargetFps(TargetFps::Custom(160)).apply(&mut prefs);
        ViewerPrefsPatch::MaxBitrate(MaxBitrate::CustomMbps(150)).apply(&mut prefs);
        assert_eq!(prefs.target_fps, TargetFps::Fps120);
        assert_eq!(prefs.max_bitrate, MaxBitrate::Mbps50);

        // Configuring custom upper bounds enables selecting them without auto-overwriting current tier.
        ViewerPrefsPatch::CustomMaxFps(Some(160)).apply(&mut prefs);
        ViewerPrefsPatch::CustomMaxBitrateMbps(Some(150)).apply(&mut prefs);
        assert_eq!(prefs.custom_max_fps, Some(160));
        assert_eq!(prefs.custom_max_bitrate_mbps, Some(150));
        assert_eq!(prefs.target_fps, TargetFps::Fps120);
        assert_eq!(prefs.max_bitrate, MaxBitrate::Mbps50);

        ViewerPrefsPatch::TargetFps(TargetFps::Custom(160)).apply(&mut prefs);
        ViewerPrefsPatch::MaxBitrate(MaxBitrate::CustomMbps(150)).apply(&mut prefs);
        assert_eq!(prefs.target_fps, TargetFps::Custom(160));
        assert_eq!(prefs.max_bitrate, MaxBitrate::CustomMbps(150));

        // Updating custom value while selected tracks the new value; clearing falls back safely.
        ViewerPrefsPatch::CustomMaxFps(Some(240)).apply(&mut prefs);
        ViewerPrefsPatch::CustomMaxBitrateMbps(Some(200)).apply(&mut prefs);
        assert_eq!(prefs.target_fps, TargetFps::Custom(240));
        assert_eq!(prefs.max_bitrate, MaxBitrate::CustomMbps(200));

        ViewerPrefsPatch::CustomMaxFps(None).apply(&mut prefs);
        ViewerPrefsPatch::CustomMaxBitrateMbps(None).apply(&mut prefs);
        assert_eq!(prefs.target_fps, TargetFps::Fps120);
        assert_eq!(prefs.max_bitrate, MaxBitrate::Mbps50);

        // Unified resolution aligns host_display_mode and fallback resolution_cap atomically.
        ViewerPrefsPatch::UnifiedResolution(HostDisplayMode::P1080).apply(&mut prefs);
        assert_eq!(prefs.host_display_mode, HostDisplayMode::P1080);
        assert_eq!(prefs.resolution_cap, EncodeResolutionCap::P1080);
        ViewerPrefsPatch::UnifiedResolution(HostDisplayMode::UseClient).apply(&mut prefs);
        assert_eq!(prefs.host_display_mode, HostDisplayMode::UseClient);
        assert_eq!(prefs.resolution_cap, EncodeResolutionCap::Original);

        // Ordering, PartialEq/Ord consistency & step_up_toward for custom FPS.
        assert!(TargetFps::Fps120 < TargetFps::Custom(160));
        assert_eq!(TargetFps::Custom(100), TargetFps::Custom(121));
        assert_eq!(
            TargetFps::Custom(100).cmp(&TargetFps::Custom(121)),
            std::cmp::Ordering::Equal
        );
        assert_eq!(TargetFps::Custom(160).step_down(), Some(TargetFps::Fps120));
        assert_eq!(
            TargetFps::Fps120.step_up_toward(TargetFps::Custom(160)),
            Some(TargetFps::Custom(160))
        );
        assert_eq!(
            TargetFps::Custom(144).step_up_toward(TargetFps::Custom(240)),
            Some(TargetFps::Custom(240))
        );
        assert_eq!(
            TargetFps::Custom(160).step_up_toward(TargetFps::Custom(160)),
            None
        );
        assert_eq!(MaxBitrate::CustomMbps(150).cap_kbps(), Some(150_000));
        assert_eq!(MaxBitrate::CustomMbps(10), MaxBitrate::CustomMbps(51));
    }
}

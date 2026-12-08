//! Versioned four-channel desktop stream wire protocol, without legacy framing.
use std::io;

use serde::{Deserialize, Serialize};

use crate::{
    data_stream::{DataReader, DataWriter},
    desktop_stream_experiment::cursor_sync::{CursorShape, CursorUpdate},
    native_member_services::DESKTOP_STREAM_DATAGRAM,
};

pub const PROTOCOL_VERSION: u16 = 2;
pub const POINTER_DATAGRAM_BYTES: usize = 18;
pub const MEDIA_HEADER_BYTES: usize = 26;
pub const MEDIA_RESET_BACKLOG: u32 = 0x10;
pub const MEDIA_RESET_KEYFRAME: u32 = 0x11;
pub const MEDIA_RESET_STOPPED: u32 = 0x12;
pub const MEDIA_RESET_SETTINGS: u32 = 0x13;

pub const AUDIO_HEADER_BYTES: usize = 16;
pub const AUDIO_FRAME_HEADER_BYTES: usize = 15;
pub const MAX_AUDIO_FRAME_BYTES: usize = 4096;
pub const AUDIO_FLAG_SILENCE_HEARTBEAT: u8 = 1;
pub const AUDIO_FLAG_DISCONTINUITY: u8 = 2;
const AUDIO_FLAGS_VALID_MASK: u8 = AUDIO_FLAG_SILENCE_HEARTBEAT | AUDIO_FLAG_DISCONTINUITY;
pub const AUDIO_RESET_BACKLOG: u32 = 0x20;
pub const AUDIO_RESET_STOPPED: u32 = 0x21;
pub const AUDIO_RESET_DISABLED: u32 = 0x22;
pub const AUDIO_RESET_DEVICE_CHANGED: u32 = 0x23;

/// Record budget of one host-to-viewer control message. Only `CursorUpdate`
/// needs more than the 4 KiB default: a 256 KiB shape is 342 KiB of base64
/// plus the JSON envelope, below this 384 KiB bounded ceiling.
pub(crate) const HOST_CONTROL_BYTES: usize = 384 * 1024;
pub(crate) const MAX_MEDIA_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_STREAM_WIDTH: u32 = 3840;
pub(crate) const MAX_STREAM_HEIGHT: u32 = 2160;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadySession {
    pub backend: EncoderBackend,
    pub width: u32,
    pub height: u32,
}

/// Choose even hardware-encoder dimensions matching the host display up to `cap`
/// (and never exceeding 4K). Scales down proportionally on the host GPU without
/// changing the host's physical display mode and never upscales.
pub fn encode_dimensions_for_cap(
    display_width: u32,
    display_height: u32,
    cap: EncodeResolutionCap,
) -> io::Result<(u32, u32)> {
    if display_width < 2 || display_height < 2 {
        return Err(invalid("desktop display dimensions must be at least 2x2"));
    }
    let (max_w, max_h) = cap.max_dimensions();
    let max_w = max_w.min(MAX_STREAM_WIDTH);
    let max_h = max_h.min(MAX_STREAM_HEIGHT);
    let (mut width, mut height) = if display_width <= max_w && display_height <= max_h {
        (display_width, display_height)
    } else {
        let scale_w = f64::from(max_w) / f64::from(display_width);
        let scale_h = f64::from(max_h) / f64::from(display_height);
        let scale = scale_w.min(scale_h);
        (
            (f64::from(display_width) * scale).floor() as u32,
            (f64::from(display_height) * scale).floor() as u32,
        )
    };
    width &= !1;
    height &= !1;
    if width < 2 || height < 2 || width > MAX_STREAM_WIDTH || height > MAX_STREAM_HEIGHT {
        return Err(invalid(
            "normalized desktop stream dimensions are out of range",
        ));
    }
    Ok((width, height))
}

/// Choose even hardware-encoder dimensions matching the host display up to 4K,
/// scaling down proportionally only when the physical display exceeds 3840x2160.
#[cfg(any(windows, test))]
pub(crate) fn encode_dimensions(display_width: u32, display_height: u32) -> io::Result<(u32, u32)> {
    encode_dimensions_for_cap(display_width, display_height, EncodeResolutionCap::Original)
}

pub(crate) fn validate_stream_size(width: u32, height: u32) -> io::Result<(u32, u32)> {
    if width < 2
        || height < 2
        || width > MAX_STREAM_WIDTH
        || height > MAX_STREAM_HEIGHT
        || width % 2 != 0
        || height % 2 != 0
    {
        return Err(invalid("desktop stream announced invalid frame dimensions"));
    }
    Ok((width, height))
}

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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientHello {
    pub version: u16,
    pub session_id: u64,
    pub codec: Codec,
    #[serde(default)]
    pub resolution_cap: EncodeResolutionCap,
    #[serde(default)]
    pub target_fps: TargetFps,
    #[serde(default)]
    pub max_bitrate: MaxBitrate,
    #[serde(default)]
    pub host_display_mode: HostDisplayMode,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default)]
    pub client_monitor_size: Option<(u32, u32)>,
    #[serde(default)]
    pub constant_fps: bool,
    #[serde(default = "default_audio_enabled")]
    pub audio_enabled: bool,
}

impl ClientHello {
    pub fn stream_settings(&self) -> StreamSettings {
        StreamSettings {
            codec: self.codec,
            resolution_cap: self.resolution_cap,
            target_fps: self.target_fps,
            max_bitrate: self.max_bitrate,
            host_display_mode: self.host_display_mode,
            display_id: self.display_id,
            client_monitor_size: self.client_monitor_size,
            constant_fps: self.constant_fps,
            audio_enabled: self.audio_enabled,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostReady {
    pub version: u16,
    pub session_id: u64,
    pub media_epoch: u64,
    pub codec: Codec,
    pub backend: EncoderBackend,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub displays: Vec<DisplayDescriptor>,
    #[serde(default)]
    pub active_display_id: Option<u32>,
    #[serde(default)]
    pub mode_notice: Option<String>,
    /// Initial host audio availability / loopback mode.
    #[serde(default)]
    pub audio_state: AudioHostState,
    /// Initial audio stream epoch (`0` when audio is unavailable or paused).
    #[serde(default)]
    pub audio_epoch: u64,
    /// Whether host local audio playback is currently muted.
    #[serde(default)]
    pub host_muted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostHandshake {
    Ready(HostReady),
    Rejected { issue: StreamIssue, detail: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewerControl {
    Presented {
        media_epoch: u64,
        sequence: u64,
    },
    RequestKeyframe {
        media_epoch: u64,
        reason: KeyframeReason,
    },
    UpdateSettings {
        #[serde(default)]
        codec: Option<Codec>,
        #[serde(default)]
        resolution_cap: Option<EncodeResolutionCap>,
        #[serde(default)]
        target_fps: Option<TargetFps>,
        #[serde(default)]
        max_bitrate: Option<MaxBitrate>,
        #[serde(default)]
        host_display_mode: Option<HostDisplayMode>,
        #[serde(default)]
        display_id: Option<u32>,
        #[serde(default)]
        client_monitor_size: Option<(u32, u32)>,
        #[serde(default)]
        constant_fps: Option<bool>,
        #[serde(default)]
        audio_enabled: Option<bool>,
    },
    PointerFallback {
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
    /// Ask the Windows host to trigger the Secure Attention Sequence (`Ctrl+Alt+Del`).
    SendCtrlAltDel,
    KeepAlive,
}

impl HostControl {
    pub(crate) fn cursor(update: CursorUpdate) -> Self {
        Self::CursorUpdate {
            visible: update.visible,
            shape: update.shape,
            clear_shape: update.clear_shape,
        }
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostControl {
    MediaReset {
        media_epoch: u64,
        reason: MediaResetReason,
        #[serde(default)]
        codec: Option<Codec>,
        #[serde(default)]
        backend: Option<EncoderBackend>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
    },
    KeepAlive,
    /// Host pointer visibility and, when it changed, the hardware pointer
    /// shape. Carried over the control stream so it never waits behind video.
    CursorUpdate {
        visible: bool,
        #[serde(default)]
        shape: Option<CursorShape>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clear_shape: bool,
    },
    /// Host display topology or host display mode changed.
    DisplaysUpdated {
        displays: Vec<DisplayDescriptor>,
        #[serde(default)]
        active_display_id: Option<u32>,
        #[serde(default)]
        mode_notice: Option<String>,
    },
    /// Audio stream epoch reset — completely independent from video `MediaReset`.
    AudioReset {
        audio_epoch: u64,
        reason: AudioResetReason,
    },
    /// Mid-session host audio availability or local-mute transition without touching video.
    AudioState {
        state: AudioHostState,
        host_muted: bool,
    },
    /// Non-fatal result of a viewer `SendCtrlAltDel` request.
    CtrlAltDelResult {
        outcome: CtrlAltDelOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Error {
        issue: StreamIssue,
        detail: String,
    },
}

/// 18-byte pointer-motion QUIC DATAGRAM (`b"DS"`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerDatagram {
    pub session_id: u64,
    pub motion_seq: u32,
    pub x: u16,
    pub y: u16,
}

impl PointerDatagram {
    pub fn encode(self) -> [u8; POINTER_DATAGRAM_BYTES] {
        let mut bytes = [0u8; POINTER_DATAGRAM_BYTES];
        bytes[..2].copy_from_slice(&DESKTOP_STREAM_DATAGRAM);
        bytes[2..10].copy_from_slice(&self.session_id.to_be_bytes());
        bytes[10..14].copy_from_slice(&self.motion_seq.to_be_bytes());
        bytes[14..16].copy_from_slice(&self.x.to_be_bytes());
        bytes[16..18].copy_from_slice(&self.y.to_be_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != POINTER_DATAGRAM_BYTES || bytes[..2] != DESKTOP_STREAM_DATAGRAM {
            return None;
        }
        let session_id = u64::from_be_bytes(bytes[2..10].try_into().ok()?);
        let motion_seq = u32::from_be_bytes(bytes[10..14].try_into().ok()?);
        if session_id == 0 || motion_seq == 0 {
            return None;
        }
        Some(Self {
            session_id,
            motion_seq,
            x: u16::from_be_bytes(bytes[14..16].try_into().ok()?),
            y: u16::from_be_bytes(bytes[16..18].try_into().ok()?),
        })
    }
}

/// 26-byte header prefixed to every `MemberService::DesktopStreamMedia` stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaHeader {
    pub session_id: u64,
    pub media_epoch: u64,
    pub codec: Codec,
    pub backend: EncoderBackend,
    pub width: u32,
    pub height: u32,
}

impl MediaHeader {
    pub fn encode(self) -> io::Result<[u8; MEDIA_HEADER_BYTES]> {
        if self.session_id == 0 || self.media_epoch == 0 {
            return Err(invalid("desktop media header requires non-zero session and epoch"));
        }
        let (width, height) = validate_stream_size(self.width, self.height)?;
        let mut bytes = [0u8; MEDIA_HEADER_BYTES];
        bytes[..8].copy_from_slice(&self.session_id.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.media_epoch.to_be_bytes());
        bytes[16] = self.codec as u8;
        bytes[17] = self.backend as u8;
        bytes[18..22].copy_from_slice(&width.to_be_bytes());
        bytes[22..26].copy_from_slice(&height.to_be_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8; MEDIA_HEADER_BYTES]) -> io::Result<Self> {
        let session_id = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let media_epoch = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
        if session_id == 0 || media_epoch == 0 {
            return Err(invalid("desktop media header requires non-zero session and epoch"));
        }
        let codec = Codec::from_wire(bytes[16])
            .ok_or_else(|| invalid("unknown desktop stream codec in media header"))?;
        let backend = EncoderBackend::from_wire(bytes[17])
            .ok_or_else(|| invalid("unknown desktop encoder backend in media header"))?;
        let width = u32::from_be_bytes(bytes[18..22].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[22..26].try_into().unwrap());
        let (width, height) = validate_stream_size(width, height)?;
        Ok(Self {
            session_id,
            media_epoch,
            codec,
            backend,
            width,
            height,
        })
    }
}

/// 16-byte header prefixed to every `MemberService::DesktopStreamAudio` stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioStreamHeader {
    pub session_id: u64,
    pub audio_epoch: u64,
}

impl AudioStreamHeader {
    pub fn encode(self) -> io::Result<[u8; AUDIO_HEADER_BYTES]> {
        if self.session_id == 0 || self.audio_epoch == 0 {
            return Err(invalid(
                "desktop audio header requires non-zero session and epoch",
            ));
        }
        let mut bytes = [0u8; AUDIO_HEADER_BYTES];
        bytes[..8].copy_from_slice(&self.session_id.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.audio_epoch.to_be_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8; AUDIO_HEADER_BYTES]) -> io::Result<Self> {
        let session_id = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let audio_epoch = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
        if session_id == 0 || audio_epoch == 0 {
            return Err(invalid(
                "desktop audio header requires non-zero session and epoch",
            ));
        }
        Ok(Self {
            session_id,
            audio_epoch,
        })
    }
}

/// One framed Opus packet or silence heartbeat sent on `MemberService::DesktopStreamAudio`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioFrame {
    pub seq: u32,
    pub timestamp_us: u64,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl AudioFrame {
    pub fn opus(seq: u32, timestamp_us: u64, payload: Vec<u8>) -> Self {
        Self {
            seq,
            timestamp_us,
            flags: 0,
            payload,
        }
    }

    pub fn silence_heartbeat(seq: u32, timestamp_us: u64) -> Self {
        Self {
            seq,
            timestamp_us,
            flags: AUDIO_FLAG_SILENCE_HEARTBEAT,
            payload: Vec::new(),
        }
    }

    pub fn is_silence_heartbeat(&self) -> bool {
        (self.flags & AUDIO_FLAG_SILENCE_HEARTBEAT) != 0
    }

    pub fn is_discontinuity(&self) -> bool {
        (self.flags & AUDIO_FLAG_DISCONTINUITY) != 0
    }

    pub fn validate(&self) -> io::Result<()> {
        if (self.flags & !AUDIO_FLAGS_VALID_MASK) != 0 {
            return Err(invalid("unknown desktop audio frame flags"));
        }
        if self.is_silence_heartbeat() {
            if !self.payload.is_empty() {
                return Err(invalid("desktop audio silence heartbeat must have empty payload"));
            }
            return Ok(());
        }
        if !(1..=MAX_AUDIO_FRAME_BYTES).contains(&self.payload.len()) {
            return Err(invalid("desktop audio frame payload length out of range"));
        }
        Ok(())
    }

    pub fn encode_header(&self) -> io::Result<[u8; AUDIO_FRAME_HEADER_BYTES]> {
        self.validate()?;
        let mut header = [0u8; AUDIO_FRAME_HEADER_BYTES];
        header[..2].copy_from_slice(&(self.payload.len() as u16).to_be_bytes());
        header[2..6].copy_from_slice(&self.seq.to_be_bytes());
        header[6..14].copy_from_slice(&self.timestamp_us.to_be_bytes());
        header[14] = self.flags;
        Ok(header)
    }

    pub fn decode_header(bytes: &[u8; AUDIO_FRAME_HEADER_BYTES]) -> io::Result<(u32, u64, u8, usize)> {
        let length = u16::from_be_bytes(bytes[..2].try_into().unwrap()) as usize;
        let seq = u32::from_be_bytes(bytes[2..6].try_into().unwrap());
        let timestamp_us = u64::from_be_bytes(bytes[6..14].try_into().unwrap());
        let flags = bytes[14];
        if (flags & !AUDIO_FLAGS_VALID_MASK) != 0 {
            return Err(invalid("unknown desktop audio frame flags"));
        }
        let is_silence = (flags & AUDIO_FLAG_SILENCE_HEARTBEAT) != 0;
        if is_silence {
            if length != 0 {
                return Err(invalid("desktop audio silence heartbeat must have empty payload"));
            }
            return Ok((seq, timestamp_us, flags, 0));
        }
        if !(1..=MAX_AUDIO_FRAME_BYTES).contains(&length) {
            return Err(invalid("desktop audio frame payload length out of range"));
        }
        Ok((seq, timestamp_us, flags, length))
    }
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
        [EncoderBackend::Amf, EncoderBackend::Nvenc, EncoderBackend::Qsv]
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

// Only registered hardware implementations (AMF, NVENC, QSV) may advertise
// readiness. Software encoders are rejected.
pub(crate) fn validate_hardware_encoder(
    codec: Codec,
    implementation: &str,
    width: u32,
    height: u32,
) -> io::Result<ReadySession> {
    let backend = codec.hardware_encoder_backend(implementation).ok_or_else(|| {
        invalid("desktop encoder is not a supported hardware implementation")
    })?;
    let (width, height) = validate_stream_size(width, height)?;
    Ok(ReadySession {
        backend,
        width,
        height,
    })
}

pub(crate) fn validate_host_ready(
    expected_session_id: u64,
    expected_codec: Codec,
    ready: &HostReady,
) -> io::Result<ReadySession> {
    if ready.version != PROTOCOL_VERSION {
        return Err(invalid("unsupported desktop stream protocol version"));
    }
    if ready.session_id != expected_session_id || ready.media_epoch == 0 {
        return Err(invalid("desktop stream ready header mismatched session"));
    }
    if ready.codec != expected_codec {
        return Err(invalid("desktop stream announced a different codec"));
    }
    let (width, height) = validate_stream_size(ready.width, ready.height)?;
    Ok(ReadySession {
        backend: ready.backend,
        width,
        height,
    })
}

#[cfg(any(windows, test))]
pub(crate) fn validate_decoder(
    codec: Codec,
    actual: Codec,
    name: &str,
    surface: &str,
) -> io::Result<()> {
    if actual != codec
        || name != codec.hardware_decoder_name()
        || !(surface == "d3d11" || surface.starts_with("d3d11/"))
    {
        return Err(invalid(
            "desktop decoder is not the requested hardware implementation",
        ));
    }
    Ok(())
}

pub(crate) fn validate_first(codec: Codec, frame: &Frame) -> io::Result<()> {
    if !frame.random_access
        || !match codec {
            Codec::H264 | Codec::Hevc => annex_b_first(codec, &frame.data),
            Codec::Av1 => av1_first(&frame.data),
        }
    {
        return Err(invalid(
            "desktop stream must begin with a keyframe and matching codec initialization headers",
        ));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn annex_b_first(codec: Codec, mut bytes: &[u8]) -> bool {
    let mut headers = 0;
    while let Some(nal) = bytes
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| bytes.strip_prefix(&[0, 0, 1]))
    {
        let next = nal
            .windows(3)
            .position(|prefix| prefix == [0, 0, 1])
            .map_or(nal.len(), |pos| {
                if pos > 0 && nal[pos - 1] == 0 {
                    pos - 1
                } else {
                    pos
                }
            });
        let (unit, remaining) = nal.split_at(next);
        bytes = remaining;
        let Some(&first) = unit.first().filter(|first| **first & 0x80 == 0) else {
            return false;
        };
        match codec {
            Codec::H264 if unit.len() >= 2 => match first & 0x1f {
                7 => headers |= 1,
                8 if headers == 1 => headers |= 2,
                5 => return headers == 3,
                1..=4 => return false,
                _ => {}
            },
            Codec::Hevc if unit.len() >= 3 && unit[1] & 7 != 0 => match (first >> 1) & 0x3f {
                32 => headers |= 1,
                33 if headers == 1 => headers |= 2,
                34 if headers == 3 => headers |= 4,
                16..=21 => return headers == 7,
                0..=31 => return false,
                _ => {}
            },
            _ => return false,
        }
    }
    false
}

fn av1_first(mut bytes: &[u8]) -> bool {
    let mut reduced_header = None;
    while let Some((&header, rest)) = bytes.split_first() {
        // Forbidden and reserved bits are zero; low-overhead OBUs carry sizes.
        if header & 0x83 != 2 {
            return false;
        }
        let Some(rest) = rest.get(usize::from(header & 4 != 0)..) else {
            return false;
        };
        let Some((size, data)) = obu_size(rest) else {
            return false;
        };
        let Some(payload) = data.get(..size) else {
            return false;
        };
        bytes = &data[size..];
        match (header >> 3) & 15 {
            1 => {
                let Some(&sequence) = payload.first() else {
                    return false;
                };
                reduced_header = Some(sequence & 0x08 != 0);
            }
            3 | 6 => {
                if let (Some(reduced), Some(&frame)) = (reduced_header, payload.first()) {
                    // In non-reduced streams the leading bits are show_existing_frame
                    // and frame_type. Do not treat an intra-only/inter frame as a key.
                    return reduced || frame & 0xe0 == 0;
                }
                return false;
            }
            _ => {}
        }
    }
    false
}

fn obu_size(mut bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut length = 0u64;
    for shift in (0..56).step_by(7) {
        let (&part, rest) = bytes.split_first()?;
        bytes = rest;
        length |= u64::from(part & 0x7f) << shift;
        if part & 0x80 == 0 {
            return Some((usize::try_from(length).ok()?, bytes));
        }
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub sequence: u64,
    /// Sender monotonic capture time, relative to this session's origin.
    pub capture_us: u64,
    pub random_access: bool,
    pub data: Vec<u8>,
}

pub(crate) async fn write_media_header(
    out: &mut DataWriter,
    header: &MediaHeader,
) -> io::Result<()> {
    let bytes = header.encode()?;
    out.write_raw(&bytes).await
}

pub(crate) async fn read_media_header(input: &mut DataReader) -> io::Result<MediaHeader> {
    let mut bytes = [0u8; MEDIA_HEADER_BYTES];
    input.read_raw_exact(&mut bytes).await?;
    MediaHeader::decode(&bytes)
}

pub(crate) async fn write_media_frame(out: &mut DataWriter, frame: &Frame) -> io::Result<()> {
    if !(1..=MAX_MEDIA_FRAME_BYTES).contains(&frame.data.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "desktop frame length out of range",
        ));
    }
    let mut header = [0u8; 21];
    header[..4].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());
    header[4..12].copy_from_slice(&frame.sequence.to_be_bytes());
    header[12..20].copy_from_slice(&frame.capture_us.to_be_bytes());
    header[20] = u8::from(frame.random_access);
    out.write_raw(&header).await?;
    out.write_raw(&frame.data).await
}

#[cfg(test)]
pub(crate) async fn read_media_frame(input: &mut DataReader) -> io::Result<Option<Frame>> {
    let mut header = [0u8; 21];
    if !input.read_raw_or_eof(&mut header).await? {
        return Ok(None);
    }
    let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
    if !(1..=MAX_MEDIA_FRAME_BYTES).contains(&length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "desktop frame length out of range",
        ));
    }
    if header[20] > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid desktop frame header",
        ));
    }
    let mut data = vec![0; length];
    input.read_raw_exact(&mut data).await?;
    Ok(Some(Frame {
        sequence: u64::from_be_bytes(header[4..12].try_into().unwrap()),
        capture_us: u64::from_be_bytes(header[12..20].try_into().unwrap()),
        random_access: header[20] != 0,
        data,
    }))
}

pub(crate) async fn write_audio_header(
    out: &mut DataWriter,
    header: &AudioStreamHeader,
) -> io::Result<()> {
    let bytes = header.encode()?;
    out.write_raw(&bytes).await
}

pub(crate) async fn read_audio_header(input: &mut DataReader) -> io::Result<AudioStreamHeader> {
    let mut bytes = [0u8; AUDIO_HEADER_BYTES];
    input.read_raw_exact(&mut bytes).await?;
    AudioStreamHeader::decode(&bytes)
}

pub(crate) async fn write_audio_frame(out: &mut DataWriter, frame: &AudioFrame) -> io::Result<()> {
    let header = frame.encode_header()?;
    out.write_raw(&header).await?;
    if !frame.payload.is_empty() {
        out.write_raw(&frame.payload).await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn read_audio_frame(input: &mut DataReader) -> io::Result<Option<AudioFrame>> {
    let mut header = [0u8; AUDIO_FRAME_HEADER_BYTES];
    if !input.read_raw_or_eof(&mut header).await? {
        return Ok(None);
    }
    let (seq, timestamp_us, flags, length) = AudioFrame::decode_header(&header)?;
    let mut payload = vec![0u8; length];
    if length > 0 {
        input.read_raw_exact(&mut payload).await?;
    }
    Ok(Some(AudioFrame {
        seq,
        timestamp_us,
        flags,
        payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_stream::DataStream;

    #[test]
    fn desktop_stream_validates_hardware_codec_and_first_random_access_unit() {
        for (codec, name, expected_backend) in [
            (Codec::H264, "h264_amf", EncoderBackend::Amf),
            (Codec::Hevc, "hevc_amf", EncoderBackend::Amf),
            (Codec::Av1, "av1_amf", EncoderBackend::Amf),
            (Codec::H264, "h264_nvenc", EncoderBackend::Nvenc),
            (Codec::Hevc, "hevc_nvenc", EncoderBackend::Nvenc),
            (Codec::Av1, "av1_nvenc", EncoderBackend::Nvenc),
            (Codec::H264, "h264_qsv", EncoderBackend::Qsv),
            (Codec::Hevc, "hevc_qsv", EncoderBackend::Qsv),
            (Codec::Av1, "av1_qsv", EncoderBackend::Qsv),
        ] {
            let ready = validate_hardware_encoder(codec, name, 2560, 1440).unwrap();
            assert_eq!(
                ready,
                ReadySession {
                    backend: expected_backend,
                    width: 2560,
                    height: 1440,
                }
            );
            let wire = HostReady {
                version: PROTOCOL_VERSION,
                session_id: 42,
                media_epoch: 1,
                codec,
                backend: ready.backend,
                width: ready.width,
                height: ready.height,
                displays: Vec::new(),
                active_display_id: None,
                mode_notice: None,
                audio_state: AudioHostState::ProcessLoopback,
                audio_epoch: 1,
                host_muted: true,
            };
            assert_eq!(validate_host_ready(42, codec, &wire).unwrap(), ready);
            assert_eq!(ready.backend.implementation_name(codec), name);
        }
        assert_eq!(encode_dimensions(1920, 1080).unwrap(), (1920, 1080));
        assert_eq!(encode_dimensions(2560, 1440).unwrap(), (2560, 1440));
        assert_eq!(encode_dimensions(3072, 1920).unwrap(), (3072, 1920));
        assert_eq!(encode_dimensions(3840, 2160).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(5120, 2880).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(1365, 767).unwrap(), (1364, 766));
        assert!(encode_dimensions(0, 1080).is_err());

        // EncodeResolutionCap downscales proportionally and never upscales.
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::Original).unwrap(),
            (3840, 2160)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P1440).unwrap(),
            (2560, 1440)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P1080).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P720).unwrap(),
            (1280, 720)
        );
        assert_eq!(
            encode_dimensions_for_cap(3072, 1920, EncodeResolutionCap::P1080).unwrap(),
            (1728, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(2560, 1080, EncodeResolutionCap::P1080).unwrap(),
            (1920, 810)
        );
        // Never upscale smaller physical displays.
        assert_eq!(
            encode_dimensions_for_cap(1920, 1080, EncodeResolutionCap::P1440).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(1280, 720, EncodeResolutionCap::P1080).unwrap(),
            (1280, 720)
        );

        let defaults = StreamSettings::with_codec(Codec::Av1);
        assert_eq!(defaults.resolution_cap, EncodeResolutionCap::Original);
        assert_eq!(defaults.target_fps, TargetFps::Fps60);
        assert_eq!(defaults.max_bitrate, MaxBitrate::Mbps10);
        assert_eq!(TargetFps::Fps120.step_down(), Some(TargetFps::Fps60));
        assert_eq!(TargetFps::Fps60.step_down(), Some(TargetFps::Fps30));
        assert_eq!(TargetFps::Fps30.step_down(), None);
        assert_eq!(TargetFps::Fps30.step_up(), Some(TargetFps::Fps60));
        assert_eq!(TargetFps::Fps60.step_up(), Some(TargetFps::Fps120));
        assert_eq!(TargetFps::Fps120.step_up(), None);
        assert_eq!(MaxBitrate::Auto.cap_kbps(), None);
        assert_eq!(MaxBitrate::Mbps10.cap_kbps(), Some(10_000));
        assert_eq!(MaxBitrate::Mbps50.cap_kbps(), Some(50_000));

        let ready = HostReady {
            version: PROTOCOL_VERSION,
            session_id: 7,
            media_epoch: 1,
            codec: Codec::Av1,
            backend: EncoderBackend::Amf,
            width: 3072,
            height: 1920,
            displays: Vec::new(),
            active_display_id: None,
            mode_notice: None,
            audio_state: AudioHostState::Unavailable,
            audio_epoch: 0,
            host_muted: false,
        };
        assert_eq!(PROTOCOL_VERSION, 2);
        assert!(validate_host_ready(7, Codec::Hevc, &ready).is_err());
        assert!(validate_host_ready(8, Codec::Av1, &ready).is_err());
        let v1_version = HostReady { version: 1, ..ready.clone() };
        assert!(validate_host_ready(7, Codec::Av1, &v1_version).is_err());
        let bad_version = HostReady { version: 99, ..ready.clone() };
        assert!(validate_host_ready(7, Codec::Av1, &bad_version).is_err());
        let bad_epoch = HostReady { media_epoch: 0, ..ready.clone() };
        assert!(validate_host_ready(7, Codec::Av1, &bad_epoch).is_err());
        let odd_width = HostReady { width: 1921, ..ready };
        assert!(validate_host_ready(7, Codec::Av1, &odd_width).is_err());

        for rejected in [
            "libx264",
            "libx265",
            "libaom-av1",
            "libsvtav1",
            "libopenh264",
            "hevc_nvenc",
        ] {
            assert!(validate_hardware_encoder(Codec::H264, rejected, 1920, 1080).is_err());
        }
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "d3d11/nv12").is_ok());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "yuv420p").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "libdav1d", "d3d11").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::H264, "av1/d3d11va", "d3d11").is_err());

        let data = [
            (
                Codec::H264,
                &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1][..],
                &[0, 0, 1, 0x65, 1][..],
            ),
            (
                Codec::Hevc,
                &[
                    0, 0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1,
                    0x28, 1, 1,
                ][..],
                &[0, 0, 1, 0x28, 1, 1][..],
            ),
            (
                Codec::Av1,
                &[0x12, 0, 0x0a, 1, 4, 0x32, 1, 0x10][..],
                &[0x32, 1, 0x10][..],
            ),
        ];
        for (codec, valid, no_init) in data {
            let mut frame = Frame {
                sequence: 0,
                capture_us: 0,
                random_access: true,
                data: valid.to_vec(),
            };
            for (requested, ..) in data {
                assert_eq!(
                    validate_first(requested, &frame).is_ok(),
                    requested == codec
                );
            }
            frame.random_access = false;
            assert!(validate_first(codec, &frame).is_err());
            frame.random_access = true;
            frame.data = no_init.to_vec();
            assert!(validate_first(codec, &frame).is_err());
        }
        let false_key_flag = Frame {
            sequence: 0,
            capture_us: 0,
            random_access: true,
            data: vec![0x0a, 1, 0, 0x32, 1, 0x20],
        };
        assert!(validate_first(Codec::Av1, &false_key_flag).is_err());
    }

    #[test]
    fn pointer_datagram_uses_exact_18_byte_binary_layout() {
        let packet = PointerDatagram {
            session_id: 0x0102_0304_0506_0708,
            motion_seq: 0x1122_3344,
            x: 0x5566,
            y: 0x7788,
        };
        let encoded = packet.encode();
        assert_eq!(encoded.len(), POINTER_DATAGRAM_BYTES);
        assert_eq!(
            encoded,
            *b"DS\x01\x02\x03\x04\x05\x06\x07\x08\x11\x22\x33\x44\x55\x66\x77\x88"
        );
        assert_eq!(PointerDatagram::decode(&encoded), Some(packet));
        assert_eq!(PointerDatagram::decode(&encoded[..17]), None);
        let mut wrong_tag = encoded;
        wrong_tag[1] = b'I';
        assert_eq!(PointerDatagram::decode(&wrong_tag), None);
        let zero_seq = PointerDatagram { motion_seq: 0, ..packet }.encode();
        assert_eq!(PointerDatagram::decode(&zero_seq), None);
        let zero_session = PointerDatagram { session_id: 0, ..packet }.encode();
        assert_eq!(PointerDatagram::decode(&zero_session), None);
    }

    #[tokio::test]
    async fn media_header_and_frames_round_trip_and_reject_invalid_data() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let (client, mut server_read, mut server_write) = DataStream::local(4096);
            let (mut writer, mut reader) = client.split();
            let header = MediaHeader {
                session_id: 99,
                media_epoch: 3,
                codec,
                backend: EncoderBackend::Nvenc,
                width: 1920,
                height: 1080,
            };
            let frame = Frame {
                sequence: 35,
                capture_us: 82913,
                random_access: true,
                data: vec![1, 0, 0, 9],
            };
            write_media_header(&mut writer, &header).await.unwrap();
            write_media_frame(&mut writer, &frame).await.unwrap();
            writer.finish().unwrap();

            let mut wire = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::shutdown(&mut server_write)
                .await
                .unwrap();

            assert_eq!(read_media_header(&mut reader).await.unwrap(), header);
            assert_eq!(read_media_frame(&mut reader).await.unwrap(), Some(frame));
            assert_eq!(read_media_frame(&mut reader).await.unwrap(), None);
        }

        // Oversized frame rejected
        let (client, _server_read, mut server_write) = DataStream::local(256);
        let (_, mut reader) = client.split();
        let mut bad = [0u8; 21];
        bad[..4].copy_from_slice(&((MAX_MEDIA_FRAME_BYTES + 1) as u32).to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &bad)
            .await
            .unwrap();
        assert_eq!(
            read_media_frame(&mut reader).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Truncated frame rejected
        let (client, _server_read, mut server_write) = DataStream::local(256);
        let (_, mut reader) = client.split();
        let mut truncated = [0u8; 21];
        truncated[..4].copy_from_slice(&4u32.to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &truncated)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        assert_eq!(
            read_media_frame(&mut reader).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn cursor_update_uses_the_bounded_control_budget() {
        use crate::desktop_stream_experiment::cursor_sync::CursorShapeKind;

        let shape = CursorShape {
            kind: CursorShapeKind::MaskedColor,
            width: 96,
            height: 96,
            pitch: 384,
            hotspot_x: 3,
            hotspot_y: 4,
            data: (0..96 * 96 * 4).map(|i| (i % 251) as u8).collect(),
        };
        assert!(CursorUpdate::fits_wire(&shape));
        let message = HostControl::cursor(CursorUpdate::new(true, Some(shape.clone())));
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["type"], "cursor_update");
        assert_eq!(json["shape"]["format"], "masked_color");

        let (client, mut server_read, mut server_write) = DataStream::local(256 * 1024);
        let (mut writer, mut reader) = client.split();
        assert!(writer.write_control(&message).await.is_err());
        writer
            .write_control_limited(&message, HOST_CONTROL_BYTES)
            .await
            .unwrap();
        writer.finish().unwrap();
        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        assert!(reader.read_control::<HostControl>().await.is_err());
        let (client, mut server_read, mut server_write) = DataStream::local(256 * 1024);
        let (mut writer, mut reader) = client.split();
        writer
            .write_control_limited(&message, HOST_CONTROL_BYTES)
            .await
            .unwrap();
        writer.finish().unwrap();
        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        let back: HostControl = reader.read_control_limited(HOST_CONTROL_BYTES).await.unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn ctrl_alt_del_control_messages_roundtrip_json() {
        let req = ViewerControl::SendCtrlAltDel;
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["type"], "send_ctrl_alt_del");
        assert_eq!(
            serde_json::from_value::<ViewerControl>(req_json).unwrap(),
            ViewerControl::SendCtrlAltDel
        );

        for (outcome, expected_outcome, detail) in [
            (CtrlAltDelOutcome::Sent, "sent", None),
            (
                CtrlAltDelOutcome::PolicyBlocked,
                "policy_blocked",
                Some("SoftwareSASGeneration disabled".to_owned()),
            ),
            (
                CtrlAltDelOutcome::Unavailable,
                "unavailable",
                Some("non-windows host".to_owned()),
            ),
        ] {
            let msg = HostControl::CtrlAltDelResult {
                outcome,
                detail: detail.clone(),
            };
            let value = serde_json::to_value(&msg).unwrap();
            assert_eq!(value["type"], "ctrl_alt_del_result");
            assert_eq!(value["outcome"], expected_outcome);
            if detail.is_none() {
                assert!(value.get("detail").is_none());
            } else {
                assert_eq!(value["detail"].as_str(), detail.as_deref());
            }
            let decoded: HostControl = serde_json::from_value(value).unwrap();
            assert_eq!(decoded, msg);
        }
    }
}

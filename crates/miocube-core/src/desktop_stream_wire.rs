//! Versioned four-channel desktop stream wire protocol, without legacy framing.
use std::io;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 3;
pub const HELLO_BYTES: usize = 16 * 1024;
pub const VIEWER_CONTROL_BYTES: usize = 4096;
pub const DESKTOP_STREAM_DATAGRAM: [u8; 2] = *b"DS";
pub const POINTER_DATAGRAM_BYTES: usize = 56;
pub const MAX_DATAGRAM_BYTES: usize = 149;
pub const MEDIA_FRAME_HEADER_BYTES: usize = 21;
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
pub const AUDIO_FRAME_MS: u32 = 20;
pub const AUDIO_FRAME_SAMPLES_PER_CH: usize = 960;
pub const AUDIO_DEFAULT_BITRATE_BPS: u32 = 128_000;
pub const MEDIA_HEADER_BYTES: usize = 25;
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
pub const HOST_CONTROL_BYTES: usize = 384 * 1024;
pub const MAX_MEDIA_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub use miocube_types::desktop_stream::{
    AudioCaptureKind, AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome,
    DisplayDescriptor, DisplayTopology, EncodeResolutionCap, HostDisplayMode, InputCapabilities,
    KeyframeReason, MAX_CONTACTS, MAX_TEXT_BYTES, MaxBitrate, MediaResetReason, MouseButton,
    Rotation, StreamIssue, StreamSettings, TargetFps, TextCommit, TouchContact, TouchFrame,
    TouchPhase, TouchTool, VideoCaptureKind, ViewerAudioEffect, ViewerEvent, decimal,
};
use miocube_types::desktop_stream::{MAX_STREAM_HEIGHT, MAX_STREAM_WIDTH};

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
    let (long, short) = cap.max_dimensions();
    let (max_w, max_h) = if display_width >= display_height {
        (long, short)
    } else {
        (short, long)
    };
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
    if width < 2
        || height < 2
        || width.max(height) > MAX_STREAM_WIDTH
        || width.min(height) > MAX_STREAM_HEIGHT
    {
        return Err(invalid(
            "normalized desktop stream dimensions are out of range",
        ));
    }
    Ok((width, height))
}

/// Choose even hardware-encoder dimensions matching the host display up to 4K,
/// scaling down proportionally only when the physical display exceeds 3840x2160.
pub fn encode_dimensions(display_width: u32, display_height: u32) -> io::Result<(u32, u32)> {
    encode_dimensions_for_cap(display_width, display_height, EncodeResolutionCap::Original)
}

pub fn validate_stream_size(width: u32, height: u32) -> io::Result<(u32, u32)> {
    if width < 2
        || height < 2
        || width.max(height) > MAX_STREAM_WIDTH
        || width.min(height) > MAX_STREAM_HEIGHT
        || width % 2 != 0
        || height % 2 != 0
    {
        return Err(invalid("desktop stream announced invalid frame dimensions"));
    }
    Ok((width, height))
}

/// One hardware-qualified startup combination. Never infer a cross product
/// from the set of live codecs and the highest supported display mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VideoProfile {
    pub codec: Codec,
    pub resolution_cap: EncodeResolutionCap,
    pub target_fps: TargetFps,
}

impl From<StreamSettings> for VideoProfile {
    fn from(settings: StreamSettings) -> Self {
        Self {
            codec: settings.codec,
            resolution_cap: settings.resolution_cap,
            target_fps: settings.target_fps,
        }
    }
}

/// The local entry point chooses this ceiling once for the viewer session.
/// Presentation, focus changes and media resets do not negotiate new inputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewerInputIntent {
    Interactive,
    ViewOnly,
}

impl ViewerInputIntent {
    pub fn offered(self, supported: InputCapabilities) -> InputCapabilities {
        match self {
            Self::Interactive => supported,
            Self::ViewOnly => InputCapabilities::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientHello {
    pub version: u16,
    #[serde(with = "decimal")]
    pub session_id: u64,
    /// Ordered, unique, actually supported codecs, including live reconfiguration.
    pub codecs: Vec<Codec>,
    /// In viewer preference order, with the requested settings first.
    pub profiles: Vec<VideoProfile>,
    pub strict_codec: bool,
    pub settings: StreamSettings,
    /// Apply the local viewer intent before constructing this offer.
    pub inputs: InputCapabilities,
    pub opus_48k_stereo: bool,
    pub datagrams: bool,
}

impl ClientHello {
    pub fn validate(&self) -> io::Result<()> {
        if self.version != PROTOCOL_VERSION
            || self.session_id == 0
            || self.codecs.first() != Some(&self.settings.codec)
            || self.profiles.first() != Some(&VideoProfile::from(self.settings))
            || self.profiles.len() > 36
            || self.profiles.iter().enumerate().any(|(i, profile)| {
                !self.codecs.contains(&profile.codec) || self.profiles[..i].contains(profile)
            })
            || self.codecs.len() > 32
            || self
                .codecs
                .iter()
                .enumerate()
                .any(|(i, c)| self.codecs[..i].contains(c))
            || self.inputs.max_contacts > MAX_CONTACTS
            || self.inputs.native_touch != (self.inputs.max_contacts > 0)
            || (self.settings.audio_enabled && !self.opus_48k_stereo)
        {
            return Err(invalid("invalid desktop stream v3 offer"));
        }
        Ok(())
    }

    pub fn initial_profiles(&self) -> impl Iterator<Item = VideoProfile> + '_ {
        self.profiles
            .iter()
            .copied()
            .filter(|profile| !self.strict_codec || profile.codec == self.settings.codec)
    }

    pub fn select_profile(
        &self,
        mut supports: impl FnMut(VideoProfile) -> bool,
    ) -> io::Result<StreamSettings> {
        self.validate()?;
        let profile = self
            .initial_profiles()
            .find(|p| supports(*p))
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "NoCommonVideo"))?;
        Ok(StreamSettings {
            codec: profile.codec,
            resolution_cap: profile.resolution_cap,
            target_fps: profile.target_fps,
            ..self.settings
        })
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > HELLO_BYTES {
            return Err(invalid("oversized desktop stream hello"));
        }
        let hello: Self = serde_json::from_slice(bytes)?;
        hello.validate()?;
        Ok(hello)
    }

    pub fn validate_ready(&self, ready: &ServerReady) -> io::Result<()> {
        let chosen = self.select_profile(|p| {
            p.codec == ready.codec
                && p.resolution_cap == ready.resolution_cap
                && p.target_fps == ready.target_fps
        })?;
        validate_host_ready(self.session_id, chosen.codec, ready)?;
        let (long, short) = chosen.resolution_cap.max_dimensions();
        if ready.width.max(ready.height) > long || ready.width.min(ready.height) > short {
            return Err(invalid("host exceeded negotiated video profile"));
        }
        if ready.inputs.intersection(self.inputs) != ready.inputs
            || (ready.datagrams && !self.datagrams)
            || (!self.opus_48k_stereo && ready.audio_state.active())
        {
            return Err(invalid("host selected unoffered capabilities"));
        }
        Ok(())
    }
}

pub type ServerReady = HostReady;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostReady {
    pub version: u16,
    #[serde(with = "decimal")]
    pub session_id: u64,
    #[serde(with = "decimal")]
    pub media_epoch: u64,
    #[serde(with = "decimal")]
    pub geometry_generation: u64,
    pub rotation: Rotation,
    /// Actual capture backend, distinguishing X11 from PipeWire on Linux.
    pub video_capture: VideoCaptureKind,
    pub audio_capture: AudioCaptureKind,
    pub inputs: InputCapabilities,
    pub datagrams: bool,
    pub codec: Codec,
    pub resolution_cap: EncodeResolutionCap,
    pub target_fps: TargetFps,
    /// Optional diagnostic, not part of the media format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_name: Option<String>,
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
    #[serde(with = "decimal")]
    pub audio_epoch: u64,
    /// Whether host local audio playback is currently muted.
    #[serde(default)]
    pub host_muted: bool,
    /// Codecs the host hardware encoder can serve in this session (empty from older hosts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_codecs: Vec<Codec>,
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
    Input(InputPacket),
    LeasePulse {
        stamp: InputStamp,
    },
    KeepAlive,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostControl<Shape = serde_json::Value> {
    /// After releasing the old stamp, narrow the ceiling for this session,
    /// including all future presentations and video epochs.
    InputsChanged {
        caps: InputCapabilities,
    },
    InputGranted {
        stamp: InputStamp,
        caps: InputCapabilities,
    },
    Released {
        stamp: InputStamp,
    },

    MediaReset {
        #[serde(with = "decimal")]
        geometry_generation: u64,
        rotation: Rotation,
        #[serde(with = "decimal")]
        media_epoch: u64,
        reason: MediaResetReason,
        codec: Codec,
        width: u32,
        height: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        encoder_name: Option<String>,
    },
    KeepAlive,
    /// Host pointer visibility and, when it changed, the hardware pointer
    /// shape. Carried over the control stream so it never waits behind video.
    CursorUpdate {
        visible: bool,
        shape: Option<Shape>,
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
        #[serde(with = "decimal")]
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
    /// Periodic smoothed host encode latency telemetry (microseconds).
    HostTelemetry {
        #[serde(with = "decimal")]
        encode_us: u64,
    },
    Error {
        issue: StreamIssue,
        detail: String,
    },
}

/// Optional presentation request on a negotiated control path. This does
/// not change audio, release input implicitly, or acknowledge a video epoch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerPresentation {
    pub video_paused: bool,
    pub cursor_visibility_only: bool,
}

impl ViewerPresentation {
    /// True once on restore. The host must bootstrap before resuming deltas.
    pub fn replace(&mut self, next: Self) -> bool {
        let restore = self.video_paused && !next.video_paused;
        *self = next;
        restore
    }

    /// Strip cosmetic pixels before serialization without losing clear order.
    pub fn cursor<Shape>(
        &self,
        visible: bool,
        shape: Option<Shape>,
        clear_shape: bool,
    ) -> HostControl<Shape> {
        HostControl::CursorUpdate {
            visible,
            shape: if self.cursor_visibility_only || clear_shape {
                None
            } else {
                shape
            },
            clear_shape,
        }
    }
}

/// 25-byte header prefixed to every `MemberService::DesktopStreamMedia` stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaHeader {
    pub session_id: u64,
    pub media_epoch: u64,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
}

impl MediaHeader {
    pub fn encode(self) -> io::Result<[u8; MEDIA_HEADER_BYTES]> {
        if self.session_id == 0 || self.media_epoch == 0 {
            return Err(invalid(
                "desktop media header requires non-zero session and epoch",
            ));
        }
        let (width, height) = validate_stream_size(self.width, self.height)?;
        let mut bytes = [0u8; MEDIA_HEADER_BYTES];
        bytes[..8].copy_from_slice(&self.session_id.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.media_epoch.to_be_bytes());
        bytes[16] = self.codec as u8;
        bytes[17..21].copy_from_slice(&width.to_be_bytes());
        bytes[21..25].copy_from_slice(&height.to_be_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8; MEDIA_HEADER_BYTES]) -> io::Result<Self> {
        let session_id = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let media_epoch = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
        if session_id == 0 || media_epoch == 0 {
            return Err(invalid(
                "desktop media header requires non-zero session and epoch",
            ));
        }
        let codec = Codec::from_wire(bytes[16])
            .ok_or_else(|| invalid("unknown desktop stream codec in media header"))?;
        let width = u32::from_be_bytes(bytes[17..21].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[21..25].try_into().unwrap());
        let (width, height) = validate_stream_size(width, height)?;
        Ok(Self {
            session_id,
            media_epoch,
            codec,
            width,
            height,
        })
    }
}

/// Control announces the format; exactly one reader may claim it. Only
/// contiguous frames starting at a validated bootstrap can be presented.
#[derive(Debug)]
pub struct VideoEpoch {
    header: MediaHeader,
    phase: VideoPhase,
}

#[derive(Debug)]
enum VideoPhase {
    Announced,
    Attached,
    Decodable {
        first: u64,
        last: u64,
        presented: bool,
    },
    Retired,
}

impl VideoEpoch {
    pub fn announced(header: MediaHeader) -> Self {
        Self {
            header,
            phase: VideoPhase::Announced,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.header.media_epoch
    }

    pub fn attach(&mut self, header: MediaHeader) -> io::Result<bool> {
        if header.media_epoch != self.epoch() || !matches!(self.phase, VideoPhase::Announced) {
            return Ok(false);
        }
        if header != self.header {
            return Err(invalid("conflicting metadata for desktop video epoch"));
        }
        self.phase = VideoPhase::Attached;
        Ok(true)
    }

    pub fn expected_sequence(&self) -> Option<u64> {
        match self.phase {
            VideoPhase::Decodable { last, .. } => last.checked_add(1),
            _ => None,
        }
    }

    pub fn accept(&mut self, frame: &Frame) -> io::Result<()> {
        match &mut self.phase {
            VideoPhase::Attached => {
                validate_first(self.header.codec, frame)?;
                self.phase = VideoPhase::Decodable {
                    first: frame.sequence,
                    last: frame.sequence,
                    presented: false,
                };
            }
            VideoPhase::Decodable { last, .. } if last.checked_add(1) == Some(frame.sequence) => {
                *last = frame.sequence;
            }
            _ => return Err(invalid("invalid desktop frame chain")),
        }
        Ok(())
    }

    pub fn present(&mut self, epoch: u64, sequence: u64) -> bool {
        if epoch == self.epoch()
            && let VideoPhase::Decodable {
                first,
                last,
                presented,
            } = &mut self.phase
            && (*first..=*last).contains(&sequence)
        {
            *presented = true;
            return true;
        }
        false
    }

    pub fn allows_input(&self, epoch: u64) -> bool {
        epoch == self.epoch()
            && matches!(
                self.phase,
                VideoPhase::Decodable {
                    presented: true,
                    ..
                }
            )
    }

    pub fn live(&self, epoch: u64) -> bool {
        epoch == self.epoch() && !matches!(self.phase, VideoPhase::Retired)
    }

    pub fn retire(&mut self, epoch: u64) -> bool {
        if !self.live(epoch) {
            return false;
        }
        self.phase = VideoPhase::Retired;
        true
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

/// Session-local sequence across replaceable capture instances. Generation
/// comes from the producer, not from observing an intermediate muted state.
#[derive(Default)]
pub struct AudioSourceSequence {
    generation: u64,
    active: bool,
    next: u32,
    discontinuity: bool,
}

impl AudioSourceSequence {
    pub fn activate(&mut self, generation: u64) -> bool {
        if generation <= self.generation {
            return false;
        }
        self.discontinuity = self.generation != 0;
        self.generation = generation;
        self.active = true;
        true
    }

    pub fn retire(&mut self, generation: u64) {
        if generation >= self.generation {
            self.generation = generation;
            self.active = false;
        }
    }

    /// Apply at the last handoff before the sender queue. A late old frame
    /// cannot consume a sequence number or reset the new source.
    pub fn admit(&mut self, generation: u64, mut frame: AudioFrame) -> Option<AudioFrame> {
        if !self.active || generation != self.generation {
            return None;
        }
        frame.seq = self.next;
        self.next = self.next.wrapping_add(1);
        if std::mem::take(&mut self.discontinuity) {
            frame.flags |= AUDIO_FLAG_DISCONTINUITY;
        }
        Some(frame)
    }
}

/// Host reports affect playback only. Only a local action changes the
/// subscription; DisabledByViewer may describe an earlier local action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewerAudioIntent {
    enabled: bool,
    host: AudioHostState,
}

impl ViewerAudioIntent {
    pub fn new(enabled: bool, host: AudioHostState) -> Self {
        Self { enabled, host }
    }

    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        std::mem::replace(&mut self.enabled, enabled) != enabled
    }

    pub fn observe(&mut self, host: AudioHostState) -> bool {
        if host.viewer_effect(self.enabled) == ViewerAudioEffect::Ignore {
            return false;
        }
        self.host = host;
        true
    }

    pub fn subscribed(&self) -> bool {
        self.enabled
    }

    pub fn playing(&self) -> bool {
        self.host.viewer_effect(self.enabled) == ViewerAudioEffect::Resume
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
                return Err(invalid(
                    "desktop audio silence heartbeat must have empty payload",
                ));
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

    pub fn decode_header(
        bytes: &[u8; AUDIO_FRAME_HEADER_BYTES],
    ) -> io::Result<(u32, u64, u8, usize)> {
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
                return Err(invalid(
                    "desktop audio silence heartbeat must have empty payload",
                ));
            }
            return Ok((seq, timestamp_us, flags, 0));
        }
        if !(1..=MAX_AUDIO_FRAME_BYTES).contains(&length) {
            return Err(invalid("desktop audio frame payload length out of range"));
        }
        Ok((seq, timestamp_us, flags, length))
    }
}

pub fn validate_host_ready(
    expected_session_id: u64,
    expected_codec: Codec,
    ready: &HostReady,
) -> io::Result<()> {
    if ready.version != PROTOCOL_VERSION {
        return Err(invalid("unsupported desktop stream protocol version"));
    }
    if ready.session_id != expected_session_id
        || ready.session_id == 0
        || ready.media_epoch == 0
        || ready.geometry_generation != ready.media_epoch
        || ready.audio_state.active() != (ready.audio_epoch != 0)
        || (ready.audio_state.active() && ready.audio_capture != ready.audio_state.capture_kind())
        || (ready.host_muted && ready.audio_capture != AudioCaptureKind::WindowsLoopback)
    {
        return Err(invalid("desktop stream ready header mismatched session"));
    }
    if ready.codec != expected_codec {
        return Err(invalid("desktop stream announced a different codec"));
    }
    validate_stream_size(ready.width, ready.height)?;
    Ok(())
}

pub fn validate_first(codec: Codec, frame: &Frame) -> io::Result<()> {
    if !(1..=MAX_MEDIA_FRAME_BYTES).contains(&frame.data.len())
        || !frame.random_access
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
                19 | 20 => return headers == 7,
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

impl Frame {
    pub fn encode_header(&self) -> io::Result<[u8; MEDIA_FRAME_HEADER_BYTES]> {
        if !(1..=MAX_MEDIA_FRAME_BYTES).contains(&self.data.len()) {
            return Err(invalid("desktop frame length out of range"));
        }
        let mut header = [0u8; MEDIA_FRAME_HEADER_BYTES];
        header[..4].copy_from_slice(&(self.data.len() as u32).to_be_bytes());
        header[4..12].copy_from_slice(&self.sequence.to_be_bytes());
        header[12..20].copy_from_slice(&self.capture_us.to_be_bytes());
        header[20] = u8::from(self.random_access);
        Ok(header)
    }
    pub fn decode_header(
        header: &[u8; MEDIA_FRAME_HEADER_BYTES],
    ) -> io::Result<(u64, u64, bool, usize)> {
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if !(1..=MAX_MEDIA_FRAME_BYTES).contains(&length) || header[20] > 1 {
            return Err(invalid("invalid desktop frame header"));
        }
        Ok((
            u64::from_be_bytes(header[4..12].try_into().unwrap()),
            u64::from_be_bytes(header[12..20].try_into().unwrap()),
            header[20] != 0,
            length,
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputStamp {
    #[serde(with = "decimal")]
    pub session_id: u64,
    #[serde(with = "decimal")]
    pub media_epoch: u64,
    #[serde(with = "decimal")]
    pub geometry_generation: u64,
    #[serde(with = "decimal")]
    pub input_epoch: u64,
}

impl InputStamp {
    /// Each media reset, including a rotation, also changes geometry generation.
    pub fn new(session_id: u64, media_epoch: u64, input_epoch: u64) -> Self {
        Self {
            session_id,
            media_epoch,
            geometry_generation: media_epoch,
            input_epoch,
        }
    }
    pub fn valid(self) -> bool {
        self.session_id != 0
            && self.media_epoch != 0
            && self.geometry_generation == self.media_epoch
            && self.input_epoch != 0
    }
}

/// Keep this state for the whole session, not one video generation.
pub struct LiveInputs {
    current: InputCapabilities,
    grant: Option<InputStamp>,
}

impl LiveInputs {
    pub fn new(negotiated: InputCapabilities) -> Self {
        Self {
            current: negotiated,
            grant: None,
        }
    }

    pub fn current(&self) -> InputCapabilities {
        self.current
    }

    /// Host: release held input and send Released for the old stamp before
    /// InputsChanged. A late helper cannot upgrade a session.
    pub fn restrict<Shape>(&mut self, available: InputCapabilities) -> Option<HostControl<Shape>> {
        let caps = self.current.intersection(available);
        if caps == self.current {
            return None;
        }
        self.current = caps;
        self.grant = None;
        Some(HostControl::InputsChanged { caps })
    }

    /// Viewer: apply a downgrade or grant after session and epoch checks.
    pub fn apply(&mut self, caps: InputCapabilities, grant: Option<InputStamp>) -> io::Result<()> {
        if self.current.intersection(caps) != caps || grant.is_some_and(|s| !s.valid()) {
            return Err(invalid("invalid desktop input capability change"));
        }
        self.current = caps;
        self.grant = grant;
        Ok(())
    }

    pub fn release(&mut self, stamp: InputStamp) {
        if self.grant == Some(stamp) {
            self.grant = None;
        }
    }

    pub fn allows(&self, stamp: InputStamp, event: &ViewerEvent) -> bool {
        self.grant == Some(stamp) && self.current.allows(event)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputPacket {
    pub stamp: InputStamp,
    #[serde(with = "decimal")]
    pub seq: u64,
    #[serde(with = "decimal")]
    pub barrier: u64,
    pub event: ViewerEvent,
}

impl InputPacket {
    /// DS carries only recoverable snapshots. Stylus samples use reliable control.
    pub fn encode_datagram(&self) -> Option<Vec<u8>> {
        if !self.stamp.valid() || self.seq <= self.barrier {
            return None;
        }
        let mut bytes = Vec::with_capacity(MAX_DATAGRAM_BYTES);
        bytes.extend_from_slice(&DESKTOP_STREAM_DATAGRAM);
        bytes.extend_from_slice(&[PROTOCOL_VERSION as u8, 1]);
        for n in [
            self.stamp.session_id,
            self.stamp.media_epoch,
            self.stamp.geometry_generation,
            self.stamp.input_epoch,
            self.seq,
            self.barrier,
        ] {
            bytes.extend_from_slice(&n.to_be_bytes());
        }
        match &self.event {
            ViewerEvent::Pointer { x, y } => {
                bytes.extend_from_slice(&x.to_be_bytes());
                bytes.extend_from_slice(&y.to_be_bytes());
            }
            ViewerEvent::TouchFrame(f)
                if f.seq == self.seq
                    && f.geometry_generation == self.stamp.geometry_generation
                    && f.gesture_id != 0
                    && valid_contacts(&f.contacts)
                    && self.event.is_snapshot() =>
            {
                bytes[3] = 2;
                bytes.extend_from_slice(&f.gesture_id.to_be_bytes());
                bytes.extend_from_slice(&f.sample_us.to_be_bytes());
                bytes.push(f.contacts.len() as u8);
                for c in &f.contacts {
                    if c.tool != TouchTool::Finger {
                        return None;
                    }
                    bytes.push(c.pointer_id);
                    for n in [c.x, c.y, c.pressure.unwrap_or_default()] {
                        bytes.extend_from_slice(&n.to_be_bytes());
                    }
                    bytes.push(u8::from(c.pressure.is_some()));
                }
            }
            _ => return None,
        }
        Some(bytes)
    }

    pub fn decode_datagram(bytes: &[u8]) -> Option<Self> {
        if !(POINTER_DATAGRAM_BYTES..=MAX_DATAGRAM_BYTES).contains(&bytes.len())
            || bytes[..2] != DESKTOP_STREAM_DATAGRAM
            || bytes[2] != PROTOCOL_VERSION as u8
        {
            return None;
        }
        let read = |i: usize| u64::from_be_bytes(bytes[i..i + 8].try_into().unwrap());
        let stamp = InputStamp {
            session_id: read(4),
            media_epoch: read(12),
            geometry_generation: read(20),
            input_epoch: read(28),
        };
        let seq = read(36);
        let barrier = read(44);
        if !stamp.valid() || seq <= barrier {
            return None;
        }
        let event = match bytes[3] {
            1 if bytes.len() == POINTER_DATAGRAM_BYTES => ViewerEvent::Pointer {
                x: u16::from_be_bytes([bytes[52], bytes[53]]),
                y: u16::from_be_bytes([bytes[54], bytes[55]]),
            },
            2 if bytes.len() >= 77
                && bytes.len() == 69 + usize::from(bytes[68]) * 8
                && read(52) != 0 =>
            {
                let mut contacts = Vec::with_capacity(usize::from(bytes[68]));
                for p in bytes[69..].chunks_exact(8) {
                    let pressure = match p[7] {
                        0 if p[5] == 0 && p[6] == 0 => None,
                        1 => Some(u16::from_be_bytes([p[5], p[6]])),
                        _ => return None,
                    };
                    contacts.push(TouchContact {
                        pointer_id: p[0],
                        phase: TouchPhase::Move,
                        x: u16::from_be_bytes([p[1], p[2]]),
                        y: u16::from_be_bytes([p[3], p[4]]),
                        tool: TouchTool::Finger,
                        pressure,
                    });
                }
                if !valid_contacts(&contacts) {
                    return None;
                }
                ViewerEvent::TouchFrame(TouchFrame {
                    geometry_generation: stamp.geometry_generation,
                    seq,
                    gesture_id: read(52),
                    sample_us: read(60),
                    contacts,
                })
            }
            _ => return None,
        };
        Some(Self {
            stamp,
            seq,
            barrier,
            event,
        })
    }
}

/// Initial-epoch absolute motion vector for member transport admission probes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerDatagram {
    pub session_id: u64,
    pub motion_seq: u32,
    pub x: u16,
    pub y: u16,
}
impl PointerDatagram {
    pub fn encode(self) -> [u8; POINTER_DATAGRAM_BYTES] {
        let mut bytes = [0; POINTER_DATAGRAM_BYTES];
        if let Some(packet) = (InputPacket {
            stamp: InputStamp::new(self.session_id, 1, 1),
            seq: self.motion_seq.into(),
            barrier: 0,
            event: ViewerEvent::Pointer {
                x: self.x,
                y: self.y,
            },
        })
        .encode_datagram()
        {
            bytes.copy_from_slice(&packet);
        }
        bytes
    }
}

fn valid_contacts(contacts: &[TouchContact]) -> bool {
    let mut ids = 0u32;
    (1..=usize::from(MAX_CONTACTS)).contains(&contacts.len())
        && contacts.iter().all(|c| {
            if c.pointer_id >= 32 || ids & (1 << c.pointer_id) != 0 {
                return false;
            }
            ids |= 1 << c.pointer_id;
            true
        })
}

/// Per-lease receiver state. Validate the entire batch before changing any watermark.
/// Acceptance orders a physical key packet; the host adapter may have no native
/// mapping for that usage. Skipping injection must not skip the sequence update.
#[derive(Default, Debug)]
pub struct InputSequence {
    last_applied: u64,
    last_reliable: u64,
    last_tx: u64,
    gesture_id: u64,
    sample_us: u64,
    retired: u32,
    active: Vec<TouchContact>,
}

impl InputSequence {
    pub fn can_queue_snapshot(&self, p: &InputPacket) -> bool {
        p.barrier == self.last_reliable && p.seq > self.last_applied && p.event.is_snapshot()
    }

    pub fn contacts(&self) -> &[TouchContact] {
        &self.active
    }

    pub fn accept(
        &mut self,
        expected: InputStamp,
        caps: InputCapabilities,
        p: &InputPacket,
        reliable: bool,
    ) -> io::Result<bool> {
        if !expected.valid() || p.stamp != expected {
            return Ok(false);
        }
        if p.barrier != self.last_reliable
            || p.seq <= self.last_applied
            || (!reliable && !p.event.is_snapshot())
        {
            return if reliable {
                Err(invalid("invalid reliable input chain"))
            } else {
                Ok(false)
            };
        }
        let allowed = caps.allows(&p.event)
            && match &p.event {
                ViewerEvent::Key { usage, .. } => *usage != 0,
                ViewerEvent::TextCommit(text) => {
                    text.is_valid()
                        && text.tx > self.last_tx
                        && text.geometry_generation == expected.geometry_generation
                }
                ViewerEvent::TouchFrame(f) => {
                    f.geometry_generation == expected.geometry_generation
                        && f.seq == p.seq
                        && self.validate_touch(f)
                }
                _ => true,
            };
        if !allowed {
            return if reliable {
                Err(invalid("invalid or ungranted desktop input"))
            } else {
                Ok(false)
            };
        }
        match &p.event {
            ViewerEvent::TouchFrame(f) => {
                if self.active.is_empty() {
                    self.retired = 0;
                }
                self.gesture_id = f.gesture_id;
                self.sample_us = f.sample_us;
                self.active.clear();
                for &c in &f.contacts {
                    match c.phase {
                        TouchPhase::Up | TouchPhase::Cancel => self.retired |= 1 << c.pointer_id,
                        _ => self.active.push(c),
                    }
                }
            }
            ViewerEvent::TextCommit(t) => self.last_tx = t.tx,
            ViewerEvent::ReleaseInput => self.active.clear(),
            _ => {}
        }
        self.last_applied = p.seq;
        if reliable {
            self.last_reliable = p.seq;
        }
        Ok(true)
    }

    fn validate_touch(&self, f: &TouchFrame) -> bool {
        let points = &f.contacts;
        if !valid_contacts(points) || f.sample_us < self.sample_us || f.gesture_id == 0 {
            return false;
        }
        if self.active.is_empty() {
            return f.gesture_id > self.gesture_id
                && points.len() == 1
                && points[0].phase == TouchPhase::Down;
        }
        if f.gesture_id != self.gesture_id
            || points.len() < self.active.len()
            || !self
                .active
                .iter()
                .zip(points)
                .all(|(a, b)| a.pointer_id == b.pointer_id && a.tool == b.tool)
        {
            return false;
        }
        if points.len() == self.active.len() + 1 {
            let last = points.last().unwrap();
            return last.phase == TouchPhase::Down
                && self.retired & (1 << last.pointer_id) == 0
                && points[..self.active.len()]
                    .iter()
                    .all(|c| c.phase == TouchPhase::Move);
        }
        points.len() == self.active.len()
            && (points.iter().all(|c| c.phase == TouchPhase::Cancel)
                || (points
                    .iter()
                    .all(|c| matches!(c.phase, TouchPhase::Move | TouchPhase::Up))
                    && points.iter().filter(|c| c.phase == TouchPhase::Up).count() <= 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_selection_preserves_the_actual_decoder_profile() {
        let settings = StreamSettings {
            resolution_cap: EncodeResolutionCap::P1080,
            target_fps: TargetFps::Fps60,
            ..StreamSettings::with_codec(Codec::Hevc)
        };
        let fallback = VideoProfile {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::P720,
            target_fps: TargetFps::Fps60,
        };
        let mut hello = ClientHello {
            version: PROTOCOL_VERSION,
            session_id: 1,
            codecs: vec![Codec::Hevc, Codec::H264],
            profiles: vec![settings.into(), fallback],
            strict_codec: false,
            settings,
            inputs: InputCapabilities::default(),
            opus_48k_stereo: true,
            datagrams: true,
        };
        let only_h264 = |p: VideoProfile| p.codec == Codec::H264;
        assert_eq!(hello.select_profile(|_| true).unwrap(), settings);
        assert_eq!(
            VideoProfile::from(hello.select_profile(only_h264).unwrap()),
            fallback
        );
        assert!(hello.select_profile(|_| false).is_err());
        hello.strict_codec = true;
        assert!(hello.select_profile(only_h264).is_err());
    }

    #[test]
    fn source_restart_and_delayed_mute_do_not_lose_new_audio() {
        let mut source = AudioSourceSequence::default();
        assert!(source.activate(1));
        let frame = || AudioFrame::opus(0, 0, vec![1]);
        for seq in 0..=1000 {
            assert_eq!(source.admit(1, frame()).unwrap().seq, seq);
        }
        assert!(source.activate(2));
        source.retire(1);
        assert!(source.admit(1, frame()).is_none());
        let next = source.admit(2, frame()).unwrap();
        assert_eq!(next.seq, 1001);
        assert!(next.is_discontinuity());
        assert!(!source.admit(2, frame()).unwrap().is_discontinuity());

        let mut intent = ViewerAudioIntent::new(true, AudioHostState::AndroidPlaybackCapture);
        intent.set_enabled(false);
        assert!(!intent.playing());
        intent.set_enabled(true);
        assert!(!intent.observe(AudioHostState::DisabledByViewer));
        assert!(intent.playing());
        assert!(intent.observe(AudioHostState::Unavailable));
        assert!(!intent.playing());
        assert!(intent.subscribed());
    }

    #[test]
    fn view_only_survives_regrant_and_video_reset() {
        let caps = InputCapabilities::WINDOWS;
        let mut inputs = LiveInputs::new(caps);
        let stamp = InputStamp::new(1, 1, 1);
        inputs.apply(caps, Some(stamp)).unwrap();
        let pointer = ViewerEvent::Pointer { x: 1, y: 1 };
        assert!(inputs.allows(stamp, &pointer));
        assert!(matches!(
            inputs.restrict::<()>(InputCapabilities::default()),
            Some(HostControl::InputsChanged { .. })
        ));
        assert!(!inputs.allows(stamp, &pointer));
        assert!(inputs.restrict::<()>(caps).is_none());
        let next = InputStamp::new(1, 2, 2);
        assert!(inputs.apply(caps, Some(next)).is_err());
        inputs.apply(inputs.current(), Some(next)).unwrap();
        assert!(!inputs.allows(next, &pointer));
    }

    #[test]
    fn opening_intent_caps_the_whole_viewer_session() {
        let caps = InputCapabilities::WINDOWS;
        let pointer = ViewerEvent::Pointer { x: 1, y: 1 };
        let key = ViewerEvent::Key {
            usage: 4,
            down: true,
        };
        let mut view_only =
            LiveInputs::new(caps.intersection(ViewerInputIntent::ViewOnly.offered(caps)));
        let mut interactive =
            LiveInputs::new(caps.intersection(ViewerInputIntent::Interactive.offered(caps)));
        assert_eq!(view_only.current(), InputCapabilities::default());
        for epoch in 1..=2 {
            let stamp = InputStamp::new(1, epoch, epoch);
            assert!(view_only.apply(caps, Some(stamp)).is_err());
            assert!(!view_only.allows(stamp, &pointer));
            assert!(!view_only.allows(stamp, &key));
            interactive.apply(caps, Some(stamp)).unwrap();
            assert!(interactive.allows(stamp, &pointer));
            assert!(interactive.allows(stamp, &key));
            interactive.release(stamp);
        }
    }

    #[test]
    fn reliable_key_chain_leaves_platform_mapping_to_the_input_adapter() {
        let stamp = InputStamp::new(1, 1, 1);
        let mut chain = InputSequence::default();
        // IntlRo may not map on the host. Even when the adapter skips it,
        // both edges occupy their place in the reliable chain before KeyA.
        for (index, (usage, down)) in [(0x87, true), (0x87, false), (4, true), (4, false)]
            .into_iter()
            .enumerate()
        {
            let packet = InputPacket {
                stamp,
                seq: index as u64 + 1,
                barrier: index as u64,
                event: ViewerEvent::Key { usage, down },
            };
            assert!(
                chain
                    .accept(stamp, InputCapabilities::WINDOWS, &packet, true)
                    .unwrap()
            );
        }
    }

    #[test]
    fn reliable_wheel_replays_position_before_its_barrier() {
        let stamp = InputStamp::new(1, 1, 1);
        let caps = InputCapabilities::WINDOWS;
        let packet = |seq, barrier, event| InputPacket {
            stamp,
            seq,
            barrier,
            event,
        };
        let a = packet(1, 0, ViewerEvent::Pointer { x: 1, y: 1 });
        let b = packet(2, 0, ViewerEvent::Pointer { x: 2, y: 2 });
        for timely in [true, false] {
            let mut chain = InputSequence::default();
            assert!(chain.accept(stamp, caps, &a, false).unwrap());
            if timely {
                assert!(chain.accept(stamp, caps, &b, false).unwrap());
            }
            let wheel = ViewerEvent::wheel_units(120, 120);
            assert!(wheel.reliable_pointer_before(None).is_none());
            let position = wheel.reliable_pointer_before(Some((2, 2))).unwrap();
            assert_eq!(position, b.event);
            assert!(
                chain
                    .accept(stamp, caps, &packet(3, 0, position), true)
                    .unwrap()
            );
            assert!(
                chain
                    .accept(stamp, caps, &packet(4, 3, wheel), true)
                    .unwrap()
            );
            assert!(!chain.accept(stamp, caps, &b, false).unwrap());
        }
    }

    #[test]
    fn visibility_only_omits_pixels_and_restore_requests_one_bootstrap() {
        let mut state = ViewerPresentation::default();
        let hidden = ViewerPresentation {
            video_paused: true,
            cursor_visibility_only: true,
        };
        assert!(!state.replace(hidden));
        let update = state.cursor(true, Some(vec![1u8; 262144]), false);
        assert!(serde_json::to_vec(&update).unwrap().len() < 128);
        assert!(matches!(
            state.cursor(false, Some(1), true),
            HostControl::CursorUpdate {
                shape: None,
                visible: false,
                clear_shape: true
            }
        ));
        assert!(state.replace(ViewerPresentation::default()));
        assert!(!state.replace(ViewerPresentation::default()));
        assert!(matches!(
            state.cursor(true, Some(1), false),
            HostControl::CursorUpdate { shape: Some(1), .. }
        ));
    }

    #[test]
    fn ready_handshake_preserves_linux_x11_capture() {
        let handshake = HostHandshake::Ready(HostReady {
            version: PROTOCOL_VERSION,
            session_id: 42,
            media_epoch: 1,
            geometry_generation: 1,
            rotation: Rotation::R0,
            video_capture: VideoCaptureKind::LinuxX11,
            audio_capture: AudioCaptureKind::None,
            inputs: InputCapabilities::default(),
            datagrams: false,
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::P1080,
            target_fps: TargetFps::Fps60,
            encoder_name: Some("libx264".into()),
            width: 1920,
            height: 1080,
            displays: Vec::new(),
            active_display_id: None,
            mode_notice: None,
            audio_state: AudioHostState::Unavailable,
            audio_epoch: 0,
            host_muted: false,
            supported_codecs: Vec::new(),
        });
        let json = serde_json::to_value(&handshake).unwrap();
        assert_eq!(json["video_capture"], "linux_x11");
        let decoded: HostHandshake = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, handshake);
        let HostHandshake::Ready(ready) = decoded else {
            panic!("expected ready handshake");
        };
        validate_host_ready(42, Codec::H264, &ready).unwrap();
    }
}

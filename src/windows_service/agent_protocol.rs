//! Binary payload codecs and 4-priority single-writer egress scheduler for
//! Session 0 Host Service <-> Session N Desktop Agent IPC.
//!
//! All framing sits directly on top of [`super::ipc::IpcFrame`] (`MCIP` v1),
//! keeping video, audio, cursor, and desktop input binary-encoded without
//! base64 expansion while preserving strict priority ordering:
//!
//! - **P0 (Control / Release / Disconnect)**: bounded with reserved release capacity, sent first.
//! - **P1 (Input / Cursor)**: reliable FIFO for discrete key/button/wheel/route
//!   transitions (never silently evicted — callers fail/release the generation on
//!   saturation) plus loss-safe coalesced slots for pointer motion and cursor
//!   updates (preserving cursor shapes across visibility-only updates).
//! - **P2 (Audio)**: bounded latest ring (drops oldest on congestion).
//! - **P3 (Video)**: bounded, IDR-first queue fragmented into 64 KiB IPC chunks so
//!   P0/P1 traffic preempts large keyframes mid-frame; eviction arms immediate
//!   IDR recovery and preserves sticky reconfigure markers until a matching IDR
//!   is actually dequeued for transmission.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{io::AsyncWrite, sync::Notify};
use tokio_util::sync::CancellationToken;

use super::{
    AgentAudioFrame, AgentVideoFrame,
    ipc::{
        AgentReleaseKind, BinaryChannelKind, BinaryFrame, ControlMessage, IpcError, IpcFrame,
        MAX_FRAME_BYTES, write_frame_with_timeout,
    },
    media_mux::{
        ControlQueue, EpochScope, MediaEgress, MediaWire, PendingMedia, ScopedFrame, SessionScope,
        TrackScope, VideoFragments,
    },
};
use crate::{
    desktop_input::{Button, Input, PhysicalKey, Point},
    desktop_stream::{
        MouseButton, ViewerEvent,
        cursor_sync::{CursorShape, CursorShapeKind, CursorUpdate, MAX_CURSOR_BYTES},
    },
};

/// Maximum queued ordinary P0 control frames and reserved release frames.
pub const P0_CONTROL_CAPACITY: usize = 256;
const P0_RELEASE_CAPACITY: usize = 32;

/// Maximum queued reliable P1 discrete input frames before saturation triggers release.
pub const P1_INPUT_CAPACITY: usize = 256;
/// Maximum queued P2 audio frames (~160 ms at 20 ms/frame); drops oldest when full.
pub const P2_AUDIO_CAPACITY: usize = 8;
/// Maximum queued P3 video frames; drops stale frame and arms IDR when full.
/// P3 video frame ring capacity on the Host Agent -> Session 0 IPC link.
/// Matches `USER_VIEWER_VIDEO_CAPACITY` to absorb short 120 FPS bursts cleanly.
pub const P3_VIDEO_CAPACITY: usize = 6;

/// Total bounded wall-clock budget for draining queued P0 frames on shutdown.
const SHUTDOWN_DRAIN_DEADLINE: Duration = Duration::from_secs(1);

const CURSOR_HEADER_LEN: usize = 9; // stream_id(8) + flags(1)
const CURSOR_FLAG_VISIBLE: u8 = 0x01;
const CURSOR_FLAG_CLEAR_SHAPE: u8 = 0x02;
const CURSOR_FLAG_HAS_SHAPE: u8 = 0x04;
const CURSOR_FLAGS_VALID_MASK: u8 =
    CURSOR_FLAG_VISIBLE | CURSOR_FLAG_CLEAR_SHAPE | CURSOR_FLAG_HAS_SHAPE;
const CURSOR_SHAPE_HEADER_LEN: usize = 21; // kind(1) + 5 * u32(20)

const INPUT_TAG_STREAM_POINTER: u8 = 1;
const INPUT_TAG_STREAM_BUTTON: u8 = 2;
const INPUT_TAG_STREAM_KEY: u8 = 3;
const INPUT_TAG_STREAM_WHEEL: u8 = 4;
const INPUT_TAG_STREAM_RELEASE: u8 = 5;
const INPUT_TAG_STREAM_EXTENDED: u8 = 6;

const INPUT_TAG_DESKTOP_INJECT_MOTION: u8 = 10;
const INPUT_TAG_DESKTOP_INJECT_KEY: u8 = 11;
const INPUT_TAG_DESKTOP_INJECT_BUTTON: u8 = 12;
const INPUT_TAG_DESKTOP_INJECT_WHEEL: u8 = 13;
const INPUT_TAG_DESKTOP_RELEASE_KEY: u8 = 15;
const INPUT_TAG_DESKTOP_RELEASE_BUTTON: u8 = 16;

const INPUT_TAG_CAPTURED_MOTION: u8 = 20;
const INPUT_TAG_CAPTURED_EVENT_MOTION: u8 = 21;
const INPUT_TAG_CAPTURED_EVENT_KEY: u8 = 22;
const INPUT_TAG_CAPTURED_EVENT_BUTTON: u8 = 23;
const INPUT_TAG_CAPTURED_EVENT_WHEEL: u8 = 24;
const INPUT_TAG_DESKTOP_RECOVER: u8 = 25;
const INPUT_TAG_FEEDBACK: u8 = 30;

/// Session-local agent feedback. The pipe generation scopes every message;
/// focus generation and motion sequence identify the specific operation.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AgentInputFeedback {
    UnsupportedCapture {
        stream_id: u64,
        message: String,
    },
    StreamCapabilities {
        stream_id: u64,
        inputs: crate::desktop_stream::InputCapabilities,
    },
    Route {
        generation: u64,
        result: Result<(), InputFailure>,
    },
    Place {
        generation: u64,
        motion_seq: u64,
        result: Result<Point, InputFailure>,
    },
    MotionFailed {
        motion_seq: u64,
        error: InputFailure,
    },
    Status {
        stream_id: Option<u64>,
        desktop: Option<String>,
        result: Result<(), InputFailure>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct InputFailure {
    pub(crate) operation: String,
    pub(crate) message: String,
    pub(crate) os_code: Option<i32>,
}

impl InputFailure {
    pub(crate) fn new(operation: &str, error: std::io::Error) -> Self {
        Self {
            operation: operation.into(),
            message: error.to_string(),
            os_code: error.raw_os_error(),
        }
    }

    pub(crate) fn into_io_error(self) -> std::io::Error {
        match self.os_code {
            Some(code) => std::io::Error::from_raw_os_error(code),
            None => std::io::Error::other(format!("{}: {}", self.operation, self.message)),
        }
    }
}

pub(crate) fn decode_input_feedback(
    payload: &[u8],
) -> Option<Result<AgentInputFeedback, IpcError>> {
    let body = payload.strip_prefix(&[INPUT_TAG_FEEDBACK])?;
    Some(serde_json::from_slice(body).map_err(|error| {
        IpcError::ProtocolViolation(format!("invalid Agent input feedback: {error}"))
    }))
}

/// Decoded binary cursor update transferred Agent -> Service.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentCursorUpdate {
    pub stream_id: u64,
    pub update: CursorUpdate,
}

/// Binary desktop-input & stream-input event carried on `BinaryChannelKind::DesktopInputEvent`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentInputPacket {
    /// Service -> Agent: DesktopStream viewer input event fenced by `input_generation`.
    StreamViewer {
        stream_id: u64,
        input_generation: u64,
        event: StreamInputWireEvent,
    },
    /// Service -> Agent: DesktopInput injection event fenced by `focus_generation`.
    DesktopInject {
        focus_generation: u64,
        motion_seq: u64,
        input: Input,
    },
    /// Service -> Agent: P0 DesktopInput release event (key or button with
    /// explicit `down` edge preserved so Escape tap `down: true` + `down: false`
    /// is never rewritten into two `down: false` frames) fenced by `focus_generation`.
    DesktopRelease { focus_generation: u64, input: Input },
    /// Service -> Agent (P0): fence a saturated focus and release owned inputs.
    DesktopRecover { focus_generation: u64 },
    /// Agent -> Service: local pointer motion observed while capture is active (edge crossing).
    DesktopCapturedMotion {
        cursor: Point,
        delta: Point,
        left_held: bool,
    },
    /// Agent -> Service: captured event routed during an active outgoing DesktopInput generation.
    DesktopCapturedEvent { generation: u64, input: Input },
}

/// Subset of [`ViewerEvent`] forwarded from Service -> Agent for session input injection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamInputWireEvent {
    Pointer { x: u16, y: u16 },
    Button { button: MouseButton, down: bool },
    Key { usage: u16, down: bool },
    Wheel { delta_x: i32, delta_y: i32 },
    RelativePointer { dx: i32, dy: i32 },
    TouchFrame(crate::desktop_stream::TouchFrame),
    TextCommit(crate::desktop_stream::TextCommit),
    ReleaseInput,
}

impl StreamInputWireEvent {
    pub fn from_viewer_event(event: ViewerEvent) -> Option<Self> {
        match event {
            ViewerEvent::Pointer { x, y } => Some(Self::Pointer { x, y }),
            ViewerEvent::Button { button, down } => Some(Self::Button { button, down }),
            ViewerEvent::Key { usage, down } => Some(Self::Key { usage, down }),
            ViewerEvent::Wheel { delta_x, delta_y } => Some(Self::Wheel { delta_x, delta_y }),
            ViewerEvent::RelativePointer { dx, dy } => Some(Self::RelativePointer { dx, dy }),
            ViewerEvent::TouchFrame(f) => Some(Self::TouchFrame(f)),
            ViewerEvent::TextCommit(t) => Some(Self::TextCommit(t)),
            ViewerEvent::ReleaseInput => Some(Self::ReleaseInput),
            ViewerEvent::Presented { .. }
            | ViewerEvent::RequestKeyframe { .. }
            | ViewerEvent::SendCtrlAltDel
            | ViewerEvent::KeepAlive => None,
        }
    }

    pub fn into_viewer_event(self) -> ViewerEvent {
        match self {
            Self::Pointer { x, y } => ViewerEvent::Pointer { x, y },
            Self::Button { button, down } => ViewerEvent::Button { button, down },
            Self::Key { usage, down } => ViewerEvent::Key { usage, down },
            Self::Wheel { delta_x, delta_y } => ViewerEvent::Wheel { delta_x, delta_y },
            Self::RelativePointer { dx, dy } => ViewerEvent::RelativePointer { dx, dy },
            Self::TouchFrame(f) => ViewerEvent::TouchFrame(f),
            Self::TextCommit(t) => ViewerEvent::TextCommit(t),
            Self::ReleaseInput => ViewerEvent::ReleaseInput,
        }
    }
}

pub(crate) fn encode_button(button: Button) -> u8 {
    match button {
        Button::Left => 0,
        Button::Right => 1,
        Button::Middle => 2,
        Button::Back => 3,
        Button::Forward => 4,
    }
}

pub(crate) fn decode_button(raw: u8) -> Result<Button, IpcError> {
    match raw {
        0 => Ok(Button::Left),
        1 => Ok(Button::Right),
        2 => Ok(Button::Middle),
        3 => Ok(Button::Back),
        4 => Ok(Button::Forward),
        other => Err(IpcError::ProtocolViolation(format!(
            "invalid DesktopInput button code {other}"
        ))),
    }
}

pub(crate) fn encode_release_input(input: Input) -> Option<AgentReleaseKind> {
    match input {
        Input::Key { key, .. } => Some(AgentReleaseKind::Key {
            page: key.page,
            usage: key.usage,
        }),
        Input::Button { button, .. } => Some(AgentReleaseKind::Button {
            button: encode_button(button),
        }),
        Input::Motion(_) | Input::Wheel { .. } => None,
    }
}

pub(crate) fn decode_release_input(kind: AgentReleaseKind) -> Result<Input, IpcError> {
    match kind {
        AgentReleaseKind::Key { page, usage } => Ok(Input::Key {
            key: PhysicalKey { page, usage },
            down: false,
        }),
        AgentReleaseKind::Button { button } => Ok(Input::Button {
            button: decode_button(button)?,
            down: false,
        }),
    }
}

fn decode_bool(raw: u8, field: &str) -> Result<bool, IpcError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(IpcError::ProtocolViolation(format!(
            "invalid boolean byte {other} for {field}"
        ))),
    }
}

pub fn encode_desktop_release_packet(focus_generation: u64, input: Input) -> Option<IpcFrame> {
    match input {
        Input::Key { .. } | Input::Button { .. } => {
            Some(encode_input_packet(&AgentInputPacket::DesktopRelease {
                focus_generation,
                input,
            }))
        }
        Input::Motion(_) | Input::Wheel { .. } => None,
    }
}

fn encode_mouse_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn decode_mouse_button(raw: u8) -> Result<MouseButton, IpcError> {
    match raw {
        0 => Ok(MouseButton::Left),
        1 => Ok(MouseButton::Right),
        2 => Ok(MouseButton::Middle),
        3 => Ok(MouseButton::X1),
        4 => Ok(MouseButton::X2),
        other => Err(IpcError::ProtocolViolation(format!(
            "invalid stream MouseButton code {other}"
        ))),
    }
}

pub fn encode_cursor_update(msg: &AgentCursorUpdate) -> Result<IpcFrame, IpcError> {
    if let Some(shape) = &msg.update.shape {
        if shape.data.len() > MAX_CURSOR_BYTES {
            return Err(IpcError::FrameTooLarge {
                size: shape.data.len(),
                limit: MAX_CURSOR_BYTES,
            });
        }
    }
    let shape_len = msg
        .update
        .shape
        .as_ref()
        .map_or(0, |s| CURSOR_SHAPE_HEADER_LEN + s.data.len());
    let total = CURSOR_HEADER_LEN.saturating_add(shape_len);
    if total + 1 > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: total + 1,
            limit: MAX_FRAME_BYTES,
        });
    }
    let mut payload = Vec::with_capacity(total);
    payload.extend_from_slice(&msg.stream_id.to_le_bytes());
    let mut flags = 0u8;
    if msg.update.visible {
        flags |= CURSOR_FLAG_VISIBLE;
    }
    if msg.update.clear_shape {
        flags |= CURSOR_FLAG_CLEAR_SHAPE;
    }
    if msg.update.shape.is_some() {
        flags |= CURSOR_FLAG_HAS_SHAPE;
    }
    payload.push(flags);
    if let Some(shape) = &msg.update.shape {
        let kind = match shape.kind {
            CursorShapeKind::Monochrome => 0u8,
            CursorShapeKind::Color => 1u8,
            CursorShapeKind::MaskedColor => 2u8,
        };
        payload.push(kind);
        payload.extend_from_slice(&shape.width.to_le_bytes());
        payload.extend_from_slice(&shape.height.to_le_bytes());
        payload.extend_from_slice(&shape.pitch.to_le_bytes());
        payload.extend_from_slice(&shape.hotspot_x.to_le_bytes());
        payload.extend_from_slice(&shape.hotspot_y.to_le_bytes());
        payload.extend_from_slice(&shape.data);
    }
    Ok(IpcFrame::Binary(BinaryFrame {
        channel: BinaryChannelKind::CursorUpdate,
        payload,
    }))
}

pub fn decode_cursor_update(payload: &[u8]) -> Result<AgentCursorUpdate, IpcError> {
    if payload.len() < CURSOR_HEADER_LEN {
        return Err(IpcError::ProtocolViolation(format!(
            "truncated cursor binary frame: {} bytes",
            payload.len()
        )));
    }
    let stream_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let flags = payload[8];
    if (flags & !CURSOR_FLAGS_VALID_MASK) != 0 {
        return Err(IpcError::ProtocolViolation(format!(
            "unknown cursor flags: 0x{flags:02x}"
        )));
    }
    let visible = (flags & CURSOR_FLAG_VISIBLE) != 0;
    let clear_shape = (flags & CURSOR_FLAG_CLEAR_SHAPE) != 0;
    let has_shape = (flags & CURSOR_FLAG_HAS_SHAPE) != 0;

    let shape = if has_shape {
        if payload.len() < CURSOR_HEADER_LEN + CURSOR_SHAPE_HEADER_LEN {
            return Err(IpcError::ProtocolViolation(
                "truncated cursor shape header".to_owned(),
            ));
        }
        let s = &payload[CURSOR_HEADER_LEN..];
        let kind = match s[0] {
            0 => CursorShapeKind::Monochrome,
            1 => CursorShapeKind::Color,
            2 => CursorShapeKind::MaskedColor,
            other => {
                return Err(IpcError::ProtocolViolation(format!(
                    "invalid cursor shape kind {other}"
                )));
            }
        };
        let width = u32::from_le_bytes(s[1..5].try_into().unwrap());
        let height = u32::from_le_bytes(s[5..9].try_into().unwrap());
        let pitch = u32::from_le_bytes(s[9..13].try_into().unwrap());
        let hotspot_x = u32::from_le_bytes(s[13..17].try_into().unwrap());
        let hotspot_y = u32::from_le_bytes(s[17..21].try_into().unwrap());
        let data = &s[CURSOR_SHAPE_HEADER_LEN..];
        if data.len() > MAX_CURSOR_BYTES {
            return Err(IpcError::FrameTooLarge {
                size: data.len(),
                limit: MAX_CURSOR_BYTES,
            });
        }
        let shape = CursorShape {
            kind,
            width,
            height,
            pitch,
            hotspot_x,
            hotspot_y,
            data: data.to_vec(),
        };
        shape
            .validate()
            .map_err(|err| IpcError::ProtocolViolation(format!("invalid cursor shape: {err}")))?;
        Some(shape)
    } else {
        if payload.len() != CURSOR_HEADER_LEN {
            return Err(IpcError::ProtocolViolation(format!(
                "unexpected trailing cursor bytes without shape flag: {} bytes",
                payload.len() - CURSOR_HEADER_LEN
            )));
        }
        None
    };

    Ok(AgentCursorUpdate {
        stream_id,
        update: CursorUpdate {
            visible,
            shape,
            clear_shape,
        },
    })
}

pub fn encode_input_packet(packet: &AgentInputPacket) -> IpcFrame {
    let mut payload = Vec::with_capacity(32);
    match *packet {
        AgentInputPacket::StreamViewer {
            stream_id,
            input_generation,
            ref event,
        } => match event {
            StreamInputWireEvent::Pointer { x, y } => {
                payload.push(INPUT_TAG_STREAM_POINTER);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
                payload.extend_from_slice(&x.to_le_bytes());
                payload.extend_from_slice(&y.to_le_bytes());
            }
            StreamInputWireEvent::Button { button, down } => {
                payload.push(INPUT_TAG_STREAM_BUTTON);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
                payload.push(encode_mouse_button(*button));
                payload.push(u8::from(*down));
            }
            StreamInputWireEvent::Key { usage, down } => {
                payload.push(INPUT_TAG_STREAM_KEY);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
                payload.extend_from_slice(&usage.to_le_bytes());
                payload.push(u8::from(*down));
            }
            StreamInputWireEvent::Wheel { delta_x, delta_y } => {
                payload.push(INPUT_TAG_STREAM_WHEEL);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
                payload.extend_from_slice(&delta_x.to_le_bytes());
                payload.extend_from_slice(&delta_y.to_le_bytes());
            }
            StreamInputWireEvent::RelativePointer { .. }
            | StreamInputWireEvent::TouchFrame(_)
            | StreamInputWireEvent::TextCommit(_) => {
                payload.push(INPUT_TAG_STREAM_EXTENDED);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
                serde_json::to_writer(&mut payload, &event.clone().into_viewer_event())
                    .expect("serializable viewer input");
            }
            StreamInputWireEvent::ReleaseInput => {
                payload.push(INPUT_TAG_STREAM_RELEASE);
                payload.extend_from_slice(&stream_id.to_le_bytes());
                payload.extend_from_slice(&input_generation.to_le_bytes());
            }
        },
        AgentInputPacket::DesktopInject {
            focus_generation,
            motion_seq,
            input,
        } => match input {
            Input::Motion(delta) => {
                payload.push(INPUT_TAG_DESKTOP_INJECT_MOTION);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.extend_from_slice(&motion_seq.to_le_bytes());
                payload.extend_from_slice(&delta.x.to_le_bytes());
                payload.extend_from_slice(&delta.y.to_le_bytes());
            }
            Input::Key { key, down } => {
                payload.push(INPUT_TAG_DESKTOP_INJECT_KEY);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.extend_from_slice(&key.page.to_le_bytes());
                payload.extend_from_slice(&key.usage.to_le_bytes());
                payload.push(u8::from(down));
            }
            Input::Button { button, down } => {
                payload.push(INPUT_TAG_DESKTOP_INJECT_BUTTON);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.push(encode_button(button));
                payload.push(u8::from(down));
            }
            Input::Wheel { horizontal, delta } => {
                payload.push(INPUT_TAG_DESKTOP_INJECT_WHEEL);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.push(u8::from(horizontal));
                payload.extend_from_slice(&delta.to_le_bytes());
            }
        },
        AgentInputPacket::DesktopRelease {
            focus_generation,
            input,
        } => match input {
            Input::Key { key, down } => {
                payload.push(INPUT_TAG_DESKTOP_RELEASE_KEY);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.extend_from_slice(&key.page.to_le_bytes());
                payload.extend_from_slice(&key.usage.to_le_bytes());
                payload.push(u8::from(down));
            }
            Input::Button { button, down } => {
                payload.push(INPUT_TAG_DESKTOP_RELEASE_BUTTON);
                payload.extend_from_slice(&focus_generation.to_le_bytes());
                payload.push(encode_button(button));
                payload.push(u8::from(down));
            }
            Input::Motion(_) | Input::Wheel { .. } => {
                debug_assert!(false, "DesktopRelease only encodes Key or Button inputs");
            }
        },
        AgentInputPacket::DesktopRecover { focus_generation } => {
            payload.push(INPUT_TAG_DESKTOP_RECOVER);
            payload.extend_from_slice(&focus_generation.to_le_bytes());
        }
        AgentInputPacket::DesktopCapturedMotion {
            cursor,
            delta,
            left_held,
        } => {
            payload.push(INPUT_TAG_CAPTURED_MOTION);
            payload.extend_from_slice(&cursor.x.to_le_bytes());
            payload.extend_from_slice(&cursor.y.to_le_bytes());
            payload.extend_from_slice(&delta.x.to_le_bytes());
            payload.extend_from_slice(&delta.y.to_le_bytes());
            payload.push(u8::from(left_held));
        }
        AgentInputPacket::DesktopCapturedEvent { generation, input } => match input {
            Input::Motion(delta) => {
                payload.push(INPUT_TAG_CAPTURED_EVENT_MOTION);
                payload.extend_from_slice(&generation.to_le_bytes());
                payload.extend_from_slice(&delta.x.to_le_bytes());
                payload.extend_from_slice(&delta.y.to_le_bytes());
            }
            Input::Key { key, down } => {
                payload.push(INPUT_TAG_CAPTURED_EVENT_KEY);
                payload.extend_from_slice(&generation.to_le_bytes());
                payload.extend_from_slice(&key.page.to_le_bytes());
                payload.extend_from_slice(&key.usage.to_le_bytes());
                payload.push(u8::from(down));
            }
            Input::Button { button, down } => {
                payload.push(INPUT_TAG_CAPTURED_EVENT_BUTTON);
                payload.extend_from_slice(&generation.to_le_bytes());
                payload.push(encode_button(button));
                payload.push(u8::from(down));
            }
            Input::Wheel { horizontal, delta } => {
                payload.push(INPUT_TAG_CAPTURED_EVENT_WHEEL);
                payload.extend_from_slice(&generation.to_le_bytes());
                payload.push(u8::from(horizontal));
                payload.extend_from_slice(&delta.to_le_bytes());
            }
        },
    }
    IpcFrame::Binary(BinaryFrame {
        channel: BinaryChannelKind::DesktopInputEvent,
        payload,
    })
}

pub fn decode_input_packet(payload: &[u8]) -> Result<AgentInputPacket, IpcError> {
    let Some(&tag) = payload.first() else {
        return Err(IpcError::ProtocolViolation(
            "empty DesktopInputEvent binary frame".to_owned(),
        ));
    };
    let body = &payload[1..];
    match tag {
        INPUT_TAG_STREAM_POINTER if body.len() == 20 => Ok(AgentInputPacket::StreamViewer {
            stream_id: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            event: StreamInputWireEvent::Pointer {
                x: u16::from_le_bytes(body[16..18].try_into().unwrap()),
                y: u16::from_le_bytes(body[18..20].try_into().unwrap()),
            },
        }),
        INPUT_TAG_STREAM_BUTTON if body.len() == 18 => Ok(AgentInputPacket::StreamViewer {
            stream_id: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            event: StreamInputWireEvent::Button {
                button: decode_mouse_button(body[16])?,
                down: decode_bool(body[17], "stream_button.down")?,
            },
        }),
        INPUT_TAG_STREAM_KEY if body.len() == 19 => Ok(AgentInputPacket::StreamViewer {
            stream_id: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            event: StreamInputWireEvent::Key {
                usage: u16::from_le_bytes(body[16..18].try_into().unwrap()),
                down: decode_bool(body[18], "stream_key.down")?,
            },
        }),
        INPUT_TAG_STREAM_WHEEL if body.len() == 24 => Ok(AgentInputPacket::StreamViewer {
            stream_id: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            event: StreamInputWireEvent::Wheel {
                delta_x: i32::from_le_bytes(body[16..20].try_into().unwrap()),
                delta_y: i32::from_le_bytes(body[20..24].try_into().unwrap()),
            },
        }),
        INPUT_TAG_STREAM_EXTENDED
            if (17..=16 + miocube_core::desktop_stream_wire::VIEWER_CONTROL_BYTES)
                .contains(&body.len()) =>
        {
            let event: ViewerEvent = serde_json::from_slice(&body[16..])
                .map_err(|_| IpcError::ProtocolViolation("malformed stream input".into()))?;
            let event = match event {
                ViewerEvent::RelativePointer { dx, dy } => {
                    StreamInputWireEvent::RelativePointer { dx, dy }
                }
                ViewerEvent::TouchFrame(f)
                    if f.geometry_generation != 0
                        && f.seq != 0
                        && (1..=usize::from(miocube_types::desktop_stream::MAX_CONTACTS))
                            .contains(&f.contacts.len()) =>
                {
                    StreamInputWireEvent::TouchFrame(f)
                }
                ViewerEvent::TextCommit(t) if t.is_valid() => StreamInputWireEvent::TextCommit(t),
                _ => {
                    return Err(IpcError::ProtocolViolation(
                        "invalid extended stream input".into(),
                    ));
                }
            };
            Ok(AgentInputPacket::StreamViewer {
                stream_id: u64::from_le_bytes(body[..8].try_into().unwrap()),
                input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
                event,
            })
        }
        INPUT_TAG_STREAM_RELEASE if body.len() == 16 => Ok(AgentInputPacket::StreamViewer {
            stream_id: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input_generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            event: StreamInputWireEvent::ReleaseInput,
        }),
        INPUT_TAG_DESKTOP_INJECT_MOTION if body.len() == 24 => {
            Ok(AgentInputPacket::DesktopInject {
                focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                motion_seq: u64::from_le_bytes(body[8..16].try_into().unwrap()),
                input: Input::Motion(Point::new(
                    i32::from_le_bytes(body[16..20].try_into().unwrap()),
                    i32::from_le_bytes(body[20..24].try_into().unwrap()),
                )),
            })
        }
        INPUT_TAG_DESKTOP_INJECT_KEY if body.len() == 13 => Ok(AgentInputPacket::DesktopInject {
            focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            motion_seq: 0,
            input: Input::Key {
                key: PhysicalKey {
                    page: u16::from_le_bytes(body[8..10].try_into().unwrap()),
                    usage: u16::from_le_bytes(body[10..12].try_into().unwrap()),
                },
                down: decode_bool(body[12], "desktop_inject_key.down")?,
            },
        }),
        INPUT_TAG_DESKTOP_INJECT_BUTTON if body.len() == 10 => {
            Ok(AgentInputPacket::DesktopInject {
                focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                motion_seq: 0,
                input: Input::Button {
                    button: decode_button(body[8])?,
                    down: decode_bool(body[9], "desktop_inject_button.down")?,
                },
            })
        }
        INPUT_TAG_DESKTOP_INJECT_WHEEL if body.len() == 11 => Ok(AgentInputPacket::DesktopInject {
            focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            motion_seq: 0,
            input: Input::Wheel {
                horizontal: decode_bool(body[8], "desktop_inject_wheel.horizontal")?,
                delta: i16::from_le_bytes(body[9..11].try_into().unwrap()),
            },
        }),
        INPUT_TAG_DESKTOP_RELEASE_KEY if body.len() == 13 => Ok(AgentInputPacket::DesktopRelease {
            focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
            input: Input::Key {
                key: PhysicalKey {
                    page: u16::from_le_bytes(body[8..10].try_into().unwrap()),
                    usage: u16::from_le_bytes(body[10..12].try_into().unwrap()),
                },
                down: decode_bool(body[12], "desktop_release_key.down")?,
            },
        }),
        INPUT_TAG_DESKTOP_RELEASE_BUTTON if body.len() == 10 => {
            Ok(AgentInputPacket::DesktopRelease {
                focus_generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                input: Input::Button {
                    button: decode_button(body[8])?,
                    down: decode_bool(body[9], "desktop_release_button.down")?,
                },
            })
        }
        INPUT_TAG_CAPTURED_MOTION if body.len() == 17 => {
            Ok(AgentInputPacket::DesktopCapturedMotion {
                cursor: Point::new(
                    i32::from_le_bytes(body[0..4].try_into().unwrap()),
                    i32::from_le_bytes(body[4..8].try_into().unwrap()),
                ),
                delta: Point::new(
                    i32::from_le_bytes(body[8..12].try_into().unwrap()),
                    i32::from_le_bytes(body[12..16].try_into().unwrap()),
                ),
                left_held: decode_bool(body[16], "captured_motion.left_held")?,
            })
        }
        INPUT_TAG_DESKTOP_RECOVER if body.len() == 8 => Ok(AgentInputPacket::DesktopRecover {
            focus_generation: u64::from_le_bytes(body.try_into().unwrap()),
        }),
        INPUT_TAG_CAPTURED_EVENT_MOTION if body.len() == 16 => {
            Ok(AgentInputPacket::DesktopCapturedEvent {
                generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                input: Input::Motion(Point::new(
                    i32::from_le_bytes(body[8..12].try_into().unwrap()),
                    i32::from_le_bytes(body[12..16].try_into().unwrap()),
                )),
            })
        }
        INPUT_TAG_CAPTURED_EVENT_KEY if body.len() == 13 => {
            Ok(AgentInputPacket::DesktopCapturedEvent {
                generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                input: Input::Key {
                    key: PhysicalKey {
                        page: u16::from_le_bytes(body[8..10].try_into().unwrap()),
                        usage: u16::from_le_bytes(body[10..12].try_into().unwrap()),
                    },
                    down: decode_bool(body[12], "captured_event_key.down")?,
                },
            })
        }
        INPUT_TAG_CAPTURED_EVENT_BUTTON if body.len() == 10 => {
            Ok(AgentInputPacket::DesktopCapturedEvent {
                generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                input: Input::Button {
                    button: decode_button(body[8])?,
                    down: decode_bool(body[9], "captured_event_button.down")?,
                },
            })
        }
        INPUT_TAG_CAPTURED_EVENT_WHEEL if body.len() == 11 => {
            Ok(AgentInputPacket::DesktopCapturedEvent {
                generation: u64::from_le_bytes(body[0..8].try_into().unwrap()),
                input: Input::Wheel {
                    horizontal: decode_bool(body[8], "captured_event_wheel.horizontal")?,
                    delta: i16::from_le_bytes(body[9..11].try_into().unwrap()),
                },
            })
        }
        _ => Err(IpcError::ProtocolViolation(format!(
            "invalid DesktopInputEvent tag={tag} len={}",
            body.len()
        ))),
    }
}

/// Snapshot of priority egress drop/send counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PriorityEgressMetrics {
    pub p0_sent: u64,
    pub p1_sent: u64,
    pub p1_dropped: u64,
    pub p2_audio_sent: u64,
    pub p2_audio_dropped: u64,
    pub p3_video_sent: u64,
    pub p3_video_dropped: u64,
    pub idr_rearms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PriorityLane {
    P0,
    P1,
    P2,
    P3,
}

struct PriorityQueues {
    p0_control: ControlQueue<IpcFrame>,
    /// Reliable FIFO for discrete key/button/wheel/route transitions. Never silently evicted.
    p1_reliable: VecDeque<IpcFrame>,
    /// Coalescable latest stream pointer coordinate (`stream_id, input_gen, x, y`).
    p1_stream_pointer: Option<(u64, u64, u16, u16)>,
    /// Coalescable latest desktop cursor echo control message.
    p1_cursor_echo: Option<ControlMessage>,
    /// Coalescable latest cursor update (preserves shape across visibility-only deltas).
    p1_cursor_update: Option<AgentCursorUpdate>,
    /// Coalescable local edge-crossing motion delta.
    p1_captured_motion: Option<(Point, Point, bool)>,
    media: Option<MediaEgress>,
    closed: bool,
    p1_cap: usize,
    p2_cap: usize,
    p3_cap: usize,
}

struct PriorityShared {
    queues: Mutex<PriorityQueues>,
    notify: Notify,
    idr_rearm: AtomicBool,
    idr_rearm_callback: Mutex<Option<Arc<AtomicBool>>>,
    p0_sent: AtomicU64,
    p1_sent: AtomicU64,
    p1_dropped: AtomicU64,
    p2_audio_sent: AtomicU64,
    p2_audio_dropped: AtomicU64,
    p3_video_sent: AtomicU64,
    p3_video_dropped: AtomicU64,
    idr_rearms: AtomicU64,
}

/// Cloneable producer handle feeding a 4-priority single-writer IPC egress queue.
#[derive(Clone)]
pub struct PriorityEgressTx {
    shared: Arc<PriorityShared>,
}

/// Single consumer handle drained by the connection's dedicated writer task.
pub struct PriorityEgressRx {
    shared: Arc<PriorityShared>,
}

/// Creates a 4-priority egress channel (`P0 > P1 > P2 > P3`).
pub fn priority_egress_channel() -> (PriorityEgressTx, PriorityEgressRx) {
    priority_egress_channel_with_capacities(P1_INPUT_CAPACITY, P2_AUDIO_CAPACITY, P3_VIDEO_CAPACITY)
}

/// Creates a 4-priority egress channel with explicit bounded capacities for P1/P2/P3.
pub fn priority_egress_channel_with_capacities(
    p1_cap: usize,
    p2_cap: usize,
    p3_cap: usize,
) -> (PriorityEgressTx, PriorityEgressRx) {
    let shared = Arc::new(PriorityShared {
        queues: Mutex::new(PriorityQueues {
            p0_control: ControlQueue::new(P0_CONTROL_CAPACITY, P0_RELEASE_CAPACITY),
            p1_reliable: VecDeque::new(),
            p1_stream_pointer: None,
            p1_cursor_echo: None,
            p1_cursor_update: None,
            p1_captured_motion: None,
            media: None,
            closed: false,
            p1_cap: p1_cap.max(1),
            p2_cap: p2_cap.max(1),
            p3_cap: p3_cap.max(1),
        }),
        notify: Notify::new(),
        idr_rearm: AtomicBool::new(false),
        idr_rearm_callback: Mutex::new(None),
        p0_sent: AtomicU64::new(0),
        p1_sent: AtomicU64::new(0),
        p1_dropped: AtomicU64::new(0),
        p2_audio_sent: AtomicU64::new(0),
        p2_audio_dropped: AtomicU64::new(0),
        p3_video_sent: AtomicU64::new(0),
        p3_video_dropped: AtomicU64::new(0),
        idr_rearms: AtomicU64::new(0),
    });
    (
        PriorityEgressTx {
            shared: Arc::clone(&shared),
        },
        PriorityEgressRx { shared },
    )
}

fn is_p0_release(frame: &IpcFrame) -> bool {
    match frame {
        IpcFrame::Control(
            ControlMessage::StreamInputRelease { .. }
            | ControlMessage::StreamInputCommit { .. }
            | ControlMessage::DesktopInputRelease { .. }
            | ControlMessage::DesktopInputResumeLocal { .. }
            | ControlMessage::StreamStop { .. }
            | ControlMessage::Shutdown { .. },
        ) => true,
        IpcFrame::Binary(BinaryFrame {
            channel: BinaryChannelKind::DesktopInputEvent,
            payload,
        }) => matches!(
            payload.first().copied(),
            Some(
                INPUT_TAG_DESKTOP_RELEASE_KEY
                    | INPUT_TAG_DESKTOP_RELEASE_BUTTON
                    | INPUT_TAG_DESKTOP_RECOVER
            )
        ),
        _ => false,
    }
}

fn p0_coalescing_key(frame: &IpcFrame) -> Option<(u8, u64)> {
    match frame {
        IpcFrame::Control(message) => match message {
            ControlMessage::StreamUpdateSettings { stream_id, .. } => Some((0, *stream_id)),
            ControlMessage::StreamTelemetry { stream_id, .. }
            | ControlMessage::StreamObservation { stream_id, .. } => Some((1, *stream_id)),
            ControlMessage::StreamDisplaysChanged { stream_id, .. } => Some((2, *stream_id)),
            ControlMessage::StreamAudioState { stream_id, .. } => Some((3, *stream_id)),
            ControlMessage::StreamAudioEnabled { stream_id, .. } => Some((4, *stream_id)),
            ControlMessage::StreamRequestKeyframe { stream_id, .. } => Some((5, *stream_id)),
            ControlMessage::DesktopInputSnapshot { .. } => Some((6, 0)),
            ControlMessage::DesktopInputHeldState { .. } => Some((7, 0)),
            ControlMessage::DesktopInputCapture { .. } => Some((8, 0)),
            ControlMessage::StreamHostMuteChanged { .. } => Some((9, 0)),
            ControlMessage::StreamAudioExcludePid { .. } => Some((10, 0)),
            ControlMessage::StreamHostTelemetry { stream_id, .. } => Some((11, *stream_id)),
            _ => None,
        },
        _ => None,
    }
}

impl PriorityEgressTx {
    pub(crate) fn send_input_feedback(&self, feedback: AgentInputFeedback) -> bool {
        // Acks and failures are reliable P0 frames; motion success still uses
        // the coalesced P1 cursor echo.
        let mut payload = vec![INPUT_TAG_FEEDBACK];
        let Ok(()) = serde_json::to_writer(&mut payload, &feedback) else {
            return false;
        };
        self.send_p0_frame(IpcFrame::Binary(BinaryFrame {
            channel: BinaryChannelKind::DesktopInputEvent,
            payload,
        }))
    }

    /// Attaches an external keyframe request flag that is automatically set to
    /// `true` whenever a P3 video frame is dropped under backpressure.
    pub fn bind_idr_rearm_flag(&self, flag: Option<Arc<AtomicBool>>) {
        *self
            .shared
            .idr_rearm_callback
            .lock()
            .expect("idr_rearm_callback lock poisoned") = flag;
    }

    /// Consumes and resets the sticky IDR re-arm indicator set on P3 video drops.
    pub fn take_idr_rearm(&self) -> bool {
        self.shared.idr_rearm.swap(false, Ordering::AcqRel)
    }

    fn trigger_idr_rearm(&self) {
        self.shared.idr_rearm.store(true, Ordering::Release);
        self.shared.idr_rearms.fetch_add(1, Ordering::Relaxed);
        if let Some(flag) = self
            .shared
            .idr_rearm_callback
            .lock()
            .expect("idr_rearm_callback lock poisoned")
            .as_ref()
        {
            flag.store(true, Ordering::Release);
        }
    }

    /// Enqueues a bounded P0 control / release / disconnect message.
    pub fn send_p0_control(&self, msg: ControlMessage) -> bool {
        self.send_p0_frame(IpcFrame::Control(msg))
    }

    /// Returns false and closes the queue if its corresponding capacity is exhausted.
    pub fn send_p0_frame(&self, mut frame: IpcFrame) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        if let Some(key) = p0_coalescing_key(&frame) {
            q.p0_control.retain(|old| {
                if p0_coalescing_key(old) != Some(key) {
                    return true;
                }
                if let (
                    IpcFrame::Control(ControlMessage::StreamTelemetry {
                        route,
                        path_id,
                        packet_loss_delta,
                        ..
                    }),
                    IpcFrame::Control(ControlMessage::StreamTelemetry {
                        route: prior_route,
                        path_id: prior_path,
                        packet_loss_delta: lost,
                        ..
                    }),
                ) = (&mut frame, old)
                    && *route == *prior_route
                    && *path_id == *prior_path
                {
                    *packet_loss_delta = packet_loss_delta.saturating_add(*lost);
                }
                false
            });
        }
        if let Some(media) = q.media.as_mut() {
            match &frame {
                IpcFrame::Control(ControlMessage::StreamReconfigured {
                    stream_id,
                    reconfigure_epoch,
                    ..
                }) if *stream_id == media.session().stream_id => {
                    media.reset_video(*reconfigure_epoch);
                }
                IpcFrame::Control(ControlMessage::StreamAudioReset { stream_id, .. })
                    if *stream_id == media.session().stream_id =>
                {
                    // Agent audio uses an ordered barrier, not a wire epoch.
                    // Drop old queued audio before the barrier can pass it.
                    media.reset_audio(media.audio_epoch().saturating_add(1));
                }
                _ => {}
            }
        }
        let release = is_p0_release(&frame);
        if !q.p0_control.push(frame, release) {
            // End the generation promptly instead of silently losing a control
            // transition or draining stale input after saturation.
            q.p0_control.clear();
            q.p1_reliable.clear();
            q.p1_stream_pointer = None;
            q.p1_captured_motion = None;
            q.p1_cursor_echo = None;
            q.p1_cursor_update = None;
            q.media = None;
            q.p0_control.push(
                IpcFrame::Control(ControlMessage::Shutdown {
                    reason: Some("priority control queue capacity exceeded".to_owned()),
                }),
                true,
            );
            q.closed = true;
            drop(q);
            self.shared.notify.notify_one();
            return false;
        }
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Enqueues a reliable P1 discrete input event (key/button/wheel/route).
    /// NEVER silently evicts an older discrete event; returns `false` if the
    /// queue is closed or saturated so the caller can fail/release the input generation.
    pub fn send_p1_reliable(&self, frame: IpcFrame) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        let pending_motion = usize::from(q.p1_stream_pointer.is_some())
            + usize::from(q.p1_captured_motion.is_some());
        if q.closed || q.p1_reliable.len() + pending_motion + 1 > q.p1_cap {
            return false;
        }
        // A discrete event is an ordering barrier for earlier coalesced motion.
        if let Some((stream_id, input_generation, x, y)) = q.p1_stream_pointer.take() {
            q.p1_reliable
                .push_back(encode_input_packet(&AgentInputPacket::StreamViewer {
                    stream_id,
                    input_generation,
                    event: StreamInputWireEvent::Pointer { x, y },
                }));
        }
        if let Some((cursor, delta, left_held)) = q.p1_captured_motion.take() {
            q.p1_reliable.push_back(encode_input_packet(
                &AgentInputPacket::DesktopCapturedMotion {
                    cursor,
                    delta,
                    left_held,
                },
            ));
        }
        q.p1_reliable.push_back(frame);
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Coalesces a stream pointer coordinate update in P1 without evicting discrete keys.
    pub fn send_p1_stream_pointer(
        &self,
        stream_id: u64,
        input_generation: u64,
        x: u16,
        y: u16,
    ) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        if q.p1_stream_pointer
            .replace((stream_id, input_generation, x, y))
            .is_some()
        {
            self.shared.p1_dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Coalesces a cursor echo reply in P1.
    pub fn send_p1_cursor_echo(&self, point: Point, motion_seq: u64) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        if q.p1_cursor_echo
            .replace(ControlMessage::DesktopInputCursorEcho { point, motion_seq })
            .is_some()
        {
            self.shared.p1_dropped.fetch_add(1, Ordering::Relaxed);
        }
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Coalesces a stream cursor update in P1 while preserving any pending
    /// `CursorShape` across subsequent visibility-only updates.
    pub fn send_p1_cursor_update(&self, mut next: AgentCursorUpdate) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        if let Some(mut prev) = q.p1_cursor_update.take() {
            if prev.stream_id == next.stream_id {
                prev.update.merge(next.update);
                next.update = prev.update;
            }
            self.shared.p1_dropped.fetch_add(1, Ordering::Relaxed);
        }
        q.p1_cursor_update = Some(next);
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Coalesces local edge-crossing pointer motion (accumulating deltas).
    pub fn send_p1_captured_motion(&self, cursor: Point, delta: Point, left_held: bool) -> bool {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        if let Some((_, prev_delta, _)) = q.p1_captured_motion.take() {
            let combined = Point::new(
                prev_delta.x.saturating_add(delta.x),
                prev_delta.y.saturating_add(delta.y),
            );
            q.p1_captured_motion = Some((cursor, combined, left_held));
            self.shared.p1_dropped.fetch_add(1, Ordering::Relaxed);
        } else {
            q.p1_captured_motion = Some((cursor, delta, left_held));
        }
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Enqueues a generic P1 frame, routing cursor echoes to their coalescing slot
    /// and discrete events to the reliable non-evicting P1 FIFO.
    pub fn send_p1_frame(&self, frame: IpcFrame) -> bool {
        match frame {
            IpcFrame::Control(ControlMessage::DesktopInputCursorEcho { point, motion_seq }) => {
                self.send_p1_cursor_echo(point, motion_seq)
            }
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::CursorUpdate,
                ref payload,
            }) => match decode_cursor_update(payload) {
                Ok(parsed) => self.send_p1_cursor_update(parsed),
                Err(_) => self.send_p1_reliable(frame),
            },
            other => self.send_p1_reliable(other),
        }
    }

    pub fn send_p2_audio(&self, audio: AgentAudioFrame) -> bool {
        let session = SessionScope {
            stream_id: audio.stream_id,
        };
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return false;
        }
        let Some(media) = q.media.as_mut().filter(|media| media.session() == session) else {
            return false;
        };
        let scope = TrackScope {
            session,
            epoch: media.audio_epoch(),
        };
        match media.push_audio(ScopedFrame {
            scope,
            frame: audio.frame,
        }) {
            Ok(evicted) => {
                if evicted {
                    self.shared.p2_audio_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => return false,
        }
        drop(q);
        self.shared.notify.notify_one();
        true
    }

    /// Enqueues video in the live session, dropping dependent deltas on
    /// congestion and rearming the encoder at the first gap.
    pub fn send_p3_video_frame(&self, video: AgentVideoFrame) -> Result<bool, IpcError> {
        let session = SessionScope {
            stream_id: video.stream_id,
        };
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.closed {
            return Ok(false);
        }
        let Some(media) = q.media.as_mut().filter(|media| media.session() == session) else {
            return Ok(false);
        };
        let seq = video.frame.sequence;
        let is_idr = video.frame.random_access;
        let bytes = video.frame.data.len();
        let result = media.push_video(video.into())?;
        if result.dropped != 0 {
            self.shared
                .p3_video_dropped
                .fetch_add(result.dropped as u64, Ordering::Relaxed);
        }
        if result.request_keyframe {
            self.trigger_idr_rearm();
        }
        drop(q);
        if (result.dropped != 0 || result.request_keyframe)
            && crate::desktop_stream::diag_log::enabled()
        {
            crate::desktop_stream::diag_log::emit(
                "host-agent-p3",
                &format!(
                    "\"event\":\"p3_drop\",\"seq\":{},\"idr\":{},\"bytes\":{},\"dropped\":{},\"req_kf\":{}",
                    seq, is_idr, bytes, result.dropped, result.request_keyframe
                ),
            );
        }
        self.shared.notify.notify_one();
        Ok(true)
    }

    pub fn open_media_session(&self, session: SessionScope) {
        crate::desktop_stream::diag_log::refresh_enabled();
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if !q.closed {
            q.media = Some(MediaEgress::new(
                MediaWire::Agent,
                session,
                EpochScope::default(),
                q.p2_cap,
                q.p3_cap,
            ));
        }
    }

    pub fn close_media_session(&self, session: SessionScope) {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        if q.media
            .as_ref()
            .is_some_and(|media| media.session() == session)
        {
            q.media = None;
            q.p1_cursor_update = None;
            q.p1_stream_pointer = None;
        }
    }

    /// Marks the egress queue closed and wakes the writer task to drain P0 and exit.
    pub fn close(&self) {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");
        q.closed = true;
        drop(q);
        self.shared.notify.notify_one();
    }

    pub fn is_closed(&self) -> bool {
        self.shared
            .queues
            .lock()
            .expect("priority egress lock poisoned")
            .closed
    }

    pub fn metrics(&self) -> PriorityEgressMetrics {
        PriorityEgressMetrics {
            p0_sent: self.shared.p0_sent.load(Ordering::Relaxed),
            p1_sent: self.shared.p1_sent.load(Ordering::Relaxed),
            p1_dropped: self.shared.p1_dropped.load(Ordering::Relaxed),
            p2_audio_sent: self.shared.p2_audio_sent.load(Ordering::Relaxed),
            p2_audio_dropped: self.shared.p2_audio_dropped.load(Ordering::Relaxed),
            p3_video_sent: self.shared.p3_video_sent.load(Ordering::Relaxed),
            p3_video_dropped: self.shared.p3_video_dropped.load(Ordering::Relaxed),
            idr_rearms: self.shared.idr_rearms.load(Ordering::Relaxed),
        }
    }
}

enum PendingOutput {
    Frame(IpcFrame),
    Fragment(VideoFragments),
}

impl PendingOutput {
    fn encode(self) -> IpcFrame {
        match self {
            Self::Frame(frame) => frame,
            Self::Fragment(fragment) => fragment.encode(),
        }
    }
}

impl PriorityEgressRx {
    #[cfg(test)]
    fn pop_next(&self) -> Option<(PriorityLane, IpcFrame)> {
        self.take_next()
            .map(|(lane, pending)| (lane, pending.encode()))
    }

    fn take_next(&self) -> Option<(PriorityLane, PendingOutput)> {
        let mut q = self
            .shared
            .queues
            .lock()
            .expect("priority egress lock poisoned");

        // P0: Control / Release / Disconnect — strictly first.
        if let Some(frame) = q.p0_control.pop() {
            return Some((PriorityLane::P0, PendingOutput::Frame(frame)));
        }

        // P1: Reliable discrete inputs first, then coalesced pointer/motion/cursor updates.
        if let Some(frame) = q.p1_reliable.pop_front() {
            return Some((PriorityLane::P1, PendingOutput::Frame(frame)));
        }
        if let Some((stream_id, input_generation, x, y)) = q.p1_stream_pointer.take() {
            let frame = encode_input_packet(&AgentInputPacket::StreamViewer {
                stream_id,
                input_generation,
                event: StreamInputWireEvent::Pointer { x, y },
            });
            return Some((PriorityLane::P1, PendingOutput::Frame(frame)));
        }
        if let Some((cursor, delta, left_held)) = q.p1_captured_motion.take() {
            let frame = encode_input_packet(&AgentInputPacket::DesktopCapturedMotion {
                cursor,
                delta,
                left_held,
            });
            return Some((PriorityLane::P1, PendingOutput::Frame(frame)));
        }
        if let Some(echo) = q.p1_cursor_echo.take() {
            return Some((
                PriorityLane::P1,
                PendingOutput::Frame(IpcFrame::Control(echo)),
            ));
        }
        if let Some(cursor_update) = q.p1_cursor_update.take()
            && let Ok(frame) = encode_cursor_update(&cursor_update)
        {
            return Some((PriorityLane::P1, PendingOutput::Frame(frame)));
        }

        let descriptor = q.media.as_mut()?.take_next()?;
        drop(q);
        match descriptor {
            PendingMedia::Audio(frame) => Some((PriorityLane::P2, PendingOutput::Frame(frame))),
            PendingMedia::Video(fragment) => {
                Some((PriorityLane::P3, PendingOutput::Fragment(fragment)))
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.shared
            .queues
            .lock()
            .expect("priority egress lock poisoned")
            .closed
    }

    /// Dequeues the highest-priority pending frame, or returns `None` once closed and empty.
    pub async fn recv(&mut self) -> Option<IpcFrame> {
        self.recv_with_lane().await.map(|(_, frame)| frame.encode())
    }

    async fn recv_with_lane(&mut self) -> Option<(PriorityLane, PendingOutput)> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.take_next() {
                return Some(item);
            }
            if self.is_closed() {
                return None;
            }
            notified.await;
        }
    }

    /// Single-writer task draining frames strictly in `P0 > P1 > P2 > P3` order
    /// over `writer` until cancelled, closed, or a write/timeout error occurs.
    /// Shutdown draining of queued P0 frames is bounded by ONE total deadline.
    pub async fn run_writer<W>(
        mut self,
        mut writer: W,
        write_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(), IpcError>
    where
        W: AsyncWrite + Unpin,
    {
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Best-effort flush of queued P0 frames under ONE total bounded deadline.
                    let deadline = Instant::now() + SHUTDOWN_DRAIN_DEADLINE.min(write_timeout);
                    while let Some(frame) = {
                        let mut q = self
                            .shared
                            .queues
                            .lock()
                            .expect("priority egress lock poisoned");
                        q.p0_control.pop()
                    } {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        if write_frame_with_timeout(&mut writer, &frame, remaining)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        self.shared.p0_sent.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(());
                }
                item = self.recv_with_lane() => item,
            };
            let Some((lane, frame)) = next else {
                return Ok(());
            };
            match frame {
                PendingOutput::Frame(frame) => {
                    write_frame_with_timeout(&mut writer, &frame, write_timeout).await?
                }
                PendingOutput::Fragment(fragment) => {
                    let (header, chunk) = fragment.parts();
                    super::ipc::write_binary_parts_with_timeout(
                        &mut writer,
                        BinaryChannelKind::VideoFrame,
                        &header,
                        chunk,
                        write_timeout,
                    )
                    .await?;
                }
            }
            match lane {
                PriorityLane::P0 => {
                    self.shared.p0_sent.fetch_add(1, Ordering::Relaxed);
                }
                PriorityLane::P1 => {
                    self.shared.p1_sent.fetch_add(1, Ordering::Relaxed);
                }
                PriorityLane::P2 => {
                    self.shared.p2_audio_sent.fetch_add(1, Ordering::Relaxed);
                }
                PriorityLane::P3 => {
                    self.shared.p3_video_sent.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

#[cfg(test)]
mod priority_queue_tests {
    use super::*;

    fn input_packet(frame: IpcFrame) -> AgentInputPacket {
        let IpcFrame::Binary(frame) = frame else {
            panic!("expected input frame")
        };
        decode_input_packet(&frame.payload).unwrap()
    }

    #[test]
    fn pointer_motion_stays_before_its_button_barrier() {
        let (tx, rx) = priority_egress_channel();
        let button = AgentInputPacket::StreamViewer {
            stream_id: 1,
            input_generation: 2,
            event: StreamInputWireEvent::Button {
                button: MouseButton::Left,
                down: true,
            },
        };
        assert!(tx.send_p1_stream_pointer(1, 2, 100, 200));
        assert!(tx.send_p1_reliable(encode_input_packet(&button)));
        assert!(tx.send_p1_stream_pointer(1, 2, 300, 400));
        assert_eq!(
            input_packet(rx.pop_next().unwrap().1),
            AgentInputPacket::StreamViewer {
                stream_id: 1,
                input_generation: 2,
                event: StreamInputWireEvent::Pointer { x: 100, y: 200 },
            }
        );
        assert_eq!(input_packet(rx.pop_next().unwrap().1), button);
        assert_eq!(
            input_packet(rx.pop_next().unwrap().1),
            AgentInputPacket::StreamViewer {
                stream_id: 1,
                input_generation: 2,
                event: StreamInputWireEvent::Pointer { x: 300, y: 400 },
            }
        );
    }

    #[test]
    fn captured_motion_is_flushed_before_button_transition() {
        let (tx, rx) = priority_egress_channel();
        let button = AgentInputPacket::DesktopCapturedEvent {
            generation: 1,
            input: Input::Button {
                button: Button::Left,
                down: true,
            },
        };
        assert!(tx.send_p1_captured_motion(Point::new(4, 5), Point::new(1, 2), false));
        assert!(tx.send_p1_reliable(encode_input_packet(&button)));
        assert!(matches!(
            input_packet(rx.pop_next().unwrap().1),
            AgentInputPacket::DesktopCapturedMotion { .. }
        ));
        assert_eq!(input_packet(rx.pop_next().unwrap().1), button);
    }

    #[test]
    fn cursor_coalescing_preserves_clear_shape() {
        let (tx, rx) = priority_egress_channel();
        assert!(tx.send_p1_cursor_update(AgentCursorUpdate {
            stream_id: 1,
            update: CursorUpdate {
                visible: true,
                shape: None,
                clear_shape: true
            },
        }));
        assert!(tx.send_p1_cursor_update(AgentCursorUpdate {
            stream_id: 1,
            update: CursorUpdate {
                visible: false,
                shape: None,
                clear_shape: false
            },
        }));
        let IpcFrame::Binary(frame) = rx.pop_next().unwrap().1 else {
            panic!("expected cursor frame")
        };
        let update = decode_cursor_update(&frame.payload).unwrap().update;
        assert!(!update.visible);
        assert!(update.clear_shape);
    }

    #[test]
    fn ordinary_p0_capacity_leaves_independent_release_capacity() {
        let (tx, _rx) = priority_egress_channel();
        for seq in 0..P0_CONTROL_CAPACITY {
            assert!(tx.send_p0_control(ControlMessage::Ping { seq: seq as u64 }));
        }
        assert!(tx.send_p0_control(ControlMessage::StreamInputRelease {
            stream_id: 1,
            input_generation: 2
        }));
        assert!(tx.send_p0_control(ControlMessage::StreamInputCommit {
            stream_id: 1,
            reconfigure_epoch: 1,
            input_generation: 3,
        }));
        let q = tx.shared.queues.lock().unwrap();
        assert_eq!(q.p0_control.len(), P0_CONTROL_CAPACITY + 2);
    }

    #[test]
    fn p0_overflow_closes_generation_before_stale_input_is_drained() {
        let (tx, rx) = priority_egress_channel();
        for seq in 0..P0_CONTROL_CAPACITY {
            assert!(tx.send_p0_control(ControlMessage::Ping { seq: seq as u64 }));
        }
        assert!(tx.send_p1_stream_pointer(1, 1, 10, 20));
        assert!(!tx.send_p0_control(ControlMessage::Ping { seq: 1000 }));
        assert!(matches!(
            rx.pop_next(),
            Some((
                PriorityLane::P0,
                IpcFrame::Control(ControlMessage::Shutdown { .. })
            ))
        ));
        assert!(rx.pop_next().is_none());
    }

    #[test]
    fn replaceable_p0_state_keeps_only_the_latest_value() {
        let (tx, rx) = priority_egress_channel();
        assert!(tx.send_p0_control(ControlMessage::DesktopInputCapture { enabled: false }));
        assert!(tx.send_p0_control(ControlMessage::DesktopInputCapture { enabled: true }));
        assert!(matches!(
            rx.pop_next(),
            Some((
                PriorityLane::P0,
                IpcFrame::Control(ControlMessage::DesktopInputCapture { enabled: true })
            ))
        ));
        assert!(rx.pop_next().is_none());
    }

    #[test]
    fn desktop_release_packet_preserves_escape_down_and_uses_p0_release_capacity() {
        let esc_down = Input::Key {
            key: PhysicalKey {
                page: 0x07,
                usage: 0x29,
            },
            down: true,
        };
        let esc_up = Input::Key {
            key: PhysicalKey {
                page: 0x07,
                usage: 0x29,
            },
            down: false,
        };
        let frame_down = encode_desktop_release_packet(42, esc_down).expect("key release encodes");
        let frame_up = encode_desktop_release_packet(42, esc_up).expect("key up encodes");
        assert!(is_p0_release(&frame_down));
        assert!(is_p0_release(&frame_up));
        assert_eq!(
            input_packet(frame_down.clone()),
            AgentInputPacket::DesktopRelease {
                focus_generation: 42,
                input: esc_down,
            }
        );
        assert_eq!(
            input_packet(frame_up),
            AgentInputPacket::DesktopRelease {
                focus_generation: 42,
                input: esc_up,
            }
        );

        let (tx, _rx) = priority_egress_channel();
        for seq in 0..P0_CONTROL_CAPACITY {
            assert!(tx.send_p0_control(ControlMessage::Ping { seq: seq as u64 }));
        }
        assert!(
            tx.send_p0_frame(frame_down),
            "binary DesktopRelease must use reserved P0 release capacity"
        );
    }

    #[test]
    fn decode_input_packet_rejects_invalid_boolean_bytes() {
        let IpcFrame::Binary(mut frame) = encode_input_packet(&AgentInputPacket::DesktopInject {
            focus_generation: 7,
            motion_seq: 0,
            input: Input::Key {
                key: PhysicalKey {
                    page: 0x07,
                    usage: 0x04,
                },
                down: true,
            },
        }) else {
            panic!("expected binary frame");
        };
        *frame.payload.last_mut().unwrap() = 2;
        assert!(matches!(
            decode_input_packet(&frame.payload),
            Err(IpcError::ProtocolViolation(_))
        ));
    }
}

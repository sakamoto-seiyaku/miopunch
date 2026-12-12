//! Dedicated viewer media proxy messages (Conn #2).

use serde::{Deserialize, Serialize};

use crate::{
    desktop_stream::{
        AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DisplayDescriptor,
        DisplayTopology, KeyframeReason, MediaResetReason, StreamIssue, StreamSettings,
        ViewerEvent,
    },
    links::MemberPathKind,
};

/// Client -> Service messages on Conn #2 (`PipeRole::UserViewer`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UserViewerClientMessage {
    /// First control message after `Hello(UserViewer)`/`Welcome`: opens the
    /// remote QUIC `DesktopStream` viewer session to `peer` and acquires a
    /// connection-owned `StreamInputSuspension { peer }` lease in Session 0.
    Open {
        peer: String,
        settings: StreamSettings,
    },
    UpdateSettings {
        settings: StreamSettings,
    },
    SetAudioEnabled {
        enabled: bool,
    },
    RequestKeyframe {
        media_epoch: u64,
        reason: KeyframeReason,
    },
    Input {
        event: ViewerEvent,
    },
    Close,
}

/// Initial metadata returned in [`UserViewerServerMessage::Opened`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UserViewerOpenInfo {
    pub session_id: u64,
    pub media_epoch: u64,
    pub audio_epoch: u64,
    pub audio_state: AudioHostState,
    pub host_muted: bool,
    pub codec: Codec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_name: Option<String>,
    pub frame_size: (u32, u32),
    pub displays: DisplayTopology,
    pub initial_route: Option<(MemberPathKind, Option<u64>)>,
}

/// Service -> Client control messages on Conn #2 (`PipeRole::UserViewer`).
///
/// Bulk payloads (`VideoFrame` with 64 KiB fragmentation, `AudioFrame`, and
/// `CursorUpdate`) travel as `FrameKind::BinaryPayload` frames using the codecs
/// in `agent_protocol` (`media_epoch` / `audio_epoch` stored in `stream_id`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UserViewerServerMessage {
    Opened {
        info: Box<UserViewerOpenInfo>,
    },
    OpenFailed {
        issue: Option<StreamIssue>,
        message: String,
        retryable: bool,
    },
    EpochReset {
        media_epoch: u64,
        reason: Option<MediaResetReason>,
        codec: Codec,
        #[serde(skip_serializing_if = "Option::is_none")]
        encoder_name: Option<String>,
        width: u32,
        height: u32,
    },
    SequenceGap {
        media_epoch: u64,
        expected: u64,
        got: u64,
    },
    DisplaysUpdated {
        displays: Vec<DisplayDescriptor>,
        active_display_id: Option<u32>,
        mode_notice: Option<String>,
    },
    CtrlAltDelResult {
        outcome: CtrlAltDelOutcome,
        detail: Option<String>,
    },
    AudioEpochReset {
        audio_epoch: u64,
        reason: Option<AudioResetReason>,
    },
    AudioStateChanged {
        state: AudioHostState,
        host_muted: bool,
    },
    RouteUpdated {
        kind: Option<MemberPathKind>,
        rtt_ms: Option<u64>,
    },
    Closed {
        reason: Option<String>,
    },
}

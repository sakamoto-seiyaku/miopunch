//! Dedicated viewer media proxy messages (Conn #2).

use serde::{Deserialize, Serialize};

use crate::{
    desktop_stream::{
        AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DisplayDescriptor,
        DisplayTopology, KeyframeReason, MediaResetReason, Rotation, StreamIssue, StreamSettings,
        ViewerEvent, ViewerInputIntent,
    },
    links::MemberPathKind,
};

/// Client -> Service messages on Conn #2 (`PipeRole::UserViewer`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UserViewerClientMessage {
    /// First control message after `Hello(UserViewer)`/`Welcome`: opens the
    /// remote QUIC `DesktopStream` viewer session to `peer`. View-only opens
    /// must neither negotiate input nor acquire an input suspension lease.
    Open {
        peer: String,
        settings: StreamSettings,
        input_intent: ViewerInputIntent,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_codecs: Vec<Codec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_name: Option<String>,
    pub frame_size: (u32, u32),
    pub rotation: Rotation,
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
        rotation: Rotation,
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
    HostTelemetry {
        encode_us: u64,
    },
    Closed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue: Option<StreamIssue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream::InputCapabilities;

    #[test]
    fn opening_access_is_explicit_and_bounds_the_input_offer() {
        for (access, label, expected) in [
            (
                "view_only",
                ViewerInputIntent::ViewOnly,
                InputCapabilities::default(),
            ),
            (
                "interactive",
                ViewerInputIntent::Interactive,
                InputCapabilities::WINDOWS,
            ),
        ] {
            let request = UserViewerClientMessage::Open {
                peer: "peer".into(),
                settings: StreamSettings::with_codec(Codec::H264),
                input_intent: label,
            };
            let mut wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire["input_intent"], access);
            let decoded = serde_json::from_value::<UserViewerClientMessage>(wire.clone()).unwrap();
            assert_eq!(decoded, request);
            assert_eq!(label.offered(InputCapabilities::WINDOWS), expected);

            wire.as_object_mut().unwrap().remove("input_intent");
            assert!(serde_json::from_value::<UserViewerClientMessage>(wire).is_err());
        }
    }

    #[test]
    fn reset_rotation_is_per_epoch_and_never_implicitly_zero() {
        let event = UserViewerServerMessage::EpochReset {
            media_epoch: 2,
            reason: None,
            codec: Codec::H264,
            encoder_name: None,
            width: 1080,
            height: 1920,
            rotation: Rotation::R90,
        };
        let mut wire = serde_json::to_value(&event).unwrap();
        let decoded: UserViewerServerMessage = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded, event);
        wire.as_object_mut().unwrap().remove("rotation");
        assert!(serde_json::from_value::<UserViewerServerMessage>(wire).is_err());
    }
}

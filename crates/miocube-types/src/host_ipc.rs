//! Wire protocol and strongly-typed DTOs for the Session 0 Host Service <->
//! Session N User Companion double-connection Zero-HoL Named Pipe IPC.
//!
//! Two dedicated connections share `\\.\pipe\MioCube.User.<service>` (and
//! `tokio::io::duplex` in cross-platform Linux tests):
//!
//! 1. **Conn #1 (`PipeRole::UserCompanion`) — Control RPC**:
//!    Acquires the single-per-console-session `LeaseKind::UserCompanion` lease
//!    and serves request/response RPCs (`UserControlEnvelope` ->
//!    `UserControlServerMessage::Response`) plus asynchronous streaming events
//!    (`UserControlServerMessage::Event`, e.g. live 4-mode `LinkThroughput`
//!    samples and completion).
//! 2. **Conn #2 (`PipeRole::UserViewer`) — Dedicated Viewer Media Proxy**:
//!    Opened per remote watching session so 60–120 FPS encoded video never
//!    head-of-line blocks Control RPCs. Acquires a connection-owned
//!    `LeaseKind::StreamInputSuspension { peer }` lease in `LeaseRegistry` and
//!    uses the shared 64 KiB fragmented binary codecs from `agent_protocol`
//!    for video (`VideoFrame`), Opus audio (`AudioFrame`), and hardware cursor
//!    updates (`CursorUpdate`).

use std::{collections::BTreeMap, error::Error, future::Future, path::PathBuf, pin::Pin};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    NetworkId, NodeId, VerifyingKeyId,
    desktop_input::{DesktopInputEndReason, DesktopInputIssue, Edge, Point, Rect},
    desktop_stream::{
        AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DisplayDescriptor,
        DisplayTopology, EncoderBackend, KeyframeReason, MediaResetReason, StreamIssue,
        StreamSettings, ViewerEvent,
    },
    device::DeviceAction,
    files::{FileError, FileReceipt},
    links::{LinkThroughputMode, MemberPathKind},
};

/// Maximum number of concurrent in-flight Control RPC requests per connection.
pub const MAX_PENDING_USER_RPCS: usize = 64;

/// Bounded server -> client event queue for Conn #1 (e.g. LinkThroughput samples).
pub const USER_CONTROL_EVENT_CAPACITY: usize = 64;

/// Bounded egress queue capacities for Conn #2 Viewer Media Proxy (Session 0 -> Companion).
pub const USER_VIEWER_CONTROL_CAPACITY: usize = 64;
pub const USER_VIEWER_AUDIO_CAPACITY: usize = 8;
pub const USER_VIEWER_VIDEO_CAPACITY: usize = 2;

/// Owned RPC secret. Debug output is redacted and every owned copy is wiped,
/// including a request dropped while queued or during connection cancellation.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecoveryPassphrase(String);

impl From<String> for RecoveryPassphrase {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::ops::Deref for RecoveryPassphrase {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<&str> for RecoveryPassphrase {
    fn eq(&self, other: &&str) -> bool {
        self.0.as_str() == *other
    }
}

impl std::fmt::Debug for RecoveryPassphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryPassphrase([redacted])")
    }
}

impl Drop for RecoveryPassphrase {
    fn drop(&mut self) {
        // SAFETY: we have exclusive access and replace each byte with valid UTF-8.
        // Volatile writes prevent dead-store elimination before deallocation.
        unsafe {
            for byte in self.0.as_bytes_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Request envelope sent from User Companion -> Session 0 Host Service on Conn #1.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserControlEnvelope {
    pub request_id: u64,
    pub request: UserControlRequest,
}

/// Server -> User Companion messages on Conn #1.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserControlServerMessage {
    Response {
        request_id: u64,
        result: UserControlResponse,
    },
    Event {
        event: UserControlEvent,
    },
}

/// Asynchronous server-pushed events on Conn #1.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UserControlEvent {
    ThroughputSample {
        token: u64,
        peer: String,
        sample: ThroughputSampleDto,
    },
    ThroughputFinished {
        token: u64,
        peer: String,
        result: ThroughputResultDto,
    },
}

/// Control-plane RPC requests sent over Conn #1 (`PipeRole::UserCompanion`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UserControlRequest {
    Ping {
        seq: u64,
    },
    GetUiSnapshot,
    GetDiagnosticsSnapshot,
    ExportRedactedServiceLog {
        #[serde(default)]
        max_bytes: Option<usize>,
    },

    // Onboarding, identity, pairing, and device management
    CreateTeam {
        alias: Option<String>,
    },
    JoinTeam {
        invitation_text: String,
        alias: Option<String>,
    },
    StartPairing {
        alias: Option<String>,
    },
    CancelPairing,
    CreateInvitation,
    DeliverInvitation {
        pairing_text: String,
    },
    DecideAdmission {
        applicant: String,
        request_id: String,
        approve: bool,
    },
    ManageDevice {
        target: String,
        action: DeviceAction,
    },
    SaveDeviceAlias {
        alias: String,
    },
    UseSystemDeviceName,
    /// Old companions sent no passphrase. An intermediate build sent one
    /// with this tag; decode and wipe it too, but never perform the export.
    #[serde(rename = "export_recovery_card")]
    LegacyExportRecoveryCard {
        #[serde(default, skip_serializing)]
        passphrase: RecoveryPassphrase,
    },
    /// The encrypted operation deliberately does not use the legacy wire tag.
    #[serde(rename = "export_encrypted_recovery_card")]
    ExportRecoveryCard {
        passphrase: RecoveryPassphrase,
    },
    MarkRecoveryExported,
    AcknowledgeRecoverySaved,
    RetryAdmission,

    // Links, Ping, and 4-mode LinkThroughput
    PingMember {
        peer: String,
    },
    StartLinkThroughput {
        token: u64,
        peer: String,
        mode: LinkThroughputMode,
    },
    StopLinkThroughput {
        peer: String,
    },
    SetMemberDataRelayEnabled {
        enabled: bool,
    },

    // Files service
    SetFilesEnabled {
        enabled: bool,
    },
    SetFileReceiveFolder {
        folder: FileReceiveFolderDto,
    },
    SubmitFileShare {
        peer: String,
        paths: Vec<PathBuf>,
    },
    CancelFileShare {
        group: u64,
    },
    SavedFilePath {
        task: String,
    },
    CancelFile {
        task: String,
    },
    AbandonFile {
        task: String,
    },
    ClearFilePartial {
        task: String,
    },
    CheckFileResult {
        task: String,
    },
    ContinueFile {
        task: String,
        path: Option<PathBuf>,
    },
    DecideFile {
        task: String,
        approve: bool,
    },

    // Clipboard service
    SetClipboardEnabled {
        enabled: bool,
    },
    SetClipboardAccess {
        peer: String,
        allowed: bool,
    },

    // Desktop Input service
    SetDesktopInputEnabled {
        enabled: bool,
    },
    ForceReleaseDesktopInput,
    ArrangeDesktopInput {
        peer: String,
        edge: Edge,
        offset: i32,
    },
    SetDesktopInputPermission {
        peer: String,
        allowed: bool,
    },
    RefreshDesktopInputDisplay {
        peer: String,
    },
    SaveDesktopInputLayout {
        placements: Vec<PlacementDto>,
        version: Option<(u64, String)>,
    },

    // Desktop Stream host controls (master toggle, allowlist, persisted host auto-mute)
    SetDesktopStreamHostEnabled {
        enabled: bool,
    },
    SetDesktopStreamAccess {
        peer: String,
        allowed: bool,
    },
    SetDesktopStreamHostMuteEnabled {
        enabled: bool,
    },
}

/// The result of one host request, independent of how the client reaches the host.
pub type HostControlCall<'a> = Pin<
    Box<dyn Future<Output = Result<UserControlResponse, Box<dyn Error + Send + Sync>>> + Send + 'a>,
>;

/// Request/response interface used by host-facing clients. A transport failure
/// is returned separately from a host's `UserControlResponse::Error`.
pub trait HostControl: Send + Sync {
    fn call(&self, request: UserControlRequest) -> HostControlCall<'_>;

    /// False until the connected host explicitly advertises encrypted export.
    fn supports_encrypted_recovery_export(&self) -> bool {
        false
    }

    /// Attempts an emergency release without waiting behind ordinary requests.
    fn try_force_release_desktop_input(&self) -> bool;
}

/// Control-plane RPC responses sent over Conn #1 (`PipeRole::UserCompanion`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UserControlResponse {
    Ok,
    Pong {
        seq: u64,
    },
    Message {
        message: String,
    },
    Code {
        code: String,
    },
    RecoveryCard {
        card_text: String,
    },
    RedactedLog {
        text: String,
    },
    UiSnapshot {
        snapshot: Box<ServiceUiSnapshot>,
    },
    DiagnosticsSnapshot {
        snapshot: ServiceDiagnosticsSnapshot,
    },
    PingResult {
        ping: MemberPingDto,
        links: MemberLinksDto,
    },
    SavedFilePath {
        path: Option<PathBuf>,
    },
    LayoutVersion {
        version: (u64, String),
    },
    Error {
        message: String,
    },
}

/// Runtime metadata describing the Session 0 Host Service and attached Session N Agent.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceRuntimeSnapshot {
    pub service_name: String,
    pub service_pid: u32,
    pub active_log_path: Option<PathBuf>,
    pub log_error: Option<String>,
    pub agent_connected: bool,
    pub agent_session_id: Option<u32>,
    pub host_mute_enabled: bool,
}

/// Sanitized diagnostics snapshot served by Session 0 Host Service.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceDiagnosticsSnapshot {
    pub runtime: ServiceRuntimeSnapshot,
    pub suspended_peers: Vec<String>,
    pub active_companion_pid: Option<u32>,
    pub active_companion_session_id: Option<u32>,
    pub recovery_interactive_available: Option<bool>,
    pub recovery_display_modes_restored: usize,
    pub recovery_audio_mute_restored: bool,
}

/// Complete UI polling snapshot returned by `UserControlRequest::GetUiSnapshot`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceUiSnapshot {
    pub runtime: ServiceRuntimeSnapshot,
    pub stage: ServiceNodeStage,
    pub node_id: Option<String>,
    pub network_anchor: Option<NetworkId>,
    pub display_name: Option<String>,
    pub has_device_alias: bool,
    pub administrator: bool,
    pub holds_genesis: bool,
    pub pairing_code: Option<String>,
    pub devices: Vec<ServiceDeviceDto>,
    pub requests: Vec<ServiceJoinRequestDto>,
    pub links: Option<MemberLinksDto>,
    pub files: Option<ServiceFilesSnapshot>,
    pub desktop_input: Option<DesktopInputStatusDto>,
    pub desktop_stream: Option<DesktopStreamHostStatusDto>,
    pub clipboard: Option<ServiceClipboardSnapshot>,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceNodeStage {
    #[default]
    New,
    Starting,
    Pairing,
    Contacting,
    WaitingApproval,
    Joining,
    Rejected,
    Left,
    RecoveryRequired,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRoleDto {
    Administrator,
    Member,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceDeviceDto {
    pub id: String,
    pub name: Option<String>,
    pub current: bool,
    pub role: MemberRoleDto,
    pub online: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceJoinRequestDto {
    pub applicant: String,
    pub name: Option<String>,
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceFilesSnapshot {
    pub targets: Vec<String>,
    pub receiving: bool,
    pub shares: Vec<FileShareStatusDto>,
    pub tasks: Vec<FileTaskStatusDto>,
    pub receive_folder: Option<Result<(FileReceiveFolderDto, PathBuf), String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileReceiveFolderDto {
    SystemDownloads,
    ChosenDirectory { path: PathBuf },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStateDto {
    AwaitingApproval,
    Preparing,
    Transferring,
    Interrupted,
    Paused,
    Saving,
    CheckingResult,
    Cancelling,
    Complete,
    NotSent,
    ResultUnconfirmed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileTaskStatusDto {
    pub id: String,
    pub direction: String,
    pub peer: String,
    pub name: String,
    pub directory: bool,
    pub size: u64,
    pub bytes: u64,
    pub state: FileStateDto,
    pub attempts: u32,
    pub resumed_bytes: u64,
    pub receipt: Option<FileReceipt>,
    pub local_path: Option<PathBuf>,
    pub error: Option<FileError>,
    pub can_check_saved: bool,
    pub transport: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileShareStatusDto {
    pub id: u64,
    pub peer: String,
    pub items: Vec<FileShareItemDto>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileShareItemDto {
    pub entry_id: usize,
    pub task_id: String,
    pub name: String,
    pub size: u64,
    pub directory: bool,
    pub outcome: FileShareItemOutcomeDto,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileShareItemOutcomeDto {
    Queued { waiting_for_slot: bool },
    NotStarted { reason: FileError },
    FailedToStart { reason: FileError },
    InvalidSource { detail: String },
    Task { status: Box<FileTaskStatusDto> },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceClipboardSnapshot {
    pub service_status: Value,
    pub clipboard_status: Value,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopDragStatusDto {
    #[default]
    Idle,
    Hovering,
    Transferring {
        count: usize,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopInputStatusDto {
    pub capable: bool,
    pub enabled: bool,
    pub available: bool,
    pub drop_error: Option<String>,
    pub standby: Vec<String>,
    pub suspended_for_stream: Vec<String>,
    pub last_reason: Option<DesktopInputEndReason>,
    pub drag: DesktopDragStatusDto,
    pub arrangement: Option<Vec<PlacementDto>>,
    pub layout_version: Option<(u64, String)>,
    pub layout_pending_peers: Option<usize>,
    pub controlling: Option<String>,
    pub controlled_by: Option<String>,
    pub permitted_members: Vec<String>,
    pub display_sizes: BTreeMap<String, Vec<Rect>>,
    pub handoff_issue: Option<(String, DesktopInputIssue)>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopStreamHostStatusDto {
    pub enabled: bool,
    pub host_ready: bool,
    pub allowed: Vec<String>,
    pub viewer: Option<String>,
    pub encoder: Option<Codec>,
    pub encoder_backend: Option<EncoderBackend>,
    pub route: Option<MemberPathKind>,
    pub audio_state: Option<AudioHostState>,
    pub host_muted: bool,
    pub host_mute_enabled: bool,
    pub last_issue: Option<StreamIssue>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinksDto {
    pub network: NetworkId,
    pub peers: Vec<MemberLinkDto>,
    pub member_data_relay_enabled: bool,
    pub member_data_relay_available: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkDto {
    pub peer: NodeId,
    pub display_name: Option<String>,
    pub session: Option<MemberLinkSessionDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkSessionDto {
    pub id: Option<String>,
    pub paths: Vec<MemberLinkPathDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkPathDto {
    pub id: String,
    pub kind: MemberPathKind,
    pub selected: bool,
    pub address_scope: Option<String>,
    pub relay_via: Option<NodeId>,
    pub rtt_us: Option<u64>,
    pub lost_packets: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberPingStageDto {
    Ready,
    Connect,
    OpenStream,
    Send,
    Response,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingFailureDto {
    pub stage: MemberPingStageDto,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingDto {
    pub request_id: usize,
    pub network: NetworkId,
    pub session_id: Option<String>,
    pub total_time_us: u64,
    pub response_time_us: Option<u64>,
    pub failure: Option<MemberPingFailureDto>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputFailureDto {
    Busy,
    NotConnected,
    TcpUnreachable,
    PeerUnavailable,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputStopReasonDto {
    ManualStop,
    SafetyCapReached,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThroughputSampleDto {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub elapsed_ms: u64,
    pub interval_ms: u64,
    pub interval_bytes: u64,
    pub total_bytes: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub avg_mb_per_sec: f64,
    pub avg_mbps: f64,
    pub path_kind: Option<MemberPathKind>,
    pub rtt_us: Option<u64>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThroughputResultDto {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub path_kind: Option<MemberPathKind>,
    pub rtt_us: Option<u64>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
    pub stop_reason: LinkThroughputStopReasonDto,
    pub failure: Option<LinkThroughputFailureDto>,
    pub detail: Option<String>,
}

// =============================================================================
// Conn #2 (PipeRole::UserViewer) — Dedicated Viewer Media Proxy Messages
// =============================================================================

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
    pub encoder_backend: Option<EncoderBackend>,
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
        backend: EncoderBackend,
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

/// Placement of a member's monitors in the shared desktop coordinate space.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlacementDto {
    pub node: VerifyingKeyId,
    pub offset: Point,
    pub monitors: Vec<Rect>,
}

pub const DEFAULT_SERVICE_NAME: &str = "MioCubeHostService";
pub const MAX_SERVICE_NAME_LEN: usize = 64;

pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("service name must not be empty".to_owned());
    }
    if name.len() > MAX_SERVICE_NAME_LEN {
        return Err(format!(
            "service name exceeds {MAX_SERVICE_NAME_LEN} characters"
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("service name must start with an ASCII letter or digit".to_owned());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(
            "service name may only contain ASCII letters, digits, '-', '_', or '.'".to_owned(),
        );
    }
    Ok(())
}

/// Sanitizes an arbitrary service name into a deterministic Named Pipe suffix.
pub fn sanitize_pipe_component(service_name: &str) -> String {
    let sanitized: String = service_name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        DEFAULT_SERVICE_NAME.to_owned()
    } else {
        sanitized
    }
}

impl FileStateDto {
    pub fn active(self) -> bool {
        self != Self::Paused && !self.terminal()
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Complete
                | Self::NotSent
                | Self::ResultUnconfirmed
                | Self::Failed
                | Self::Cancelled
        )
    }
}

impl FileTaskStatusDto {
    /// The completed receive location on this node, if the adapter has one.
    pub fn saved_receive_path(&self) -> Option<&std::path::Path> {
        if self.state == FileStateDto::Complete && self.direction == "receive" {
            self.local_path.as_deref()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_export_wire_tags_are_distinct_and_passphrases_are_redacted() {
        let legacy = serde_json::from_str::<UserControlRequest>(r#"{"op":"export_recovery_card"}"#)
            .unwrap();
        assert!(matches!(legacy, UserControlRequest::LegacyExportRecoveryCard { .. }));
        let intermediate = serde_json::from_str::<UserControlRequest>(
            r#"{"op":"export_recovery_card","passphrase":"should never be retransmitted"}"#,
        )
        .unwrap();
        assert!(matches!(intermediate, UserControlRequest::LegacyExportRecoveryCard { .. }));
        assert_eq!(
            serde_json::to_string(&intermediate).unwrap(),
            r#"{"op":"export_recovery_card"}"#,
        );

        let secret = r#"recovery "test-secret-phrase""#;
        let request = UserControlRequest::ExportRecoveryCard {
            passphrase: secret.to_owned().into(),
        };
        assert!(!format!("{request:?}").contains("test-secret-phrase"));
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""op":"export_encrypted_recovery_card""#));
        let decoded: UserControlRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, UserControlRequest::ExportRecoveryCard { passphrase }
            if passphrase == secret));
    }
}

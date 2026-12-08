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

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use iroh::EndpointId;
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    desktop_input::{Arrangement, Edge, Placement, Rect},
    desktop_stream_experiment::{DesktopStreamStatus, ViewerEvent},
    desktop_stream_wire::{
        AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DisplayDescriptor,
        DisplayTopology, EncoderBackend, KeyframeReason, MediaResetReason, StreamIssue,
        StreamSettings,
    },
    device_operation::DeviceAction,
    file_transfer::{FileError, FileReceipt, FileState, FileTaskStatus},
    management_auth::NetworkAnchor,
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{
        FileReceiveFolder, FileShareItem, FileShareItemOutcome, FileShareStatus,
    },
    native_desktop_input::{
        DesktopDragStatus, DesktopInputEndReason, DesktopInputIssue, DesktopInputStatus,
    },
    native_link_throughput::{
        LinkThroughputFailure, LinkThroughputMode, LinkThroughputResult, LinkThroughputSample,
        LinkThroughputStopReason,
    },
    native_member_links::{
        MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality,
        MemberPing, MemberPingFailure, MemberPingStage,
    },
    path_selection::MemberPathKind,
};

/// Maximum number of concurrent in-flight Control RPC requests per connection.
pub const MAX_PENDING_USER_RPCS: usize = 64;

/// Bounded server -> client event queue for Conn #1 (e.g. LinkThroughput samples).
pub const USER_CONTROL_EVENT_CAPACITY: usize = 64;

/// Bounded egress queue capacities for Conn #2 Viewer Media Proxy (Session 0 -> Companion).
pub const USER_VIEWER_CONTROL_CAPACITY: usize = 64;
pub const USER_VIEWER_AUDIO_CAPACITY: usize = 8;
pub const USER_VIEWER_VIDEO_CAPACITY: usize = 2;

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
    ExportRecoveryCard,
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
        placements: Vec<Placement>,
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
    pub network_anchor: Option<NetworkAnchor>,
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

impl From<&FileReceiveFolder> for FileReceiveFolderDto {
    fn from(folder: &FileReceiveFolder) -> Self {
        match folder {
            FileReceiveFolder::SystemDownloads => Self::SystemDownloads,
            FileReceiveFolder::ChosenDirectory(path) => Self::ChosenDirectory { path: path.clone() },
        }
    }
}

impl From<FileReceiveFolderDto> for FileReceiveFolder {
    fn from(dto: FileReceiveFolderDto) -> Self {
        match dto {
            FileReceiveFolderDto::SystemDownloads => Self::SystemDownloads,
            FileReceiveFolderDto::ChosenDirectory { path } => Self::ChosenDirectory(path),
        }
    }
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

impl From<FileState> for FileStateDto {
    fn from(state: FileState) -> Self {
        match state {
            FileState::AwaitingApproval => Self::AwaitingApproval,
            FileState::Preparing => Self::Preparing,
            FileState::Transferring => Self::Transferring,
            FileState::Interrupted => Self::Interrupted,
            FileState::Paused => Self::Paused,
            FileState::Saving => Self::Saving,
            FileState::CheckingResult => Self::CheckingResult,
            FileState::Cancelling => Self::Cancelling,
            FileState::Complete => Self::Complete,
            FileState::NotSent => Self::NotSent,
            FileState::ResultUnconfirmed => Self::ResultUnconfirmed,
            FileState::Failed => Self::Failed,
            FileState::Cancelled => Self::Cancelled,
        }
    }
}

impl From<FileStateDto> for FileState {
    fn from(dto: FileStateDto) -> Self {
        match dto {
            FileStateDto::AwaitingApproval => Self::AwaitingApproval,
            FileStateDto::Preparing => Self::Preparing,
            FileStateDto::Transferring => Self::Transferring,
            FileStateDto::Interrupted => Self::Interrupted,
            FileStateDto::Paused => Self::Paused,
            FileStateDto::Saving => Self::Saving,
            FileStateDto::CheckingResult => Self::CheckingResult,
            FileStateDto::Cancelling => Self::Cancelling,
            FileStateDto::Complete => Self::Complete,
            FileStateDto::NotSent => Self::NotSent,
            FileStateDto::ResultUnconfirmed => Self::ResultUnconfirmed,
            FileStateDto::Failed => Self::Failed,
            FileStateDto::Cancelled => Self::Cancelled,
        }
    }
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

impl From<&FileTaskStatus> for FileTaskStatusDto {
    fn from(task: &FileTaskStatus) -> Self {
        Self {
            id: task.id.clone(),
            direction: task.direction.clone(),
            peer: task.peer.clone(),
            name: task.name.clone(),
            directory: task.directory,
            size: task.size,
            bytes: task.bytes,
            state: task.state.into(),
            attempts: task.attempts,
            resumed_bytes: task.resumed_bytes,
            receipt: task.receipt.clone(),
            local_path: task.local_path.clone(),
            error: task.error,
            can_check_saved: task.can_check_saved,
            transport: task.transport.clone(),
        }
    }
}

impl From<FileTaskStatusDto> for FileTaskStatus {
    fn from(dto: FileTaskStatusDto) -> Self {
        Self {
            id: dto.id,
            direction: dto.direction,
            peer: dto.peer,
            name: dto.name,
            directory: dto.directory,
            size: dto.size,
            bytes: dto.bytes,
            state: dto.state.into(),
            attempts: dto.attempts,
            resumed_bytes: dto.resumed_bytes,
            receipt: dto.receipt,
            local_path: dto.local_path,
            error: dto.error,
            can_check_saved: dto.can_check_saved,
            transport: dto.transport,
        }
    }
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

impl From<&FileShareStatus> for FileShareStatusDto {
    fn from(share: &FileShareStatus) -> Self {
        Self {
            id: share.id,
            peer: share.peer.clone(),
            items: share
                .items
                .iter()
                .map(|item| FileShareItemDto {
                    entry_id: item.entry_id,
                    task_id: item.task_id.clone(),
                    name: item.name.clone(),
                    size: item.size,
                    directory: item.directory,
                    outcome: match &item.outcome {
                        FileShareItemOutcome::Queued { waiting_for_slot } => {
                            FileShareItemOutcomeDto::Queued {
                                waiting_for_slot: *waiting_for_slot,
                            }
                        }
                        FileShareItemOutcome::NotStarted { reason } => {
                            FileShareItemOutcomeDto::NotStarted { reason: *reason }
                        }
                        FileShareItemOutcome::FailedToStart { reason } => {
                            FileShareItemOutcomeDto::FailedToStart { reason: *reason }
                        }
                        FileShareItemOutcome::InvalidSource { detail } => {
                            FileShareItemOutcomeDto::InvalidSource {
                                detail: detail.clone(),
                            }
                        }
                        FileShareItemOutcome::Task { status } => FileShareItemOutcomeDto::Task {
                            status: Box::new(FileTaskStatusDto::from(status.as_ref())),
                        },
                    },
                })
                .collect(),
        }
    }
}

impl From<FileShareStatusDto> for FileShareStatus {
    fn from(dto: FileShareStatusDto) -> Self {
        Self {
            id: dto.id,
            peer: dto.peer,
            items: dto
                .items
                .into_iter()
                .map(|item| FileShareItem {
                    entry_id: item.entry_id,
                    task_id: item.task_id,
                    name: item.name,
                    size: item.size,
                    directory: item.directory,
                    outcome: match item.outcome {
                        FileShareItemOutcomeDto::Queued { waiting_for_slot } => {
                            FileShareItemOutcome::Queued { waiting_for_slot }
                        }
                        FileShareItemOutcomeDto::NotStarted { reason } => {
                            FileShareItemOutcome::NotStarted { reason }
                        }
                        FileShareItemOutcomeDto::FailedToStart { reason } => {
                            FileShareItemOutcome::FailedToStart { reason }
                        }
                        FileShareItemOutcomeDto::InvalidSource { detail } => {
                            FileShareItemOutcome::InvalidSource { detail }
                        }
                        FileShareItemOutcomeDto::Task { status } => FileShareItemOutcome::Task {
                            status: Box::new((*status).into()),
                        },
                    },
                })
                .collect(),
        }
    }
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
    Transferring { count: usize },
}

impl From<DesktopDragStatus> for DesktopDragStatusDto {
    fn from(status: DesktopDragStatus) -> Self {
        match status {
            DesktopDragStatus::Idle => Self::Idle,
            DesktopDragStatus::Hovering => Self::Hovering,
            DesktopDragStatus::Transferring(count) => Self::Transferring { count },
        }
    }
}

impl From<DesktopDragStatusDto> for DesktopDragStatus {
    fn from(dto: DesktopDragStatusDto) -> Self {
        match dto {
            DesktopDragStatusDto::Idle => Self::Idle,
            DesktopDragStatusDto::Hovering => Self::Hovering,
            DesktopDragStatusDto::Transferring { count } => Self::Transferring(count),
        }
    }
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
    pub arrangement: Option<Arrangement>,
    pub layout_version: Option<(u64, String)>,
    pub layout_pending_peers: Option<usize>,
    pub controlling: Option<String>,
    pub controlled_by: Option<String>,
    pub permitted_members: Vec<String>,
    pub display_sizes: BTreeMap<String, Vec<Rect>>,
    pub handoff_issue: Option<(String, DesktopInputIssue)>,
}

impl From<&DesktopInputStatus> for DesktopInputStatusDto {
    fn from(status: &DesktopInputStatus) -> Self {
        Self {
            capable: status.capable,
            enabled: status.enabled,
            available: status.available,
            drop_error: status.drop_error.clone(),
            standby: status.standby.iter().map(ToString::to_string).collect(),
            suspended_for_stream: status
                .suspended_for_stream
                .iter()
                .map(ToString::to_string)
                .collect(),
            last_reason: status.last_reason,
            drag: status.drag.into(),
            arrangement: status.arrangement.clone(),
            layout_version: status
                .layout_version
                .map(|(v, key)| (v, key.to_string())),
            layout_pending_peers: status.layout_pending_peers,
            controlling: status.controlling.map(|k| k.to_string()),
            controlled_by: status.controlled_by.map(|k| k.to_string()),
            permitted_members: status
                .permitted_members
                .iter()
                .map(ToString::to_string)
                .collect(),
            display_sizes: status
                .display_sizes
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            handoff_issue: status
                .handoff_issue
                .map(|(k, issue)| (k.to_string(), issue)),
        }
    }
}

impl DesktopInputStatusDto {
    pub fn into_status(self) -> DesktopInputStatus {
        let parse_vk = |s: &str| s.parse::<VerifyingKey>().ok();
        DesktopInputStatus {
            capable: self.capable,
            enabled: self.enabled,
            available: self.available,
            drop_error: self.drop_error,
            standby: self.standby.iter().filter_map(|s| parse_vk(s)).collect(),
            suspended_for_stream: self
                .suspended_for_stream
                .iter()
                .filter_map(|s| parse_vk(s))
                .collect(),
            last_reason: self.last_reason,
            drag: self.drag.into(),
            arrangement: self.arrangement,
            layout_version: self
                .layout_version
                .and_then(|(v, k)| parse_vk(&k).map(|vk| (v, vk))),
            layout_pending_peers: self.layout_pending_peers,
            controlling: self.controlling.as_deref().and_then(parse_vk),
            controlled_by: self.controlled_by.as_deref().and_then(parse_vk),
            permitted_members: self
                .permitted_members
                .iter()
                .filter_map(|s| parse_vk(s))
                .collect(),
            display_sizes: self
                .display_sizes
                .into_iter()
                .filter_map(|(k, v)| parse_vk(&k).map(|vk| (vk, v)))
                .collect(),
            handoff_issue: self
                .handoff_issue
                .and_then(|(k, issue)| parse_vk(&k).map(|vk| (vk, issue))),
        }
    }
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

impl DesktopStreamHostStatusDto {
    pub fn from_status(status: &DesktopStreamStatus, host_mute_enabled: bool) -> Self {
        Self {
            enabled: status.enabled,
            host_ready: status.host_ready,
            allowed: status.allowed.iter().map(ToString::to_string).collect(),
            viewer: status.viewer.map(|v| v.to_string()),
            encoder: status.encoder,
            encoder_backend: status.encoder_backend,
            route: status.route,
            audio_state: status.audio_state,
            host_muted: status.host_muted,
            host_mute_enabled,
            last_issue: status.last_issue,
        }
    }

    pub fn into_status(self) -> DesktopStreamStatus {
        let parse_vk = |s: &str| s.parse::<VerifyingKey>().ok();
        DesktopStreamStatus {
            enabled: self.enabled,
            host_ready: self.host_ready,
            allowed: self
                .allowed
                .iter()
                .filter_map(|s| parse_vk(s))
                .collect::<BTreeSet<_>>(),
            viewer: self.viewer.as_deref().and_then(parse_vk),
            encoder: self.encoder,
            encoder_backend: self.encoder_backend,
            route: self.route,
            audio_state: self.audio_state,
            host_muted: self.host_muted,
            last_issue: self.last_issue,
            last_issue_at: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinksDto {
    pub network: NetworkAnchor,
    pub peers: Vec<MemberLinkDto>,
    pub member_data_relay_enabled: bool,
    pub member_data_relay_available: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkDto {
    pub peer: String,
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
    pub relay_via: Option<String>,
    pub rtt_us: Option<u64>,
    pub lost_packets: Option<u64>,
}

impl From<&MemberLinks> for MemberLinksDto {
    fn from(links: &MemberLinks) -> Self {
        Self {
            network: links.network.clone(),
            peers: links
                .peers
                .iter()
                .map(|peer| MemberLinkDto {
                    peer: peer.peer.to_string(),
                    display_name: peer.display_name.clone(),
                    session: peer.session.as_ref().map(|session| MemberLinkSessionDto {
                        id: session.id.clone(),
                        paths: session
                            .paths
                            .iter()
                            .map(|path| MemberLinkPathDto {
                                id: path.id.clone(),
                                kind: path.kind,
                                selected: path.selected,
                                address_scope: path
                                    .address_scope
                                    .map(|scope| scope.as_str().to_owned()),
                                relay_via: path.relay_via.map(|id| id.to_string()),
                                rtt_us: path.quality.rtt_us,
                                lost_packets: path.quality.lost_packets,
                            })
                            .collect(),
                    }),
                })
                .collect(),
            member_data_relay_enabled: links.member_data_relay_enabled,
            member_data_relay_available: links.member_data_relay_available,
        }
    }
}

impl TryFrom<MemberLinksDto> for MemberLinks {
    type Error = String;

    fn try_from(dto: MemberLinksDto) -> Result<Self, Self::Error> {
        let network = dto.network;
        let mut peers = Vec::with_capacity(dto.peers.len());
        for peer in dto.peers {
            let endpoint_id: EndpointId = peer
                .peer
                .parse()
                .map_err(|err| format!("invalid peer endpoint id: {err}"))?;
            let session = match peer.session {
                Some(session) => {
                    let mut paths = Vec::with_capacity(session.paths.len());
                    for path in session.paths {
                        let relay_via = match path.relay_via {
                            Some(raw) => Some(
                                raw.parse::<EndpointId>()
                                    .map_err(|err| format!("invalid relay_via id: {err}"))?,
                            ),
                            None => None,
                        };
                        paths.push(MemberLinkPath {
                            id: path.id,
                            kind: path.kind,
                            selected: path.selected,
                            address_scope: None,
                            relay_via,
                            quality: MemberPathQuality {
                                rtt_us: path.rtt_us,
                                lost_packets: path.lost_packets,
                            },
                        });
                    }
                    Some(MemberLinkSession {
                        id: session.id,
                        paths,
                    })
                }
                None => None,
            };
            peers.push(MemberLink {
                peer: endpoint_id,
                display_name: peer.display_name,
                session,
            });
        }
        Ok(Self {
            network,
            peers,
            member_data_relay_enabled: dto.member_data_relay_enabled,
            member_data_relay_available: dto.member_data_relay_available,
        })
    }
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

impl From<MemberPingStage> for MemberPingStageDto {
    fn from(stage: MemberPingStage) -> Self {
        match stage {
            MemberPingStage::Ready => Self::Ready,
            MemberPingStage::Connect => Self::Connect,
            MemberPingStage::OpenStream => Self::OpenStream,
            MemberPingStage::Send => Self::Send,
            MemberPingStage::Response => Self::Response,
        }
    }
}

impl From<MemberPingStageDto> for MemberPingStage {
    fn from(dto: MemberPingStageDto) -> Self {
        match dto {
            MemberPingStageDto::Ready => Self::Ready,
            MemberPingStageDto::Connect => Self::Connect,
            MemberPingStageDto::OpenStream => Self::OpenStream,
            MemberPingStageDto::Send => Self::Send,
            MemberPingStageDto::Response => Self::Response,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingFailureDto {
    pub stage: MemberPingStageDto,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingDto {
    pub request_id: usize,
    pub network: NetworkAnchor,
    pub session_id: Option<String>,
    pub total_time_us: u64,
    pub response_time_us: Option<u64>,
    pub failure: Option<MemberPingFailureDto>,
}

impl From<&MemberPing> for MemberPingDto {
    fn from(ping: &MemberPing) -> Self {
        Self {
            request_id: ping.request_id,
            network: ping.network.clone(),
            session_id: ping.session_id.clone(),
            total_time_us: ping.total_time.as_micros() as u64,
            response_time_us: ping.response_time.map(|d| d.as_micros() as u64),
            failure: ping.failure.as_ref().map(|f| MemberPingFailureDto {
                stage: f.stage.into(),
                reason: f.reason.clone(),
            }),
        }
    }
}

impl TryFrom<MemberPingDto> for MemberPing {
    type Error = String;

    fn try_from(dto: MemberPingDto) -> Result<Self, Self::Error> {
        Ok(Self {
            request_id: dto.request_id,
            network: dto.network,
            session_id: dto.session_id,
            acquisition: None,
            total_time: Duration::from_micros(dto.total_time_us),
            response_time: dto.response_time_us.map(Duration::from_micros),
            failure: dto.failure.map(|f| MemberPingFailure {
                stage: f.stage.into(),
                reason: f.reason,
            }),
        })
    }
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

impl From<LinkThroughputFailure> for LinkThroughputFailureDto {
    fn from(f: LinkThroughputFailure) -> Self {
        match f {
            LinkThroughputFailure::Busy => Self::Busy,
            LinkThroughputFailure::NotConnected => Self::NotConnected,
            LinkThroughputFailure::TcpUnreachable => Self::TcpUnreachable,
            LinkThroughputFailure::PeerUnavailable => Self::PeerUnavailable,
            LinkThroughputFailure::TimedOut => Self::TimedOut,
        }
    }
}

impl From<LinkThroughputFailureDto> for LinkThroughputFailure {
    fn from(dto: LinkThroughputFailureDto) -> Self {
        match dto {
            LinkThroughputFailureDto::Busy => Self::Busy,
            LinkThroughputFailureDto::NotConnected => Self::NotConnected,
            LinkThroughputFailureDto::TcpUnreachable => Self::TcpUnreachable,
            LinkThroughputFailureDto::PeerUnavailable => Self::PeerUnavailable,
            LinkThroughputFailureDto::TimedOut => Self::TimedOut,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputStopReasonDto {
    ManualStop,
    SafetyCapReached,
    Completed,
    Failed,
}

impl From<LinkThroughputStopReason> for LinkThroughputStopReasonDto {
    fn from(r: LinkThroughputStopReason) -> Self {
        match r {
            LinkThroughputStopReason::ManualStop => Self::ManualStop,
            LinkThroughputStopReason::SafetyCapReached => Self::SafetyCapReached,
            LinkThroughputStopReason::Completed => Self::Completed,
            LinkThroughputStopReason::Failed => Self::Failed,
        }
    }
}

impl From<LinkThroughputStopReasonDto> for LinkThroughputStopReason {
    fn from(dto: LinkThroughputStopReasonDto) -> Self {
        match dto {
            LinkThroughputStopReasonDto::ManualStop => Self::ManualStop,
            LinkThroughputStopReasonDto::SafetyCapReached => Self::SafetyCapReached,
            LinkThroughputStopReasonDto::Completed => Self::Completed,
            LinkThroughputStopReasonDto::Failed => Self::Failed,
        }
    }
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

impl From<&LinkThroughputSample> for ThroughputSampleDto {
    fn from(s: &LinkThroughputSample) -> Self {
        Self {
            mode: s.mode,
            streams: s.streams,
            elapsed_ms: s.elapsed_ms,
            interval_ms: s.interval_ms,
            interval_bytes: s.interval_bytes,
            total_bytes: s.total_bytes,
            mb_per_sec: s.mb_per_sec,
            mbps: s.mbps,
            avg_mb_per_sec: s.avg_mb_per_sec,
            avg_mbps: s.avg_mbps,
            path_kind: s.path_kind,
            rtt_us: s.rtt.map(|d| d.as_micros() as u64),
            lost_packets_delta: s.lost_packets_delta,
            path_switches: s.path_switches,
        }
    }
}

impl From<ThroughputSampleDto> for LinkThroughputSample {
    fn from(dto: ThroughputSampleDto) -> Self {
        Self {
            mode: dto.mode,
            streams: dto.streams,
            elapsed_ms: dto.elapsed_ms,
            interval_ms: dto.interval_ms,
            interval_bytes: dto.interval_bytes,
            total_bytes: dto.total_bytes,
            mb_per_sec: dto.mb_per_sec,
            mbps: dto.mbps,
            avg_mb_per_sec: dto.avg_mb_per_sec,
            avg_mbps: dto.avg_mbps,
            path_kind: dto.path_kind,
            rtt: dto.rtt_us.map(Duration::from_micros),
            lost_packets_delta: dto.lost_packets_delta,
            path_switches: dto.path_switches,
        }
    }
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

impl From<&LinkThroughputResult> for ThroughputResultDto {
    fn from(r: &LinkThroughputResult) -> Self {
        Self {
            mode: r.mode,
            streams: r.streams,
            bytes: r.bytes,
            elapsed_ms: r.elapsed_ms,
            mb_per_sec: r.mb_per_sec,
            mbps: r.mbps,
            path_kind: r.path_kind,
            rtt_us: r.rtt.map(|d| d.as_micros() as u64),
            lost_packets_delta: r.lost_packets_delta,
            path_switches: r.path_switches,
            stop_reason: r.stop_reason.into(),
            failure: r.failure.map(Into::into),
            detail: r.detail.clone(),
        }
    }
}

impl From<ThroughputResultDto> for LinkThroughputResult {
    fn from(dto: ThroughputResultDto) -> Self {
        Self {
            mode: dto.mode,
            streams: dto.streams,
            bytes: dto.bytes,
            elapsed_ms: dto.elapsed_ms,
            mb_per_sec: dto.mb_per_sec,
            mbps: dto.mbps,
            path_kind: dto.path_kind,
            rtt: dto.rtt_us.map(Duration::from_micros),
            lost_packets_delta: dto.lost_packets_delta,
            path_switches: dto.path_switches,
            stop_reason: dto.stop_reason.into(),
            failure: dto.failure.map(Into::into),
            detail: dto.detail,
        }
    }
}

/// Helper formatting `AdmissionRequest::request_id` consistently with NSH onboarding.
pub fn format_admission_request_id(request: &AdmissionRequest) -> String {
    hex::encode(request.request_id)
}

/// Maps `AdmissionStage` + flags into `ServiceNodeStage`.
pub fn map_admission_stage(
    admission: AdmissionStage,
    manual_rejected: bool,
    membership_ended: bool,
    recovery_required: bool,
    has_attempt: bool,
) -> ServiceNodeStage {
    if membership_ended {
        return ServiceNodeStage::Left;
    }
    if recovery_required {
        return ServiceNodeStage::RecoveryRequired;
    }
    if manual_rejected {
        return ServiceNodeStage::Rejected;
    }
    match admission {
        AdmissionStage::Complete => ServiceNodeStage::Ready,
        AdmissionStage::Approved | AdmissionStage::PendingMaterials => ServiceNodeStage::Joining,
        AdmissionStage::AwaitingApproval => {
            if has_attempt {
                ServiceNodeStage::WaitingApproval
            } else {
                ServiceNodeStage::Contacting
            }
        }
    }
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

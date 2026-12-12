//! Wire protocol and strongly-typed DTOs for the Session 0 Host Service <->
//! Session N User Companion Named Pipe IPC.
//!
//! The companion connections share `\\.\pipe\MioCube.User.<service>` (and
//! use `tokio::io::duplex` in cross-platform tests):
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
//! 3. **Conn #3 (`PipeRole::UserCollab`) — Collaboration Bridge**.
//! 4. **Conn #4 (`PipeRole::UserFileData`) — Dedicated File Data Plane** (reserved).

use std::{collections::BTreeMap, error::Error, future::Future, path::PathBuf, pin::Pin};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    desktop_input::{DesktopInputEndReason, DesktopInputIssue, Edge, Point, Rect},
    desktop_stream::{
        AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DisplayDescriptor,
        DisplayTopology, EncoderBackend, KeyframeReason, MediaResetReason, StreamIssue,
        StreamSettings, ViewerEvent,
    },
    device::DeviceAction,
    files::{FileError, FileReceipt},
    links::{LinkThroughputMode, MemberPathKind},
    virtual_network::{
        SubnetRouteViewDto, VirtualNetworkAclSnapshotDto, VirtualNetworkRuleEffect,
        VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
    },
};

// Keep the wire value a CIDR string, even on targets without a network backend.
fn optional_ula<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let Some(value) = Option::<String>::deserialize(input)?.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let valid = value.split_once('/').is_some_and(|(address, prefix)| {
        prefix == "48"
            && address
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|ip| ip.octets()[0] == 0xfd)
    });
    if !valid {
        return Err(serde::de::Error::custom(
            "expected an fd00::/8 ULA with prefix length 48",
        ));
    }
    Ok(Some(value))
}

/// Maximum number of concurrent in-flight Control RPC requests per connection.
pub const MAX_PENDING_USER_RPCS: usize = 64;

/// Bounded server -> client event queue for Conn #1 (e.g. LinkThroughput samples).
pub const USER_CONTROL_EVENT_CAPACITY: usize = 64;

/// Bounded egress queue capacities for Conn #2 Viewer Media Proxy (Session 0 -> Companion).
pub const USER_VIEWER_CONTROL_CAPACITY: usize = 64;
pub const USER_VIEWER_AUDIO_CAPACITY: usize = 8;
pub const USER_VIEWER_VIDEO_CAPACITY: usize = 2;

/// Identifies the running node that rendered a recovery file, including across service restarts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryExportOrigin(pub [u8; 16]);

/// Owned RPC secret. Debug output is redacted and every owned copy is wiped,
/// including a request dropped while queued or during connection cancellation.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecoveryPassphrase(String);

impl RecoveryPassphrase {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for RecoveryPassphrase {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::ops::Deref for RecoveryPassphrase {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<&str> for RecoveryPassphrase {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Debug for RecoveryPassphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for RecoveryPassphrase {
    fn drop(&mut self) {
        wipe_rpc_secret(&mut self.0);
    }
}

fn wipe_rpc_secret(secret: &mut str) {
    // SAFETY: we have exclusive access and replace each byte with valid UTF-8.
    // Volatile writes prevent dead-store elimination before deallocation.
    unsafe {
        for byte in secret.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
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

    SuspendDesktopAppsForTrayExit,
    PauseNetwork,
    ResumeNetwork,
    RunNetcheck,
    SetLocalServiceEnabled {
        service: AclService,
        enabled: bool,
    },
    SetLocalServicePeerRule {
        service: AclService,
        peer: NodeId,
        allowed: bool,
    },
    QueryRemoteProviderPolicies,
    AddServeRule {
        target: String,
        label: Option<String>,
        allowed_peers: Vec<NodeId>,
    },
    SetServeRuleEnabled {
        id: String,
        enabled: bool,
    },
    RemoveServeRule {
        id: String,
    },
    StartForward {
        peer: NodeId,
        bind_addr: String,
        target: String,
        protocol: ForwardProtocol,
    },
    StopForward {
        id: String,
    },
    VerifyRecoveryCard {
        // Only card content crosses IPC. A user path is resolved by the companion.
        payload: LocalApiSecret,
        passphrase: Option<RecoveryPassphrase>,
    },
    PrepareEncryptedBackup {
        passphrase: RecoveryPassphrase,
    },
    CreatePrecode {
        note: Option<String>,
        ttl_secs: u64,
        max_uses: u32,
    },
    RevokePrecode {
        id: DigestId,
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
    MarkRecoveryExported {
        origin: RecoveryExportOrigin,
    },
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
    SetFilesAccess {
        peer: String,
        allowed: bool,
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

    // Timed guests and remote provider ACLs
    CreateGuestInvitation {
        alias: Option<String>,
        services: Vec<String>,
        ttl_secs: u64,
    },
    ListGuests,
    RevokeGuest {
        node: String,
    },
    GetRemoteProviderPolicies,
    SetRemoteProviderPolicy {
        provider: String,
        scope: String,
        allowed: bool,
    },
    // Virtual networking uses dedicated L1/L3 rules, not the application service ACL.
    /// ReadOnly. Query the local virtual-network status.
    VirtualNetworkStatus,
    /// ReadOnly. None selects the local provider.
    VirtualNetworkAcl {
        provider: Option<VerifyingKeyId>,
    },
    /// Operator. Switch the local host's virtual network on or off.
    SetVirtualNetworkEnabled {
        enabled: bool,
    },
    /// Operator. Accept or stop accepting a route on the local host.
    AcceptSubnetRoute {
        route_id: String,
        enabled: bool,
        via6: bool,
    },
    /// Admin with genesis custody. Change the network-wide address pools.
    SetVirtualNetworkPool {
        ipv4_cidr: String,
        /// None preserves the current ULA inside the policy write lock.
        #[serde(
            default,
            rename = "ipv6_ula_cidr",
            alias = "ula_prefix",
            deserialize_with = "optional_ula"
        )]
        ula_prefix: Option<String>,
    },
    /// Operator for the local provider; Admin and network manage permission for a remote provider.
    /// None selects the local provider; a missing effect clears the selector's rule.
    SetVirtualIpRule {
        provider: Option<VerifyingKeyId>,
        peer: VerifyingKeyId,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    /// Operator for the local provider; Admin and network manage permission for a remote provider.
    /// None selects the local provider; a missing effect clears the selector's rule.
    SetSubnetRule {
        provider: Option<VerifyingKeyId>,
        route_id: String,
        peer: VerifyingKeyId,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    /// Advertise a local subnet, optionally as a backup for an existing route.
    AdvertiseSubnetRoute {
        prefix: String,
        /// Optional logical ID for a new site; never a request to join an existing site.
        #[serde(default)]
        route_id: Option<String>,
        #[serde(default, rename = "backup_for", alias = "backup_for_route_id")]
        backup_for_route_id: Option<String>,
        label: Option<String>,
    },
    /// Withdraw a subnet offer.
    WithdrawSubnetRoute {
        offer_id: DigestId,
    },
    /// Approve an offer, optionally attaching it to an existing route.
    ApproveSubnetRoute {
        offer_id: DigestId,
        /// Only the approver can confirm attachment to this existing route.
        #[serde(default, rename = "route_id", alias = "approve_as_backup_for")]
        approve_as_backup_for: Option<String>,
        priority: Option<u16>,
    },
    /// Revoke approval of a subnet offer.
    RevokeSubnetRoute {
        offer_id: DigestId,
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
        origin: RecoveryExportOrigin,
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
    GuestInvitationCreated {
        invitation_text: LocalApiSecret,
        guest_id: String,
        expires_at_unix_ms: u64,
    },
    Guests {
        guests: Vec<GuestInfoDto>,
    },
    RemoteProviderPolicies {
        policies: Vec<RemoteProviderPolicyDto>,
    },
    Netcheck(NetcheckReport),
    RemoteAcl {
        snapshot: RemoteAclSnapshot,
    },
    ForwardStarted {
        entry: ForwardRuleSummary,
    },
    RecoveryVerified(VerifyRecoveryOutcome),
    EncryptedBackup {
        /// The encrypted envelope's exact UTF-8 bytes, with wiping ownership.
        envelope: LocalApiSecret,
    },
    PrecodeCreated {
        id: DigestId,
        invitation_text: LocalApiSecret,
    },
    /// Machine-readable error for new operations; legacy RPCs keep `Error`.
    CodedError {
        code: String,
        message: String,
    },
    VirtualNetworkStatus {
        /// The wire field avoids colliding with the response enum's `status` tag.
        #[serde(rename = "network_status")]
        status: VirtualNetworkStatusDto,
    },
    VirtualNetworkAcl {
        snapshot: VirtualNetworkAclSnapshotDto,
    },
    SubnetRouteAcceptance {
        route: SubnetRouteViewDto,
    },
    SubnetOfferCreated {
        offer_id: DigestId,
    },
    SubnetRouteApproved {
        route_id: String,
        site_id: u32,
    },
}

/// Service identities in the host ACL matrix. TCP and UDP are independent.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AclService {
    Files,
    Clipboard,
    TcpForward,
    UdpForward,
    Web,
    Terminal,
    DesktopInput,
    DesktopStream,
}

impl AclService {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Clipboard => "clipboard",
            Self::TcpForward => "tcp_forward",
            Self::UdpForward => "udp_forward",
            Self::Web => "web",
            Self::Terminal => "terminal",
            Self::DesktopInput => "desktop_input",
            Self::DesktopStream => "desktop_stream",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AclServiceSummary {
    pub service: AclService,
    pub supported: bool,
    pub enabled: bool,
    /// Ready to serve, independently of the configured switch. Older hosts
    /// did not report this observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    /// Explicit entries only. Missing peers are denied by default.
    pub peer_rules: BTreeMap<NodeId, bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalAclSnapshot {
    pub provider: NodeId,
    pub services: Vec<AclServiceSummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteAclServiceSummary {
    pub provider: NodeId,
    pub service: AclService,
    pub supported: Option<bool>,
    pub enabled: Option<bool>,
    /// This node's entry as observed in the local ledger, not proof of reachability.
    pub allowed: bool,
    /// A locally observed saved revision. No remote apply receipt is available.
    pub saved_revision: Option<DigestId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteAclSnapshot {
    pub subject: NodeId,
    pub services: Vec<RemoteAclServiceSummary>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeRuleProtocol {
    Tcp,
    Udp,
    WebTcp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServeRuleSummary {
    pub id: String,
    pub name: String,
    pub protocol: ServeRuleProtocol,
    pub target: std::net::SocketAddr,
    pub enabled: bool,
    pub allowed_peers: Vec<NodeId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardProtocol {
    Tcp,
    Udp,
}

impl ForwardProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// A bound background listener. Binding does not establish upstream reachability.
pub type ForwardRuleSummary = LocalApiForwardEntryDto;

/// Redacted host projection of the native netcheck report. Endpoint address
/// prefixes are masked and port zero means the observed port was withheld.
pub type NetcheckReport = LocalApiNetcheckDto;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VerifyRecoveryOutcome {
    pub ok: bool,
    pub network_id: Option<NetworkId>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrecodeState {
    Active,
    Revoked,
    Expired,
    Exhausted,
    Stopped,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrecodeSummary {
    /// Non-bearer identifier; use its prefix as the masked list label.
    pub id: DigestId,
    pub redeemer: NodeId,
    pub note: Option<String>,
    pub expires_at_unix_ms: u64,
    pub max_uses: Option<u64>,
    pub saved_uses: Option<u64>,
    pub count_trusted: bool,
    pub state: PrecodeState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuestSummary {
    pub id: DigestId,
    pub node: Option<NodeId>,
    pub alias: Option<String>,
    pub provider: NodeId,
    pub service: AclService,
    pub expires_at_unix_ms: u64,
    pub active: bool,
    /// The ledger records termination, whether revoked by the host or ended by the guest.
    pub ended: bool,
}

/// Feature inventory for the running host. A missing section was unavailable;
/// an empty list in a present section is an observed empty inventory.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostFeaturesSnapshot {
    pub local_acl: Option<LocalAclSnapshot>,
    pub remote_acl: Option<RemoteAclSnapshot>,
    pub serve_rules: Vec<ServeRuleSummary>,
    pub forward_rules: Option<Vec<ForwardRuleSummary>>,
    pub precodes: Option<Vec<PrecodeSummary>>,
    pub guests: Option<Vec<GuestSummary>>,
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
    /// Additive extension to ServiceUiSnapshot, without changing its struct literals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<HostFeaturesSnapshot>,
    /// Effective local authority of the authenticated Conn #1 UI snapshot caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_access_tier: Option<LocalApiAccessTier>,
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
    Paused,
    Guest(GuestPhase),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestPhase {
    Pending,
    Active,
    Ended,
    Expired,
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
    #[serde(default)]
    pub allowed_peers: Vec<String>,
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

/// Timed guest grant for a bound guest node.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuestInfoDto {
    pub node: String,
    pub alias: Option<String>,
    pub services: Vec<String>,
    pub expires_at_unix_ms: u64,
    pub active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteProviderPolicyDto {
    pub provider: String,
    pub scope: String,
    pub allowed: bool,
}

// LocalAPI control messages use MCIP JSON frames on all native transports.

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiAccessTier {
    Admin,
    Operator,
    ReadOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalApiEnvelope {
    pub request_id: u64,
    pub request: LocalApiRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalApiServerMessage {
    Response {
        request_id: u64,
        result: LocalApiResponse,
    },
    Event {
        event: LocalApiEvent,
    },
}

/// Requests own any credential strings and wipe them on drop. Match by
/// reference when accessing fields; move secrets into a wiping owner if needed.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalApiRequest {
    Ping {
        seq: u64,
    },
    Status,
    Up,
    Down,
    Init {
        alias: Option<String>,
    },
    /// Admin only. Send after durably saving the recovery card from
    /// initialization. Returns [`LocalApiResponse::Ok`] once recorded.
    AcknowledgeRecoverySaved,
    Join {
        credential: LocalApiSecret,
        alias: Option<String>,
        precode: bool,
    },
    PairStart {
        alias: Option<String>,
    },
    PairCancel,
    SetConfig {
        alias: Option<String>,
        operator: Option<String>,
        clear_operator: bool,
    },
    Peers,
    PeerPing {
        peer: String,
        count: u32,
    },
    Netcheck,
    Links {
        peer: Option<String>,
        throughput: bool,
    },
    InviteOneTime,
    InvitePrecode {
        max_uses: u32,
        ttl_secs: u64,
    },
    InviteGuest {
        alias: Option<String>,
        services: Vec<String>,
        ttl_secs: u64,
    },
    ListRequests,
    ApproveRequest {
        request_id: String,
    },
    RejectRequest {
        request_id: String,
    },
    AclGet,
    AclSetService {
        service: String,
        enabled: bool,
    },
    AclSetPeerRule {
        peer: String,
        service: String,
        allowed: bool,
    },
    ServeList,
    ServeAdd {
        target: String,
        label: Option<String>,
        allowed_peers: Vec<String>,
    },
    ServeRemove {
        target: String,
    },
    ForwardList,
    ForwardAddBg {
        peer: String,
        bind_addr: String,
        target: String,
        protocol: String,
    },
    ForwardRemove {
        id: String,
    },
    FilesList,
    FileApprove {
        task_id: String,
    },
    FileReject {
        task_id: String,
    },
    FileCancel {
        task_id: String,
    },
    FileResume {
        task_id: String,
    },
    BackupExport {
        passphrase: RecoveryPassphrase,
    },
    BackupImport {
        bytes_b64: String,
        passphrase: RecoveryPassphrase,
    },
    RecoveryCardExport {
        passphrase: RecoveryPassphrase,
    },
    RecoveryCardExportPaper {
        confirm_plaintext_paper: bool,
    },
    RecoveryCardVerify {
        card_text: String,
        passphrase: Option<RecoveryPassphrase>,
    },
    LeaveNetwork {
        confirm: bool,
    },
    ReapplyAfterRemoval,
    AdminAction {
        action: LocalApiAdminAction,
    },
    ExportRedactedLog {
        max_bytes: Option<usize>,
    },
    /// Dedicated connection: after StreamOpened the only permitted control
    /// requests are StreamResize and StreamClose for that connection's stream.
    OpenStream {
        stream: LocalApiStreamSpec,
    },
    StreamResize {
        stream_id: u64,
        cols: u16,
        rows: u16,
    },
    StreamClose {
        stream_id: u64,
    },
    // Virtual networking uses dedicated L1/L3 rules, not the application service ACL.
    /// ReadOnly. Query the local virtual-network status.
    VirtualNetworkStatus,
    /// ReadOnly. None selects the local provider.
    VirtualNetworkAcl {
        provider: Option<VerifyingKeyId>,
    },
    /// Operator. Switch the local host's virtual network on or off.
    SetVirtualNetworkEnabled {
        enabled: bool,
    },
    /// Operator. Sign a claim for the selected local address families.
    /// Returns the updated virtual-network status.
    ClaimVirtualIp {
        ipv4_salt: Option<u32>,
        ipv6_salt: Option<u32>,
    },
    /// Operator. Accept or stop accepting a route on the local host.
    AcceptSubnetRoute {
        route_id: String,
        enabled: bool,
        via6: bool,
    },
    /// Admin with genesis custody. Change the network-wide address pools.
    SetVirtualNetworkPool {
        ipv4_cidr: String,
        /// None preserves the current ULA inside the policy write lock.
        #[serde(
            default,
            rename = "ipv6_ula_cidr",
            alias = "ula_prefix",
            deserialize_with = "optional_ula"
        )]
        ula_prefix: Option<String>,
    },
    /// Operator for the local provider; Admin and network manage permission for a remote provider.
    /// None selects the local provider; a missing effect clears the selector's rule.
    SetVirtualIpRule {
        provider: Option<VerifyingKeyId>,
        peer: VerifyingKeyId,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    /// Operator for the local provider; Admin and network manage permission for a remote provider.
    /// None selects the local provider; a missing effect clears the selector's rule.
    SetSubnetRule {
        provider: Option<VerifyingKeyId>,
        route_id: String,
        peer: VerifyingKeyId,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    /// Advertise a local subnet, optionally as a backup for an existing route.
    AdvertiseSubnetRoute {
        prefix: String,
        /// Optional logical ID for a new site; never a request to join an existing site.
        #[serde(default)]
        route_id: Option<String>,
        #[serde(default, rename = "backup_for", alias = "backup_for_route_id")]
        backup_for_route_id: Option<String>,
        label: Option<String>,
    },
    /// Withdraw a subnet offer.
    WithdrawSubnetRoute {
        offer_id: DigestId,
    },
    /// Approve an offer, optionally attaching it to an existing route.
    ApproveSubnetRoute {
        offer_id: DigestId,
        /// Only the approver can confirm attachment to this existing route.
        #[serde(default, rename = "route_id", alias = "approve_as_backup_for")]
        approve_as_backup_for: Option<String>,
        priority: Option<u16>,
    },
    /// Revoke approval of a subnet offer.
    RevokeSubnetRoute {
        offer_id: DigestId,
    },
}

impl std::fmt::Debug for LocalApiRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Log the operation, never request arguments.
        f.write_str(match self {
            Self::Ping { .. } => "Ping",
            Self::Status => "Status",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Init { .. } => "Init",
            Self::AcknowledgeRecoverySaved => "AcknowledgeRecoverySaved",
            Self::Join { .. } => "Join",
            Self::PairStart { .. } => "PairStart",
            Self::PairCancel => "PairCancel",
            Self::SetConfig { .. } => "SetConfig",
            Self::Peers => "Peers",
            Self::PeerPing { .. } => "PeerPing",
            Self::Netcheck => "Netcheck",
            Self::Links { .. } => "Links",
            Self::InviteOneTime => "InviteOneTime",
            Self::InvitePrecode { .. } => "InvitePrecode",
            Self::InviteGuest { .. } => "InviteGuest",
            Self::ListRequests => "ListRequests",
            Self::ApproveRequest { .. } => "ApproveRequest",
            Self::RejectRequest { .. } => "RejectRequest",
            Self::AclGet => "AclGet",
            Self::AclSetService { .. } => "AclSetService",
            Self::AclSetPeerRule { .. } => "AclSetPeerRule",
            Self::ServeList => "ServeList",
            Self::ServeAdd { .. } => "ServeAdd",
            Self::ServeRemove { .. } => "ServeRemove",
            Self::ForwardList => "ForwardList",
            Self::ForwardAddBg { .. } => "ForwardAddBg",
            Self::ForwardRemove { .. } => "ForwardRemove",
            Self::FilesList => "FilesList",
            Self::FileApprove { .. } => "FileApprove",
            Self::FileReject { .. } => "FileReject",
            Self::FileCancel { .. } => "FileCancel",
            Self::FileResume { .. } => "FileResume",
            Self::BackupExport { .. } => "BackupExport",
            Self::BackupImport { .. } => "BackupImport",
            Self::RecoveryCardExport { .. } => "RecoveryCardExport",
            Self::RecoveryCardExportPaper { .. } => "RecoveryCardExportPaper",
            Self::RecoveryCardVerify { .. } => "RecoveryCardVerify",
            Self::LeaveNetwork { .. } => "LeaveNetwork",
            Self::ReapplyAfterRemoval => "ReapplyAfterRemoval",
            Self::AdminAction { .. } => "AdminAction",
            Self::ExportRedactedLog { .. } => "ExportRedactedLog",
            Self::OpenStream { .. } => "OpenStream",
            Self::StreamResize { .. } => "StreamResize",
            Self::StreamClose { .. } => "StreamClose",
            Self::VirtualNetworkStatus => "VirtualNetworkStatus",
            Self::VirtualNetworkAcl { .. } => "VirtualNetworkAcl",
            Self::SetVirtualNetworkEnabled { .. } => "SetVirtualNetworkEnabled",
            Self::ClaimVirtualIp { .. } => "ClaimVirtualIp",
            Self::AcceptSubnetRoute { .. } => "AcceptSubnetRoute",
            Self::SetVirtualNetworkPool { .. } => "SetVirtualNetworkPool",
            Self::SetVirtualIpRule { .. } => "SetVirtualIpRule",
            Self::SetSubnetRule { .. } => "SetSubnetRule",
            Self::AdvertiseSubnetRoute { .. } => "AdvertiseSubnetRoute",
            Self::WithdrawSubnetRoute { .. } => "WithdrawSubnetRoute",
            Self::ApproveSubnetRoute { .. } => "ApproveSubnetRoute",
            Self::RevokeSubnetRoute { .. } => "RevokeSubnetRoute",
        })
    }
}

impl Drop for LocalApiRequest {
    fn drop(&mut self) {
        match self {
            Self::BackupImport { bytes_b64, .. } => wipe_rpc_secret(bytes_b64),
            Self::RecoveryCardVerify { card_text, .. } => wipe_rpc_secret(card_text),
            _ => {}
        }
    }
}

/// A secret string carried verbatim on the wire, redacted in Debug and wiped on drop.
pub type LocalApiSecret = RecoveryPassphrase;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalApiAdminAction {
    RoleSet {
        peer: String,
        role: MemberRoleDto,
    },
    StrongRemove {
        peer: String,
        confirm: bool,
    },
    CustodyStatus,
    RotationStatus,
    RotationTrigger,
    MigrationStatus,
    ReplacementExport {
        passphrase: RecoveryPassphrase,
    },
    ReplacementImport {
        bytes_b64: LocalApiSecret,
        passphrase: RecoveryPassphrase,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalApiStreamSpec {
    Terminal {
        peer: String,
        workspace: Option<String>,
        /// None opens an interactive terminal; Some runs the command once.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        cols: u16,
        rows: u16,
    },
    ForwardForeground {
        peer: String,
        bind_addr: String,
        target: String,
        protocol: String,
    },
    FileSend {
        peer: String,
        relative_name: String,
        total_bytes: u64,
        sha256_hex: String,
    },
    /// Read a completed receive task from a private snapshot verified against
    /// the receipt returned in [`LocalApiResponse::StreamOpened`].
    FileRecv { task_id: String },
}

impl std::fmt::Debug for LocalApiStreamSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Terminal {
                peer,
                workspace,
                command,
                cols,
                rows,
            } => f
                .debug_struct("Terminal")
                .field("peer", peer)
                .field("workspace", workspace)
                .field("command", &command.as_ref().map(|_| "[REDACTED]"))
                .field("cols", cols)
                .field("rows", rows)
                .finish(),
            Self::ForwardForeground {
                peer,
                bind_addr,
                target,
                protocol,
            } => f
                .debug_struct("ForwardForeground")
                .field("peer", peer)
                .field("bind_addr", bind_addr)
                .field("target", target)
                .field("protocol", protocol)
                .finish(),
            Self::FileSend {
                peer,
                relative_name,
                total_bytes,
                sha256_hex,
            } => f
                .debug_struct("FileSend")
                .field("peer", peer)
                .field("relative_name", relative_name)
                .field("total_bytes", total_bytes)
                .field("sha256_hex", sha256_hex)
                .finish(),
            Self::FileRecv { task_id } => f
                .debug_struct("FileRecv")
                .field("task_id", task_id)
                .finish(),
        }
    }
}

impl Drop for LocalApiStreamSpec {
    fn drop(&mut self) {
        if let Self::Terminal {
            command: Some(command),
            ..
        } = self
        {
            wipe_rpc_secret(command);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalApiResponse {
    Ok,
    Pong {
        seq: u64,
    },
    Status {
        snapshot: LocalApiStatusDto,
    },
    PairingStarted {
        pairing_text: LocalApiSecret,
    },
    Peers {
        peers: Vec<LocalApiPeerDto>,
    },
    PeerPing {
        peer: NodeId,
        replies: Vec<MemberPingDto>,
    },
    Netcheck {
        report: LocalApiNetcheckDto,
    },
    Links {
        links: MemberLinksDto,
    },
    Invitation {
        invitation_text: LocalApiSecret,
    },
    GuestInvitation {
        invitation_text: LocalApiSecret,
        guest_id: String,
        expires_at_unix_ms: u64,
    },
    Requests {
        requests: Vec<ServiceJoinRequestDto>,
    },
    Acl {
        services: Vec<LocalApiServiceAclDto>,
    },
    Serve {
        entries: Vec<LocalApiServeEntryDto>,
    },
    Forwards {
        entries: Vec<LocalApiForwardEntryDto>,
    },
    ForwardAdded {
        entry: LocalApiForwardEntryDto,
    },
    Files {
        tasks: Vec<FileTaskStatusDto>,
    },
    Backup {
        bytes_b64: LocalApiSecret,
    },
    RecoveryCard {
        card_text: LocalApiSecret,
    },
    RecoveryCardVerified {
        network_id: NetworkId,
    },
    AdminAction {
        result: LocalApiAdminResult,
    },
    RedactedLog {
        text: String,
    },
    StreamOpened {
        stream_id: u64,
        /// Required for `FileRecv` and omitted for other streams. The daemon
        /// must verify the snapshot against this receipt before opening the
        /// stream. The client must require the requested task ID in `id`,
        /// a clean close, exactly `size` bytes and a matching lowercase hex
        /// SHA-256 digest in `sha256` before publishing the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<FileReceipt>,
    },
    Error {
        code: LocalApiErrorCode,
        message: String,
    },
    VirtualNetworkStatus {
        /// The wire field avoids colliding with the response enum's `status` tag.
        #[serde(rename = "network_status")]
        status: VirtualNetworkStatusDto,
    },
    VirtualNetworkAcl {
        snapshot: VirtualNetworkAclSnapshotDto,
    },
    SubnetRouteAcceptance {
        route: SubnetRouteViewDto,
    },
    SubnetOfferCreated {
        offer_id: DigestId,
    },
    SubnetRouteApproved {
        route_id: String,
        site_id: u32,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LocalApiEvent {
    ThroughputSample {
        request_id: u64,
        peer: NodeId,
        sample: ThroughputSampleDto,
    },
    ThroughputFinished {
        request_id: u64,
        peer: NodeId,
        result: ThroughputResultDto,
    },
    PingReply {
        request_id: u64,
        peer: NodeId,
        reply: MemberPingDto,
    },
    /// Lifecycle notification. The open response carries any file receipt.
    StreamOpened { request_id: u64, stream_id: u64 },
    StreamClosed {
        stream_id: u64,
        error: Option<LocalApiErrorCode>,
        /// Remote process status for completed one-shot terminal commands,
        /// including nonzero exits. Omit for interactive terminals, non-command
        /// streams and failures reported in `error`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    Progress {
        request_id: u64,
        completed: u64,
        total: Option<u64>,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiErrorCode {
    PermissionDenied,
    Unconfigured,
    NotRunning,
    Removed,
    AmbiguousPeer,
    PeerNotFound,
    NotFound,
    InvalidArgument,
    ConfirmationRequired,
    NoInteractiveCompanion,
    UpgradeRequired,
    Busy,
    Conflict,
    Cancelled,
    TimedOut,
    Unsupported,
    Internal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiStage {
    Unconfigured,
    Starting,
    Pairing,
    WaitingApproval,
    Joining,
    Rejected,
    Running,
    Down,
    Removed,
    RecoveryRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiHostMode {
    WindowsService,
    Standalone,
    UnixDaemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiPendingAction {
    AdmissionApproval,
    RecoveryCardExport,
    ReapplyAfterRemoval,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiStatusDto {
    pub stage: LocalApiStage,
    pub node_id: Option<NodeId>,
    pub network_id: Option<NetworkId>,
    pub host_mode: LocalApiHostMode,
    pub access_tier: LocalApiAccessTier,
    pub operator: Option<String>,
    pub alias: Option<String>,
    pub active_services: Vec<String>,
    pub pending_actions: Vec<LocalApiPendingAction>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiPeerDto {
    pub node_id: NodeId,
    pub alias: Option<String>,
    pub role: MemberRoleDto,
    pub online: bool,
    pub active_services: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiNetcheckDto {
    pub captured_at_unix_ms: u64,
    pub udp_available: bool,
    pub local_ipv4: Option<bool>,
    pub local_ipv6: Option<bool>,
    pub ipv4: Option<LocalApiObservedEndpointDto>,
    pub ipv6: Option<LocalApiObservedEndpointDto>,
    pub mapping_varies_by_dest_ip: Option<bool>,
    pub hairpinning: Option<bool>,
    pub upnp: Option<bool>,
    pub nat_pmp: Option<bool>,
    pub pcp: Option<bool>,
    pub preferred_relay: Option<String>,
    pub relays: Vec<LocalApiRelayLatencyDto>,
    pub captive_portal_suspected: Option<bool>,
    pub summary_zh: String,
    pub summary_code: LocalApiNetcheckSummary,
    pub diagnostics_redacted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiObservedEndpointDto {
    pub address: std::net::SocketAddr,
    pub mapping_varies_by_dest_ip: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiRelayLatencyDto {
    pub name: String,
    pub url: String,
    pub rtt_ms: Option<u64>,
    pub reachable: bool,
    pub preferred: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiNetcheckSummary {
    DirectReady,
    SymmetricNatRelayFallback,
    RelayOnly,
    UdpRestricted,
    Offline,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiServiceAclDto {
    pub service: String,
    pub enabled: bool,
    pub peer_rules: BTreeMap<NodeId, bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiServeEntryDto {
    pub target: String,
    pub label: Option<String>,
    pub allowed_peers: Vec<NodeId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiForwardEntryDto {
    pub id: String,
    pub peer: NodeId,
    pub bind_addr: String,
    pub target: String,
    pub protocol: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalApiAdminResult {
    CustodyStatus {
        holder: Option<VerifyingKeyId>,
        holds_genesis: bool,
    },
    RotationStatus {
        stage: Option<String>,
        pending_peers: Vec<VerifyingKeyId>,
    },
    MigrationStatus {
        stage: Option<String>,
        destination: Option<NetworkId>,
    },
    ReplacementExport {
        bytes_b64: LocalApiSecret,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_network_requests_match_across_control_transports() {
        let id = "01".repeat(32);
        let offer = "02".repeat(32);
        let selector = serde_json::json!({"proto": "udp", "port_start": 53, "port_end": 53});
        let requests = vec![
            serde_json::json!({"op": "virtual_network_status"}),
            serde_json::json!({"op": "virtual_network_acl", "provider": null}),
            serde_json::json!({"op": "set_virtual_network_enabled", "enabled": true}),
            serde_json::json!({"op": "accept_subnet_route", "route_id": "r", "enabled": true, "via6": true}),
            serde_json::json!({"op": "set_virtual_network_pool", "ipv4_cidr": "100.64.0.0/10", "ipv6_ula_cidr": "fd12:3456:789a::/48"}),
            serde_json::json!({"op": "set_virtual_ip_rule", "provider": null, "peer": id, "selector": selector, "effect": null}),
            serde_json::json!({"op": "set_subnet_rule", "provider": id, "route_id": "r", "peer": id, "sub_prefix": null, "selector": selector, "effect": "deny"}),
            serde_json::json!({"op": "advertise_subnet_route", "prefix": "192.168.1.0/24", "route_id": "branch", "backup_for": null, "label": "Office"}),
            serde_json::json!({"op": "advertise_subnet_route", "prefix": "192.168.1.0/24", "route_id": null, "backup_for": "branch", "label": null}),
            serde_json::json!({"op": "withdraw_subnet_route", "offer_id": offer}),
            serde_json::json!({"op": "approve_subnet_route", "offer_id": offer, "route_id": "r", "priority": 5}),
            serde_json::json!({"op": "revoke_subnet_route", "offer_id": offer}),
        ];
        for json in requests {
            let control: UserControlRequest = serde_json::from_value(json.clone()).unwrap();
            let local: LocalApiRequest = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(serde_json::to_value(control).unwrap(), json);
            assert_eq!(serde_json::to_value(&local).unwrap(), json);
            assert!(!format!("{local:?}").contains(&id));
        }
    }

    #[test]
    fn local_claim_virtual_ip_has_optional_per_family_salts() {
        let json = serde_json::json!({
            "op": "claim_virtual_ip", "ipv4_salt": 42, "ipv6_salt": null
        });
        let request: LocalApiRequest = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(
            &request,
            LocalApiRequest::ClaimVirtualIp {
                ipv4_salt: Some(42),
                ipv6_salt: None
            }
        ));
        assert_eq!(format!("{request:?}"), "ClaimVirtualIp");
        assert_eq!(serde_json::to_value(&request).unwrap(), json);

        let ipv6: LocalApiRequest =
            serde_json::from_str(r#"{"op":"claim_virtual_ip","ipv6_salt":0}"#).unwrap();
        assert!(matches!(
            &ipv6,
            LocalApiRequest::ClaimVirtualIp {
                ipv4_salt: None,
                ipv6_salt: Some(0)
            }
        ));
    }

    #[test]
    fn virtual_network_responses_match_across_control_transports() {
        let id = "01".repeat(32);
        let responses = vec![
            serde_json::json!({"status": "virtual_network_status", "network_status": {
                "supported": false, "unsupported_reason": "unsupported", "enabled": false,
                "running": false, "interface_name": null, "mtu": 1280,
                "pool": {"ipv4_cidr": "100.64.0.0/10", "ipv6_ula_cidr": "fd12:3456:789a::/48", "is_custom": false},
                "local_ipv4": null, "local_ipv6": null, "local_conflict_unresolved": false,
                "peers": [], "routes": [], "local_physical_subnets": [],
                "active_conntrack_flows": 0, "active_snat_flows": 0,
                "can_edit_pool": false, "can_manage_routes": false,
                "overlay_probe_state": {"state": "checked"}, "pool_overlay_warnings": []
            }}),
            serde_json::json!({"status": "virtual_network_acl", "snapshot": {
                "provider": id, "virtual_ip_rules": [], "subnet_rules": []
            }}),
            serde_json::json!({"status":"subnet_route_acceptance", "route": {
                "route_id":"branch", "site_id":7, "prefix":"192.168.10.0/24", "via6_prefix":"fd01:0:0:4601:0:7::/96",
                "label":null, "primary_provider":null, "active_provider":null, "offers":[],
                "local_accepted":true, "accept_mode":"via6", "installed":false,
                "blocked_reason":"local_overlap", "overlapping_local_subnets":["fd01::/48"],
                "bare_ipv4_preflight":{"availability":"available"},
                "via6_preflight":{"availability":"blocked", "blockers":[{"reason":"local_overlap","conflicts":["fd01::/48"]}]}
            }}),
            serde_json::json!({"status": "subnet_offer_created", "offer_id": id}),
            serde_json::json!({"status": "subnet_route_approved", "route_id": "r", "site_id": 7}),
            serde_json::json!({"status": "ok"}),
        ];
        for json in responses {
            let control: UserControlResponse = serde_json::from_value(json.clone()).unwrap();
            let local: LocalApiResponse = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(serde_json::to_value(control).unwrap(), json);
            assert_eq!(serde_json::to_value(local).unwrap(), json);
        }
    }

    #[test]
    fn recovery_saved_acknowledgement_has_no_payload() {
        let json = r#"{"op":"acknowledge_recovery_saved"}"#;
        let request: LocalApiRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(request, LocalApiRequest::AcknowledgeRecoverySaved));
        assert_eq!(serde_json::to_string(&request).unwrap(), json);
    }

    #[test]
    fn terminal_command_and_close_exit_code_are_optional_on_the_wire() {
        let mut open = serde_json::json!({
            "kind": "terminal", "peer": "peer", "workspace": null, "cols": 80, "rows": 24
        });
        let spec: LocalApiStreamSpec = serde_json::from_value(open.clone()).unwrap();
        assert!(matches!(
            &spec,
            LocalApiStreamSpec::Terminal { command: None, .. }
        ));
        assert_eq!(serde_json::to_value(&spec).unwrap(), open);

        open["command"] = serde_json::json!("echo private-argument");
        let spec: LocalApiStreamSpec = serde_json::from_value(open.clone()).unwrap();
        assert!(!format!("{spec:?}").contains("private-argument"));
        assert_eq!(serde_json::to_value(&spec).unwrap(), open);

        let mut closed = serde_json::json!({
            "kind": "event",
            "event": {"event": "stream_closed", "stream_id": 7, "error": null}
        });
        let message: LocalApiServerMessage = serde_json::from_value(closed.clone()).unwrap();
        assert_eq!(serde_json::to_value(&message).unwrap(), closed);

        closed["event"]["exit_code"] = serde_json::json!(23);
        let message: LocalApiServerMessage = serde_json::from_value(closed.clone()).unwrap();
        assert!(matches!(
            message,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::StreamClosed {
                    exit_code: Some(23),
                    error: None,
                    ..
                }
            }
        ));
        assert_eq!(serde_json::to_value(&message).unwrap(), closed);
    }

    #[test]
    fn file_receive_open_response_carries_the_typed_receipt() {
        let mut opened = serde_json::json!({"status": "stream_opened", "stream_id": 8});
        let response: LocalApiResponse = serde_json::from_value(opened.clone()).unwrap();
        assert_eq!(serde_json::to_value(&response).unwrap(), opened);

        let expected = FileReceipt {
            id: "task-1".into(),
            size: 5,
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
            saved_name: "hello.txt".into(),
        };
        opened["receipt"] = serde_json::to_value(&expected).unwrap();
        let response: LocalApiResponse = serde_json::from_value(opened.clone()).unwrap();
        assert!(matches!(
            &response,
            LocalApiResponse::StreamOpened { stream_id: 8, receipt: Some(receipt) }
                if receipt == &expected
        ));
        assert_eq!(serde_json::to_value(&response).unwrap(), opened);
    }

    #[test]
    fn guest_bearer_text_stays_a_json_string_and_is_redacted() {
        let guest = "miopunch://guest/example";
        let json = serde_json::json!({
            "status": "guest_invitation_created",
            "invitation_text": guest,
            "guest_id": "guest-1",
            "expires_at_unix_ms": 1234
        });
        let response: UserControlResponse = serde_json::from_value(json.clone()).unwrap();
        let UserControlResponse::GuestInvitationCreated {
            invitation_text, ..
        } = &response
        else {
            panic!("expected a guest invitation");
        };
        assert_eq!(invitation_text.as_str(), guest);
        assert_eq!(format!("{invitation_text:?}"), "[REDACTED]");
        assert!(!format!("{response:?}").contains(guest));
        assert_eq!(serde_json::to_value(&response).unwrap(), json);

        let json = serde_json::json!({
            "op": "join", "credential": guest, "alias": null, "precode": false
        });
        let request: LocalApiRequest = serde_json::from_value(json.clone()).unwrap();
        assert!(!format!("{request:?}").contains(guest));
        assert_eq!(serde_json::to_value(&request).unwrap(), json);
    }

    #[test]
    fn recovery_export_wire_tags_are_distinct_and_passphrases_are_redacted() {
        let legacy =
            serde_json::from_str::<UserControlRequest>(r#"{"op":"export_recovery_card"}"#).unwrap();
        assert!(matches!(
            legacy,
            UserControlRequest::LegacyExportRecoveryCard { .. }
        ));
        let intermediate = serde_json::from_str::<UserControlRequest>(
            r#"{"op":"export_recovery_card","passphrase":"should never be retransmitted"}"#,
        )
        .unwrap();
        assert!(matches!(
            intermediate,
            UserControlRequest::LegacyExportRecoveryCard { .. }
        ));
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
        assert!(
            matches!(decoded, UserControlRequest::ExportRecoveryCard { passphrase }
            if passphrase == secret)
        );
    }
}

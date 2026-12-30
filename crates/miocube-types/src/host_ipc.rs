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
//!    samples and completion). Owns each viewer window's same-peer input
//!    suspension across all of its media attempts.
//! 2. **Conn #2 (`PipeRole::UserViewer`) — Dedicated Viewer Media Proxy**:
//!    Opened per media attempt so 60–120 FPS encoded video never
//!    head-of-line blocks Control RPCs. Releases held input on teardown.
//!    Uses the shared 64 KiB fragmented binary codecs from `agent_protocol`
//!    for video (`VideoFrame`), Opus audio (`AudioFrame`), and hardware cursor
//!    updates (`CursorUpdate`).
//! 3. **Conn #3 (`PipeRole::UserCollab`) — Collaboration Bridge**.
//! 4. **Conn #4 (`PipeRole::UserFileData`) — Dedicated File Data Plane** (reserved).

use std::{collections::BTreeMap, error::Error, future::Future, path::PathBuf, pin::Pin};

use serde::{Deserialize, Serialize};

use crate::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    clipboard::ClipboardStatus,
    desktop_input::{DesktopInputEndReason, DesktopInputIssue, Edge, Point, Rect},
    desktop_stream::{AudioHostState, Codec, EncoderLabel, StreamIssue},
    device::DeviceAction,
    links::{LinkThroughputMode, MemberPathKind},
    virtual_network::{
        SubnetConflictPage, SubnetConflictQuery, SubnetRouteViewDto, VirtualNetworkAclSnapshotDto,
        VirtualNetworkRuleEffect, VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
    },
};

mod files;
pub mod frame;
mod links;
mod local;
mod names;
pub mod notifications;
mod viewer;

pub use files::*;
pub use links::*;
pub use local::*;
pub use names::*;
pub use notifications::*;
pub use viewer::*;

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
/// Bounded video frame queue between Session 0 viewer proxy and Session 1 UI.
/// Sized to absorb short Wi-Fi packet-coalescing bursts at 120 FPS (~50 ms)
/// without spuriously requesting keyframes while keeping 30 FPS tail latency <= 200 ms.
pub const USER_VIEWER_VIDEO_CAPACITY: usize = 6;

/// Identifies the running node that rendered a recovery file, including across service restarts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryExportOrigin(pub [u8; 16]);

/// Fresh opaque identifier per installed node runtime, including same-node
/// restarts. Equality, not ordering, fences pending UI work and cached reads.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct NodeRunId(pub [u8; 16]);

/// Owned RPC secret. Debug output is redacted and every owned copy is wiped,
/// including a request dropped while queued or during connection cancellation.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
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

impl From<&str> for RecoveryPassphrase {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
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
    ListPrecodes {
        query: PrecodeQuery,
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
    /// Tokens increase per peer on this connection and cannot be reused.
    StartLinkThroughput {
        token: u64,
        peer: String,
        mode: LinkThroughputMode,
    },
    StopLinkThroughput {
        token: u64,
        peer: String,
    },
    SetMemberDataRelayEnabled {
        enabled: bool,
    },
    SetPortMapping {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upnp: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pcp: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nat_pmp: Option<bool>,
    },
    PortMappingStatus,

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

    /// A fresh token per window on this connection. Ok means edge crossing is paused.
    AcquireViewerInput {
        peer: NodeId,
        token: u64,
    },
    /// Retire only this window, including a cancelled or failed open.
    ReleaseViewerInput {
        token: u64,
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
    /// Disconnect the currently connected desktop stream viewer without
    /// changing host enablement or the member allowlist.
    DisconnectDesktopStreamViewer,

    // Remote terminal session management (read-only list + end workspace)
    ListTerminalWorkspaces {
        peer: String,
    },
    EndTerminalWorkspace {
        peer: String,
        workspace: String,
    },

    // Timed guests and remote provider ACLs
    CreateGuestInvitation {
        alias: Option<String>,
        services: Vec<String>,
        ttl_secs: u64,
    },
    ListGuests,
    /// End only the invitation identified by `GuestSummary::id`.
    RevokeGuest {
        id: DigestId,
    },
    GetRemoteProviderPolicies,
    SetRemoteProviderPolicy {
        provider: String,
        scope: String,
        #[serde(default, skip_serializing_if = "RemotePolicyTarget::is_local_host")]
        target: RemotePolicyTarget,
        allowed: bool,
        /// Explicit null means the observed frontier was empty, not "use latest".
        #[serde(deserialize_with = "Option::deserialize")]
        expected_revision: Option<DigestId>,
    },
    // Virtual networking uses dedicated L1/L3 rules, not the application service ACL.
    /// ReadOnly. Query the local virtual-network status.
    VirtualNetworkStatus,
    /// ReadOnly; resolve only in the caller's current visible snapshot.
    SubnetConflicts {
        query: SubnetConflictQuery,
    },
    /// ReadOnly. None selects the local provider.
    VirtualNetworkAcl {
        provider: Option<VerifyingKeyId>,
    },
    /// Operator. Switch the local host's virtual network on or off.
    SetVirtualNetworkEnabled {
        enabled: bool,
    },
    /// Operator. Sign an automatic or address-matched virtual IP conflict claim.
    ClaimVirtualIp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv4: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv6: Option<String>,
    },
    /// Operator. Accept or stop accepting a route on the local host.
    AcceptSubnetRoute {
        route_id: String,
        enabled: bool,
        via6: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preferred_provider: Option<NodeId>,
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

    // Network access policy, custom node probing, local network prefs & daily subprefs
    CreateTeamWithPolicy {
        alias: Option<String>,
        policy: crate::network_policy::NetworkAccessPolicy,
    },
    SaveNetworkPolicy {
        policy: crate::network_policy::NetworkAccessPolicy,
    },
    ResetNetworkPolicyOfficial,
    ProbeCustomNode {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth_token: Option<LocalApiSecret>,
    },
    SaveLocalNetworkPrefs {
        prefs: crate::network_policy::LocalNetworkPrefs,
    },
    SetDailyServiceSubprefs {
        subprefs: crate::network_policy::DailyServiceSubprefsDto,
    },
    ReprobeMemberDirect {
        peer: String,
    },
    CreateTerminalWorkspace {
        peer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    TerminalEnvironments,
    ConfigureTerminalProvider {
        #[serde(default)]
        directory: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        distribution: Option<String>,
        enabled: bool,
    },
    ConfigureWebOrigins {
        origins: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trust_roots_pem: Vec<String>,
    },
    OpenWebProxy {
        peer: String,
        url: String,
    },
    CloseWebProxy {
        id: String,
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

    /// Returns the Windows service name when this control handle can retry
    /// rejected admin operations through a one-shot UAC helper.
    fn elevated_service_name(&self) -> Option<&str> {
        None
    }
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
    PortMappingStatus {
        port_mapping: PortMappingStatusDto,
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
    TerminalWorkspaces {
        workspaces: Vec<String>,
    },
    GuestInvitationCreated {
        invitation_text: LocalApiSecret,
        guest_id: String,
        expires_at_unix_ms: u64,
    },
    Guests {
        guests: Vec<GuestSummary>,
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
    /// Conn #1 sends a single bounded binary body after this header.
    ArchiveReady {
        length: u64,
    },
    /// In-process only. Never serialize an envelope into a control frame.
    #[serde(skip)]
    EncryptedBackup {
        envelope: LocalApiSecret,
    },
    PrecodeCreated {
        id: DigestId,
        invitation_text: LocalApiSecret,
    },
    Precodes {
        page: PrecodePage,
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
    SubnetConflicts {
        page: SubnetConflictPage,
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
    NetworkPolicySaved {
        snapshot: crate::network_policy::NetworkPolicySnapshotDto,
    },
    CustomNodeProbed {
        result: crate::network_policy::CustomNodeProbeResult,
    },
    LocalNetworkPrefsSaved {
        prefs: crate::network_policy::LocalNetworkPrefs,
    },
    DailyServiceSubprefsSaved {
        subprefs: crate::network_policy::DailyServiceSubprefsDto,
    },
    TerminalWorkspaceCreated {
        workspace: String,
    },
    TerminalEnvironments {
        environments: TerminalEnvironmentsDto,
    },
    TerminalProviderConfigured {
        config: TerminalProviderConfigDto,
    },
    WebOriginsConfigured {
        enabled: bool,
        origins: Vec<String>,
    },
    WebProxyOpened {
        session: WebProxySessionDto,
    },
    WebProxyClosed {
        closed: bool,
    },
}

impl UserControlResponse {
    /// Conn #1 also carries operation-specific codes. Only decode known LocalAPI
    /// codes, leaving legacy and newer hosts' other errors intact.
    pub fn local_api_error_code(&self) -> Option<LocalApiErrorCode> {
        use serde::de::value::{Error, StrDeserializer};

        let Self::CodedError { code, .. } = self else {
            return None;
        };
        LocalApiErrorCode::deserialize(StrDeserializer::<Error>::new(code)).ok()
    }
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
    Notifications,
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
            Self::Notifications => "notifications",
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
    /// When `true`, all formal network members are allowed unless listed as `false` in `peer_rules`.
    #[serde(default)]
    pub members_default_allow: bool,
    /// Explicit entries only. Missing peers follow `members_default_allow`.
    pub peer_rules: BTreeMap<NodeId, bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalAclSnapshot {
    pub provider: NodeId,
    pub services: Vec<AclServiceSummary>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "peer", rename_all = "snake_case")]
pub enum RemotePolicyTarget {
    #[default]
    LocalHost,
    AllMembers,
    Peer(NodeId),
}

impl RemotePolicyTarget {
    pub fn is_local_host(&self) -> bool {
        matches!(self, Self::LocalHost)
    }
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
    /// When `true`, all formal members are allowed on `provider` unless explicitly denied.
    #[serde(default)]
    pub members_default_allow: bool,
    /// Explicit per-member entries on `provider` for this service.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_rules: BTreeMap<NodeId, bool>,
}

impl RemoteAclServiceSummary {
    pub fn edit(&self, allowed: bool) -> UserControlRequest {
        UserControlRequest::SetRemoteProviderPolicy {
            provider: self.provider.to_string(),
            scope: self.service.as_str().to_owned(),
            target: RemotePolicyTarget::LocalHost,
            allowed,
            expected_revision: self.saved_revision,
        }
    }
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
    /// Saved protocol switch, independent of this rule and runtime reachability.
    pub master_enabled: bool,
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

/// Start with no cursor. Each continuation is scoped to the same runtime
/// and ordered, caller-visible inventory (including notes and use counts).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrecodeQuery {
    pub run_id: NodeRunId,
    pub cursor: Option<PrecodeCursor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrecodeCursor {
    pub revision: DigestId,
    pub offset: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrecodePage {
    pub run_id: NodeRunId,
    pub revision: DigestId,
    pub entries: Vec<PrecodeSummary>,
    pub next_offset: Option<usize>,
}

impl PrecodePage {
    pub fn next_query(&self) -> Option<PrecodeQuery> {
        self.next_offset.map(|offset| PrecodeQuery {
            run_id: self.run_id,
            cursor: Some(PrecodeCursor {
                revision: self.revision,
                offset,
            }),
        })
    }
}

impl PrecodeQuery {
    /// Call after checking access on every request. Never silently truncate
    /// an oversized entry or mix pages from different views.
    pub fn page(
        &self,
        run_id: NodeRunId,
        revision: DigestId,
        entries: &[PrecodeSummary],
    ) -> Result<PrecodePage, LocalApiErrorCode> {
        use LocalApiErrorCode::{Conflict, Internal, InvalidArgument};

        if self.run_id != run_id || self.cursor.is_some_and(|c| c.revision != revision) {
            return Err(Conflict);
        }
        let offset = match self.cursor {
            None => 0,
            Some(c) if c.offset > 0 && c.offset < entries.len() => c.offset,
            Some(_) => return Err(InvalidArgument),
        };
        let mut page = PrecodePage {
            run_id,
            revision,
            entries: Vec::new(),
            next_offset: Some(usize::MAX),
        };
        // Reserve the longest possible cursor, then count escaped JSON and commas.
        let mut encoded = serde_json::to_vec(&page).map_err(|_| Internal)?;
        let mut remaining = frame::INVENTORY_PAGE_BYTES - encoded.len();
        for entry in &entries[offset..] {
            encoded.clear();
            serde_json::to_writer(&mut encoded, entry).map_err(|_| Internal)?;
            let size = encoded.len() + usize::from(!page.entries.is_empty());
            if size > remaining {
                if page.entries.is_empty() {
                    return Err(InvalidArgument);
                }
                page.next_offset = Some(offset + page.entries.len());
                return Ok(page);
            }
            remaining -= size;
            page.entries.push(entry.clone());
        }
        page.next_offset = None;
        Ok(page)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuestSummary {
    /// Stable invitation ID, also used to revoke this grant after binding.
    pub id: DigestId,
    /// Device bound on first redemption. One device can hold several grants.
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
    /// Full host ACL matrix, including support and configured state for each service.
    /// Do not populate this with a single service's observation.
    pub local_acl: Option<LocalAclSnapshot>,
    pub remote_acl: Option<RemoteAclSnapshot>,
    /// Provider whitelist; consumer forwarding listeners are a different section.
    pub serve_rules: Option<Vec<ServeRuleSummary>>,
    pub forward_rules: Option<Vec<ForwardRuleSummary>>,
    pub guests: Option<Vec<GuestSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<crate::network_policy::NetworkPolicySnapshotDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_network_prefs: Option<crate::network_policy::LocalNetworkPrefs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_subprefs: Option<crate::network_policy::DailyServiceSubprefsDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_trust_roots_pem: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_provider: Option<TerminalProviderConfigDto>,
}

/// Runtime metadata describing the Session 0 Host Service and attached Session N Agent.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceRuntimeSnapshot {
    /// Shared with LocalAPI; absent when no node runtime is installed.
    pub run_id: Option<NodeRunId>,
    pub service_name: String,
    pub service_pid: u32,
    pub link_log: LinkLogStatusDto,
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
    #[serde(default)]
    pub notifications: NotificationHostStatus,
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
    Removed,
    RestoringAuthorization,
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

/// Only decisions for visible member devices, never declarations, guest
/// records or other providers' policies. This projection grants no access.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceClipboardSnapshot {
    pub clipboard_status: ClipboardStatus,
    #[serde(default)]
    pub allowed_peers: Vec<VerifyingKeyId>,
}

impl ServiceClipboardSnapshot {
    /// The host supplies its effective capability (including detachment)
    /// and the permitted subset of non-local members under the local rule.
    pub fn new(
        clipboard_status: ClipboardStatus,
        allowed_peers: impl IntoIterator<Item = VerifyingKeyId>,
    ) -> Self {
        let capability = &clipboard_status.capability;
        let allowed_peers = if capability.read && capability.write {
            allowed_peers.into_iter().collect()
        } else {
            Vec::new()
        };
        Self {
            clipboard_status,
            allowed_peers,
        }
    }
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

/// Placement of a member's monitors in the shared desktop coordinate space.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlacementDto {
    pub node: VerifyingKeyId,
    pub offset: Point,
    pub monitors: Vec<Rect>,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub display_refresh_hz: BTreeMap<String, Vec<Option<u16>>>,
    pub handoff_issue: Option<(String, DesktopInputIssue)>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopStreamHostStatusDto {
    pub enabled: bool,
    pub host_ready: bool,
    pub allowed: Vec<String>,
    pub viewer: Option<String>,
    pub encoder: Option<Codec>,
    #[serde(rename = "encoder_name", skip_serializing_if = "Option::is_none")]
    pub encoder_backend: Option<EncoderLabel>,
    pub route: Option<MemberPathKind>,
    pub audio_state: Option<AudioHostState>,
    pub host_muted: bool,
    pub host_mute_enabled: bool,
    pub last_issue: Option<StreamIssue>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteProviderPolicyDto {
    pub provider: String,
    pub scope: String,
    pub allowed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_provider_inventory_does_not_follow_consumer_inventory() {
        let wire = serde_json::json!({ "forward_rules": [] });
        let features: HostFeaturesSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(features.forward_rules, Some(vec![]));
        assert_eq!(features.serve_rules, None);
        assert_eq!(features.local_acl, None);

        let wire = serde_json::json!({ "serve_rules": [] });
        let features: HostFeaturesSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(features.serve_rules, Some(vec![]));
        assert_eq!(features.forward_rules, None);
        let wire = serde_json::to_value(features).unwrap();
        assert_eq!(wire["serve_rules"], serde_json::json!([]));
        assert!(wire["forward_rules"].is_null());
    }

    #[test]
    fn a_failed_writer_does_not_erase_the_readable_log() {
        let runtime = ServiceRuntimeSnapshot {
            link_log: LinkLogStatusDto {
                readable_path: Some("current.log".into()),
                writer: LinkLogWriterState::Failed {
                    error: "disk write failed".into(),
                },
            },
            ..Default::default()
        };
        let wire = serde_json::to_value(&runtime).unwrap();
        assert_eq!(
            wire["link_log"],
            serde_json::json!({
                "readable_path": "current.log",
                "writer": { "state": "failed", "error": "disk write failed" }
            })
        );
        assert_eq!(
            serde_json::from_value::<ServiceRuntimeSnapshot>(wire).unwrap(),
            runtime
        );
    }
    use crate::files::FileReceipt;

    #[test]
    fn remote_edits_require_the_observed_frontier_even_when_empty() {
        let mut row = RemoteAclServiceSummary {
            provider: NodeId::from_bytes([1; 32]),
            service: AclService::Files,
            supported: Some(true),
            enabled: None,
            allowed: false,
            saved_revision: None,
            members_default_allow: false,
            peer_rules: BTreeMap::new(),
        };
        for observed in [None, Some(DigestId::from_bytes([7; 32]))] {
            row.saved_revision = observed;
            let mut wire = serde_json::to_value(row.edit(true)).unwrap();
            assert_eq!(wire["expected_revision"], serde_json::json!(observed));
            let request = serde_json::from_value::<UserControlRequest>(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
            wire.as_object_mut().unwrap().remove("expected_revision");
            assert!(serde_json::from_value::<UserControlRequest>(wire).is_err());
        }
    }

    #[test]
    fn precode_pages_bound_escaped_bytes_and_reject_mixed_snapshots() {
        let run_id = NodeRunId([1; 16]);
        let revision = DigestId::from_bytes([2; 32]);
        let entries: Vec<_> = (0..16_384u32)
            .map(|n| PrecodeSummary {
                id: DigestId::from_bytes(n.to_be_bytes().repeat(8).try_into().unwrap()),
                redeemer: NodeId::from_bytes([3; 32]),
                note: Some("\\".repeat(256)),
                expires_at_unix_ms: u64::MAX,
                max_uses: None,
                saved_uses: Some(0),
                count_trusted: true,
                state: PrecodeState::Active,
            })
            .collect();
        let mut query = PrecodeQuery {
            run_id,
            cursor: None,
        };
        let mut seen = 0;
        loop {
            let page = query.page(run_id, revision, &entries).unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= frame::INVENTORY_PAGE_BYTES);
            assert!(!page.entries.is_empty());
            let end = seen + page.entries.len();
            assert_eq!(page.entries, entries[seen..end]);
            seen = end;
            let Some(next) = page.next_query() else { break };
            assert_eq!(page.next_offset, Some(seen));
            query = next;
        }
        assert_eq!(seen, entries.len());
        assert!(query.cursor.is_some());
        assert_eq!(
            query.page(NodeRunId([9; 16]), revision, &entries),
            Err(LocalApiErrorCode::Conflict)
        );
        assert_eq!(
            query.page(run_id, DigestId::from_bytes([9; 32]), &entries),
            Err(LocalApiErrorCode::Conflict)
        );
        query.cursor.as_mut().unwrap().offset = usize::MAX;
        assert_eq!(
            query.page(run_id, revision, &entries),
            Err(LocalApiErrorCode::InvalidArgument)
        );
    }

    #[test]
    fn clipboard_projection_excludes_inventory_and_detached_peers() {
        let mut status: ClipboardStatus = serde_json::from_value(serde_json::json!({
            "capability": {"backend":"test","read":true,"write":true,
                "reason":null,"formats":[],"max_text_bytes":4096},
            "enabled":true,"announced":0,"received":0,"installed":0,
            "served":0,"body_bytes":0,"rendered":0,"failed":0
        }))
        .unwrap();
        let peer = VerifyingKeyId::from_bytes([1; 32]);
        let snapshot = ServiceClipboardSnapshot::new(status.clone(), [peer]);
        let mut wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 2);
        assert_eq!(wire["allowed_peers"], serde_json::json!([peer]));
        wire["service_status"] = serde_json::json!({"guests":vec!["unrelated"; 600]});
        let decoded: ServiceClipboardSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, snapshot);
        status.capability.write = false;
        status.enabled = false;
        let detached = ServiceClipboardSnapshot::new(status, [peer]);
        assert!(detached.allowed_peers.is_empty());
        assert!(!detached.clipboard_status.enabled);
    }

    #[test]
    fn virtual_network_requests_match_across_control_transports() {
        let id = "01".repeat(32);
        let offer = "02".repeat(32);
        let selector = serde_json::json!({"proto": "udp", "port_start": 53, "port_end": 53});
        let requests = vec![
            serde_json::json!({"op": "virtual_network_status"}),
            serde_json::json!({"op": "subnet_conflicts", "query": {
                "revision": id, "route_id": "west", "mode": "bare_ipv4",
                "reason": "remote_overlap", "offset": 4
            }}),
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
            serde_json::json!({"status":"subnet_conflicts", "page": {
                "revision": id, "conflicts": ["east"], "next_offset": null
            }}),
            serde_json::json!({"status": "virtual_network_status", "network_status": {
                "supported": false, "unsupported_reason": "unsupported", "enabled": false,
                "running": false, "interface_name": null, "mtu": 1280,
                "pool": {"ipv4_cidr": "100.64.0.0/10", "ipv6_ula_cidr": "fd12:3456:789a::/48", "is_custom": false},
                "local_ipv4": null, "local_ipv6": null, "local_conflict_unresolved": false,
                "local_conflicts": {"ipv4":null, "ipv6":null},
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
    fn stream_open_response_confirms_the_resource_by_kind() {
        let receipt = FileReceipt {
            id: "task-1".into(),
            size: 5,
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
            saved_name: "hello.txt".into(),
        };
        let entry = LocalApiForwardEntryDto {
            id: "7".into(),
            peer: NodeId::from_bytes([1; 32]),
            bind_addr: "127.0.0.1:49152".into(),
            target: "127.0.0.1:8080".into(),
            protocol: "tcp".into(),
            last_error: None,
        };
        for meta in [
            StreamOpenMeta::Terminal {
                workspace: Some("mio-interactive".into()),
            },
            StreamOpenMeta::Terminal { workspace: None },
            StreamOpenMeta::Upload,
            StreamOpenMeta::Download { receipt },
            StreamOpenMeta::Forward { entry },
        ] {
            let response = LocalApiResponse::StreamOpened {
                stream_id: 8,
                meta: meta.clone(),
            };
            let wire = serde_json::to_value(response).unwrap();
            assert_eq!(wire["status"], "stream_opened");
            assert_eq!(
                wire.get("receipt").is_some(),
                matches!(meta, StreamOpenMeta::Download { .. })
            );
            assert_eq!(
                wire.get("entry").is_some(),
                matches!(meta, StreamOpenMeta::Forward { .. })
            );
            let decoded: LocalApiResponse = serde_json::from_value(wire).unwrap();
            assert!(matches!(
                decoded,
                LocalApiResponse::StreamOpened { stream_id: 8, meta: actual } if actual == meta
            ));
        }
        for kind in ["forward", "download"] {
            let missing = serde_json::json!({
                "status": "stream_opened", "stream_id": 8, "stream_kind": kind
            });
            assert!(serde_json::from_value::<LocalApiResponse>(missing).is_err());
        }
    }

    #[test]
    fn guest_bearer_text_stays_a_json_string_and_is_redacted() {
        let guest = "miocube://guest/example";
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

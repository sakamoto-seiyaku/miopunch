//! LocalAPI control messages use MCIP JSON frames on all native transports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    FileTaskStatusDto, GuestPhase, LocalAclSnapshot, MemberLinksDto, MemberPingDto, MemberRoleDto,
    NodeRunId, RecoveryExportOrigin, RecoveryPassphrase, ServeRuleSummary, ServiceJoinRequestDto,
    ThroughputResultDto, ThroughputSampleDto, optional_ula, wipe_rpc_secret,
};
use crate::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    files::{FileError, FileReceipt},
    virtual_network::{
        SubnetConflictPage, SubnetConflictQuery, SubnetRouteViewDto, VirtualNetworkAclSnapshotDto,
        VirtualNetworkRuleEffect, VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
    },
};

/// Inclusive limits for disk-backed temporary copies, including each file
/// inside an OLE selection. Final destinations do not consume this budget.
pub const MAX_STAGED_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PROCESS_STAGED_BYTES: u64 = 1024 * 1024 * 1024;

/// Declaration preflight only. The host charges actual bytes to SpoolBudget.
pub const LOCAL_API_MAX_FILE_BYTES: u64 = MAX_STAGED_FILE_BYTES;

pub const fn local_api_file_fits(total_bytes: u64) -> bool {
    total_bytes <= LOCAL_API_MAX_FILE_BYTES
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiPeerSelector {
    Key(VerifyingKeyId),
    Alias(String),
}

impl LocalApiPeerSelector {
    pub fn resolve<'a>(
        &self,
        peers: impl IntoIterator<Item = (VerifyingKeyId, &'a str)>,
    ) -> Result<VerifyingKeyId, LocalApiErrorCode> {
        let name = match self {
            Self::Key(key) => return Ok(*key),
            Self::Alias(name) => name.as_str(),
        };
        let mut matches = peers.into_iter().filter(|(_, alias)| *alias == name);
        let (key, _) = matches.next().ok_or(LocalApiErrorCode::NotFound)?;
        if matches.next().is_some() {
            return Err(LocalApiErrorCode::AmbiguousPeer);
        }
        Ok(key)
    }
}

/// Explicit offer:<digest> never matches a logical ID. Bare input can
/// match either, and must not silently choose between different offers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiOfferSelector {
    Exact(DigestId),
    Bare(String),
}

/// The same candidate can come from a grouped view or the write-side ledger.
/// Approval effectiveness does not determine whether an offer was withdrawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubnetOfferCandidate<R> {
    pub id: DigestId,
    pub route_id: R,
    pub provider: VerifyingKeyId,
    pub withdrawn: bool,
}

impl LocalApiOfferSelector {
    /// Resolve visible candidates in the authoritative view used by the command.
    /// Already resolved ID retries use the exact ledger operation, not a new search.
    pub fn resolve<R: AsRef<str>>(
        &self,
        provider: Option<VerifyingKeyId>,
        offers: impl IntoIterator<Item = SubnetOfferCandidate<R>>,
    ) -> Result<DigestId, LocalApiErrorCode> {
        let (digest, logical) = match self {
            Self::Exact(id) => (Some(*id), None),
            Self::Bare(name) => (name.parse().ok(), Some(name.as_str())),
        };
        let mut matched = None;
        for offer in offers {
            let id = offer.id;
            if offer.withdrawn
                || provider.is_some_and(|key| key != offer.provider)
                || (digest != Some(id) && logical != Some(offer.route_id.as_ref()))
            {
                continue;
            }
            if matched.is_some_and(|previous| previous != id) {
                return Err(LocalApiErrorCode::AmbiguousPeer);
            }
            matched = Some(id);
        }
        matched.ok_or(LocalApiErrorCode::NotFound)
    }
}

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

/// One edit per request. Keep even the fieldless edit strict about extra fields.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "edit", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigEdit {
    SetAlias { alias: String },
    UseSystemName {},
    SetOperator { operator: String },
    ClearOperator {},
    /// Update one or more router port-mapping protocol switches (`upnp`, `pcp`, `nat_pmp`).
    /// Omitted fields retain their saved values; at least one field must be supplied.
    SetPortMapping {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upnp: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pcp: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nat_pmp: Option<bool>,
    },
}

/// Active router port-mapping protocol reported for a transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortMappingProtocolDto {
    Pcp,
    NatPmp,
    Upnp,
}

/// Saved per-protocol port-mapping switches.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortMappingConfigDto {
    pub upnp: bool,
    pub pcp: bool,
    pub nat_pmp: bool,
}

/// Live router port-mapping lease state for a single transport (UDP or TCP).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortMappingTransportStatusDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_protocol: Option<PortMappingProtocolDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_addr: Option<String>,
}

/// Combined port-mapping configuration and live UDP/TCP lease status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortMappingStatusDto {
    pub config: PortMappingConfigDto,
    pub udp: PortMappingTransportStatusDto,
    pub tcp: PortMappingTransportStatusDto,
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
    Join {
        credential: LocalApiSecret,
        alias: Option<String>,
        precode: bool,
    },
    PairStart {
        alias: Option<String>,
    },
    /// Admin-only read of the current listener. Never starts or renews pairing.
    PairCurrent,
    PairCancel,
    SetConfig(ConfigEdit),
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
        /// Issuer-local inventory note, never part of a signed invitation.
        alias: Option<String>,
        /// One outcome per entry, in request order. Only the first occurrence
        /// of each service may issue a grant.
        services: Vec<String>,
        ttl_secs: u64,
    },
    ListRequests,
    ApproveRequest {
        applicant: String,
        request_id: String,
    },
    RejectRequest {
        applicant: String,
        request_id: String,
    },
    AclGet,
    /// Complete local ACL matrix with host-observed support and activity.
    HostLocalAcl,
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
    /// Provider inventory in the host's native rule format, not client listeners.
    ProviderRules,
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
    /// Explicitly discard a retained send record. Cancel only stops live work.
    FileAbandon {
        task_id: String,
    },
    FileResume {
        task_id: String,
    },
    /// Admin-only transfer, separate from Operator OpenStream. No caller path.
    OpenArchive {
        operation: ArchiveOperation,
        passphrase: RecoveryPassphrase,
    },
    RecoveryCardExport {
        passphrase: RecoveryPassphrase,
    },
    RecoveryCardExportPaper {
        confirm_plaintext_paper: bool,
    },
    /// Admin only. Send after durably publishing the file returned by either export.
    RecordRecoveryCardDelivery {
        origin: RecoveryExportOrigin,
    },
    /// Admin only. Confirm a previously recorded delivery to unlock the creator.
    AcknowledgeRecoverySaved,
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
    /// ReadOnly projections. Apply the same visibility checks as status.
    SubnetRoutes,
    SubnetConflicts {
        query: SubnetConflictQuery,
    },
    /// Resolve selectors before target-dependent authorization or mutation.
    /// The original key-only requests below retain their wire representation.
    VirtualNetworkAclBy {
        provider: LocalApiPeerSelector,
    },
    SetVirtualIpRuleBy {
        provider: Option<LocalApiPeerSelector>,
        peer: LocalApiPeerSelector,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    SetSubnetRuleBy {
        provider: Option<LocalApiPeerSelector>,
        route_id: String,
        peer: LocalApiPeerSelector,
        sub_prefix: Option<String>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    },
    WithdrawSubnetRouteBy {
        offer: LocalApiOfferSelector,
        provider: Option<LocalApiPeerSelector>,
    },
    ApproveSubnetRouteBy {
        offer: LocalApiOfferSelector,
        provider: Option<LocalApiPeerSelector>,
        #[serde(default, rename = "route_id", alias = "approve_as_backup_for")]
        approve_as_backup_for: Option<String>,
        priority: Option<u16>,
    },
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
    /// Read the active network access policy snapshot.
    NetworkPolicyGet,
    /// Save and broadcast a Genesis-signed network access policy.
    NetworkPolicySet {
        policy: crate::network_policy::NetworkAccessPolicy,
    },
    /// Reset the network access policy to official defaults (Genesis only).
    NetworkPolicyResetOfficial,
    /// Probe a custom node's capabilities and relay auth outcome without persisting it.
    ProbeCustomNode {
        url: String,
        #[serde(default)]
        token: Option<LocalApiSecret>,
    },
    /// Read local-only network preferences (listen port, metered member-relay pause).
    NetworkPrefsGet,
    /// Update local-only network preferences.
    NetworkPrefsSet {
        prefs: crate::network_policy::LocalNetworkPrefs,
    },
    /// Clear NAT punch backoff and re-probe direct paths to a member peer.
    ReprobeMemberDirect {
        peer: String,
    },
    /// Read local daily collaboration sub-preferences.
    DailySubprefsGet,
    /// Update local daily collaboration sub-preferences.
    DailySubprefsSet {
        #[serde(default)]
        clipboard_allow_images: Option<bool>,
        #[serde(default)]
        notification_sound_enabled: Option<bool>,
        #[serde(default)]
        desktop_input_sync_lock_screen: Option<bool>,
    },
    /// Create a remote terminal workspace (unnamed uses tmux default name).
    CreateTerminalWorkspace {
        peer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    /// Probe local terminal provider environment (Linux tmux / Windows WSL distros).
    TerminalEnvironments,
    /// Enable, disable, or reconfigure the local terminal provider.
    ConfigureTerminalProvider {
        #[serde(default)]
        directory: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        distribution: Option<String>,
        enabled: bool,
    },
    /// Configure local intranet Web proxy origins exposed to remote peers.
    ConfigureWebOrigins {
        origins: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trust_roots_pem: Vec<String>,
    },
    /// Open an on-demand local loopback proxy session for a remote intranet Web URL.
    OpenWebProxy {
        peer: String,
        url: String,
    },
    /// Close an active local loopback Web proxy session by ID.
    CloseWebProxy {
        id: String,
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
            Self::Join { .. } => "Join",
            Self::PairStart { .. } => "PairStart",
            Self::PairCurrent => "PairCurrent",
            Self::PairCancel => "PairCancel",
            Self::SetConfig(_) => "SetConfig",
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
            Self::HostLocalAcl => "HostLocalAcl",
            Self::AclSetService { .. } => "AclSetService",
            Self::AclSetPeerRule { .. } => "AclSetPeerRule",
            Self::ServeList => "ServeList",
            Self::ProviderRules => "ProviderRules",
            Self::ServeAdd { .. } => "ServeAdd",
            Self::ServeRemove { .. } => "ServeRemove",
            Self::ForwardList => "ForwardList",
            Self::ForwardAddBg { .. } => "ForwardAddBg",
            Self::ForwardRemove { .. } => "ForwardRemove",
            Self::FilesList => "FilesList",
            Self::FileApprove { .. } => "FileApprove",
            Self::FileReject { .. } => "FileReject",
            Self::FileCancel { .. } => "FileCancel",
            Self::FileAbandon { .. } => "FileAbandon",
            Self::FileResume { .. } => "FileResume",
            Self::OpenArchive { .. } => "OpenArchive",
            Self::RecoveryCardExport { .. } => "RecoveryCardExport",
            Self::RecoveryCardExportPaper { .. } => "RecoveryCardExportPaper",
            Self::RecordRecoveryCardDelivery { .. } => "RecordRecoveryCardDelivery",
            Self::AcknowledgeRecoverySaved => "AcknowledgeRecoverySaved",
            Self::LeaveNetwork { .. } => "LeaveNetwork",
            Self::ReapplyAfterRemoval => "ReapplyAfterRemoval",
            Self::AdminAction { .. } => "AdminAction",
            Self::ExportRedactedLog { .. } => "ExportRedactedLog",
            Self::OpenStream { .. } => "OpenStream",
            Self::StreamResize { .. } => "StreamResize",
            Self::StreamClose { .. } => "StreamClose",
            Self::VirtualNetworkStatus => "VirtualNetworkStatus",
            Self::SubnetRoutes => "SubnetRoutes",
            Self::SubnetConflicts { .. } => "SubnetConflicts",
            Self::VirtualNetworkAclBy { .. } => "VirtualNetworkAclBy",
            Self::SetVirtualIpRuleBy { .. } => "SetVirtualIpRuleBy",
            Self::SetSubnetRuleBy { .. } => "SetSubnetRuleBy",
            Self::WithdrawSubnetRouteBy { .. } => "WithdrawSubnetRouteBy",
            Self::ApproveSubnetRouteBy { .. } => "ApproveSubnetRouteBy",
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
            Self::NetworkPolicyGet => "NetworkPolicyGet",
            Self::NetworkPolicySet { .. } => "NetworkPolicySet",
            Self::NetworkPolicyResetOfficial => "NetworkPolicyResetOfficial",
            Self::ProbeCustomNode { .. } => "ProbeCustomNode",
            Self::NetworkPrefsGet => "NetworkPrefsGet",
            Self::NetworkPrefsSet { .. } => "NetworkPrefsSet",
            Self::ReprobeMemberDirect { .. } => "ReprobeMemberDirect",
            Self::DailySubprefsGet => "DailySubprefsGet",
            Self::DailySubprefsSet { .. } => "DailySubprefsSet",
            Self::CreateTerminalWorkspace { .. } => "CreateTerminalWorkspace",
            Self::TerminalEnvironments => "TerminalEnvironments",
            Self::ConfigureTerminalProvider { .. } => "ConfigureTerminalProvider",
            Self::ConfigureWebOrigins { .. } => "ConfigureWebOrigins",
            Self::OpenWebProxy { .. } => "OpenWebProxy",
            Self::CloseWebProxy { .. } => "CloseWebProxy",
        })
    }
}

/// One encrypted node envelope. Both import commands restore into an empty host.
/// After ArchiveReady, LocalApiStream frames carry exactly 64 KiB at a time
/// (except for the final remainder), then an empty frame. Only an import has
/// a subsequent control response, with the original request ID.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArchiveOperation {
    BackupExport,
    ReplacementExport,
    Import { length: u64 },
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
    /// Explicitly re-confirm the named pending rotation on its original initiator.
    RotationConfirm {
        id: [u8; 16],
    },
    MigrationStatus,
    /// Read the durable replacement state, including after a daemon restart.
    ReplacementStatus,
    /// The paused source verifies the signed receipt against its own package.
    FinalizeReplacement {
        receipt: LocalApiSecret,
    },
    AbortReplacement {
        package_id: DigestId,
        target_not_activated: bool,
    },
}

/// Same-node replacement, never a network departure. Only the qualified
/// destination can supply a receipt (the complete signed receipt JSON).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalApiReplacementStatus {
    None,
    SourcePaused {
        package_id: DigestId,
    },
    TargetQualifying {
        package_id: DigestId,
    },
    TargetReady {
        package_id: DigestId,
        receipt: LocalApiSecret,
    },
    SourceRetired {
        package_id: DigestId,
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
    /// Supply bytes for an existing send. The original task owns the peer,
    /// destination name and content digest, not the reselected file.
    FileResume { task_id: String, total_bytes: u64 },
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
            Self::FileResume {
                task_id,
                total_bytes,
            } => f
                .debug_struct("FileResume")
                .field("task_id", task_id)
                .field("total_bytes", total_bytes)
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
pub struct LocalApiGuestInvitation {
    pub service: String,
    pub invitation_text: LocalApiSecret,
    pub guest_id: String,
    pub expires_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalApiGuestOutcome {
    Issued(LocalApiGuestInvitation),
    Rejected {
        service: String,
        code: LocalApiErrorCode,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestDepartureTarget {
    Issuer,
    Provider,
    IssuerAndProvider,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuestDepartureDelivery {
    pub target: GuestDepartureTarget,
    pub node: NodeId,
    /// False means no save acknowledgement, not proof the peer did not save.
    pub saved: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuestDepartureReceipt {
    pub ended_locally: bool,
    /// Digest of the signed exit record, stable across delivery retries.
    pub record: DigestId,
    /// One outcome per distinct peer for this attempt.
    pub delivery: Vec<GuestDepartureDelivery>,
}

/// The open response, not the lifecycle event, confirms the acquired resource.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stream_kind", rename_all = "snake_case")]
pub enum StreamOpenMeta {
    /// The actual retained workspace, including a host-generated name.
    /// One-shot commands do not hand off a workspace.
    Terminal {
        workspace: Option<String>,
    },
    /// The live listener, including the port allocated for a port-zero bind.
    Forward {
        entry: LocalApiForwardEntryDto,
    },
    Upload,
    /// The host verifies the snapshot before opening. The client must check
    /// the task ID, clean close, exact size and lowercase SHA-256 before publish.
    Download {
        receipt: FileReceipt,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalApiResponse {
    Ok,
    MemberLeft {
        operation: DigestId,
    },
    GuestEnded(GuestDepartureReceipt),
    Pong {
        seq: u64,
    },
    Status {
        snapshot: LocalApiStatusDto,
    },
    PairingStarted {
        pairing_text: LocalApiSecret,
    },
    CurrentPairing {
        /// None means no active pairing; authorization failures are errors.
        pairing_text: Option<LocalApiSecret>,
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
    GuestInvitations {
        outcomes: Vec<LocalApiGuestOutcome>,
    },
    Requests {
        requests: Vec<ServiceJoinRequestDto>,
    },
    Acl {
        services: Vec<LocalApiServiceAclDto>,
    },
    HostLocalAcl {
        snapshot: LocalAclSnapshot,
    },
    Serve {
        entries: Vec<LocalApiServeEntryDto>,
    },
    ProviderRules {
        rules: Vec<ServeRuleSummary>,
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
    /// Opens the binary body; this is not a successful import receipt.
    ArchiveReady {
        length: u64,
    },
    RecoveryCard {
        card_text: LocalApiSecret,
        origin: RecoveryExportOrigin,
    },
    AdminAction {
        result: LocalApiAdminResult,
    },
    RedactedLog {
        text: String,
    },
    StreamOpened {
        stream_id: u64,
        #[serde(flatten)]
        meta: StreamOpenMeta,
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
    SubnetRoutes {
        routes: Vec<SubnetRouteViewDto>,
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
    NetworkPolicy {
        snapshot: crate::network_policy::NetworkPolicySnapshotDto,
    },
    CustomNodeProbe {
        result: crate::network_policy::CustomNodeProbeResult,
    },
    NetworkPrefs {
        prefs: crate::network_policy::LocalNetworkPrefs,
    },
    DailySubprefs {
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

/// Result of a single send attempt. Only a matching receiver receipt proves completion.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalApiUploadOutcome {
    Completed { receipt: FileReceipt },
    Paused { detail: String },
    Unconfirmed { detail: String },
    NotSent { code: FileError, detail: String },
    Failed { code: FileError, detail: String },
    Cancelled { detail: String },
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
    /// The matching response carries the stream-specific metadata.
    StreamOpened { request_id: u64, stream_id: u64 },
    /// Sent after staging, once the host has started or resumed the outgoing task.
    FileUploadStarted { stream_id: u64, task_id: String },
    /// Precedes StreamClosed. Closing the stream alone never confirms a save.
    FileUploadOutcome {
        stream_id: u64,
        task_id: String,
        outcome: LocalApiUploadOutcome,
    },
    StreamClosed {
        stream_id: u64,
        /// A failed accept ends a foreground listener with Some(Internal).
        /// An intentional stop is clean; individual flows never close it.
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
    /// The policy was committed. Re-read state instead of replaying the edit.
    SavedApplyPending,
    Internal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiStage {
    Unconfigured,
    Starting,
    Pairing,
    /// The issuer has not yet confirmed durable receipt of the request.
    Contacting,
    WaitingApproval,
    Joining,
    Rejected,
    Running,
    Down,
    Removed,
    RestoringAuthorization,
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
    /// Delivery was recorded; the creator still needs to acknowledge saving the card.
    ConfirmRecoveryCard,
    ReapplyAfterRemoval,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiStatusDto {
    pub stage: LocalApiStage,
    /// Present only while this host owns a live node instance.
    pub run_id: Option<NodeRunId>,
    /// A live host may still hold an ended or expired invitation.
    pub guest_phase: Option<GuestPhase>,
    pub node_id: Option<NodeId>,
    pub network_id: Option<NetworkId>,
    pub host_mode: LocalApiHostMode,
    pub access_tier: LocalApiAccessTier,
    pub operator: Option<String>,
    /// Effective name, whether explicitly chosen or supplied by the system.
    pub display_name: Option<String>,
    /// Read the stored naming choice; do not infer it from the display text.
    pub has_device_alias: bool,
    /// Live local data planes. `virtual_network` follows route status `running`,
    /// not the saved `enabled` preference. This list grants no access.
    pub active_services: Vec<String>,
    #[serde(default)]
    pub notifications: super::NotificationHostStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_mapping: Option<PortMappingStatusDto>,
    pub pending_actions: Vec<LocalApiPendingAction>,
}

/// An online observation is not always enough to verify a configured identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalApiNodeIdentity {
    Unconfigured,
    Configured(NodeId),
    /// Preserve Down and compare with a controlled offline read before switch.
    RequiresOfflineRead,
}

impl LocalApiStatusDto {
    /// Host liveness and mode must be checked separately. Only an explicit
    /// unconfigured response establishes absence of a configured identity.
    pub fn configuration_identity(&self) -> Result<LocalApiNodeIdentity, LocalApiErrorCode> {
        use LocalApiNodeIdentity::*;
        use LocalApiStage as Stage;

        match (self.stage, self.node_id) {
            (Stage::Starting | Stage::Pairing, _) => Err(LocalApiErrorCode::Busy),
            (Stage::Unconfigured, None) if self.network_id.is_none() && self.run_id.is_none() => {
                Ok(Unconfigured)
            }
            (Stage::Unconfigured, _) => Err(LocalApiErrorCode::Conflict),
            (Stage::Down, _) if self.run_id.is_some() => Err(LocalApiErrorCode::Conflict),
            (Stage::Down, None) => Ok(RequiresOfflineRead),
            (_, Some(id)) => Ok(Configured(id)),
            (_, None) => Err(LocalApiErrorCode::Conflict),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiPeerDto {
    pub node_id: NodeId,
    pub alias: Option<String>,
    pub role: MemberRoleDto,
    pub online: bool,
    /// Services the peer declares capable and enabled, not a live check or an access grant.
    pub active_services: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiHttpsObservationDto {
    pub url: String,
    pub protocol: String,
    pub address: std::net::SocketAddr,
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
    #[serde(default)]
    pub https_observations: Vec<LocalApiHttpsObservationDto>,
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
    #[serde(flatten)]
    pub probe: RelayProbeOutcome,
    pub preferred: bool,
    /// True when this relay origin already holds an active live endpoint session
    /// (`probe` reflects 1-RTT live session latency rather than cold setup).
    #[serde(default)]
    pub session_active: bool,
    /// Optional cold TCP+TLS+HTTP first-request setup time in milliseconds when
    /// an HTTP probe was executed, separated from calibrated steady-state `rtt_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_handshake_rtt_ms: Option<u64>,
}

/// Evidence for one origin, shared by all entries for that origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "probe", rename_all = "snake_case")]
pub enum RelayProbeOutcome {
    NotProbed,
    TimedOut,
    Unreachable,
    Reachable { rtt_ms: u64 },
}

impl RelayProbeOutcome {
    pub fn reachable(self) -> Option<bool> {
        match self {
            Self::NotProbed | Self::TimedOut => None,
            Self::Unreachable => Some(false),
            Self::Reachable { .. } => Some(true),
        }
    }

    pub fn rtt_ms(self) -> Option<u64> {
        match self {
            Self::Reachable { rtt_ms } => Some(rtt_ms),
            _ => None,
        }
    }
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
    pub enabled: bool,
    pub master_enabled: bool,
    pub allowed_peers: Vec<NodeId>,
}

impl From<super::ServeRuleSummary> for LocalApiServeEntryDto {
    fn from(rule: super::ServeRuleSummary) -> Self {
        use super::ServeRuleProtocol::*;

        let address = rule.target.to_string();
        let label = (rule.name != address).then_some(rule.name);
        let target = match rule.protocol {
            Tcp => address,
            Udp => format!("udp://{address}"),
            WebTcp => format!("web://{address}"),
        };
        Self {
            target,
            label,
            enabled: rule.enabled,
            master_enabled: rule.master_enabled,
            allowed_peers: rule.allowed_peers,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiForwardEntryDto {
    pub id: String,
    pub peer: NodeId,
    pub bind_addr: String,
    pub target: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Persisted/active local terminal provider configuration shown in Dev settings.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalProviderConfigDto {
    #[serde(default)]
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution: Option<String>,
    pub enabled: bool,
}

/// Local terminal environment detection summary (Linux tmux / Windows WSL distros).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalEnvironmentsDto {
    pub platform: String,
    #[serde(default)]
    pub distributions: Vec<String>,
    pub tmux_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub active_user_session: bool,
}

/// One active on-demand local loopback HTTP/WebSocket proxy session for remote Web services.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WebProxySessionDto {
    pub id: String,
    pub peer: String,
    pub origin: String,
    pub local_url: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiMigrationProgressDto {
    pub phase: LocalApiMigrationPhase,
    pub destination: NetworkId,
    pub source_exit: LocalApiSourceExit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum LocalApiMigrationPhase {
    Cancelling,
    Cancelled,
    Preparing,
    PendingMaterials,
    MaterialsSaved,
    Validated,
    Switched,
    SourceExited,
}

/// Only a delivery receipt identifies a recipient. Signed membership history
/// can establish that the source membership ended without such a receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage")]
pub enum LocalApiSourceExit {
    NotStarted,
    GenesisConfirmationRequired,
    PendingDelivery {
        record: DigestId,
    },
    Delivered {
        record: DigestId,
        recipient: VerifyingKeyId,
    },
    MembershipAlreadyEnded,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalApiAdminResult {
    ReplacementStatus {
        replacement: LocalApiReplacementStatus,
    },
    CustodyStatus {
        holder: Option<VerifyingKeyId>,
        holds_genesis: bool,
    },
    RotationStatus {
        progress: Option<LocalApiRotationProgressDto>,
    },
    MigrationStatus {
        /// None means no migration, not a migration whose exit has yet to start.
        progress: Option<LocalApiMigrationProgressDto>,
    },
}

/// Local durable rotation progress and the host's current confirmation state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalApiRotationProgressDto {
    pub id: [u8; 16],
    pub initiator: VerifyingKeyId,
    pub pending_peers: Vec<VerifyingKeyId>,
    pub phase: LocalApiRotationPhase,
    /// Local confirmation is independent of the number of pending receipts.
    pub confirmation: LocalApiRotationConfirmation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiRotationPhase {
    Distributing,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalApiRotationConfirmation {
    /// The round is complete or the current node did not initiate it.
    NotApplicable,
    /// The initiator cannot resume this round with the current local material.
    Unavailable,
    /// The initiator can explicitly re-confirm this exact round by `id`.
    Required,
    Confirmed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_pairing_is_a_separate_read_with_a_private_optional_code() {
        let request = LocalApiRequest::PairCurrent;
        let wire = serde_json::json!({ "op": "pair_current" });
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
        assert!(matches!(
            serde_json::from_value::<LocalApiRequest>(wire).unwrap(),
            LocalApiRequest::PairCurrent
        ));
        let response = LocalApiResponse::CurrentPairing {
            pairing_text: Some("example pairing code".to_owned().into()),
        };
        assert!(!format!("{response:?}").contains("example pairing code"));
        let wire = serde_json::to_value(response).unwrap();
        let LocalApiResponse::CurrentPairing { pairing_text } =
            serde_json::from_value(wire).unwrap()
        else {
            panic!("expected current pairing");
        };
        assert_eq!(pairing_text.unwrap().as_str(), "example pairing code");
    }

    #[test]
    fn system_name_edit_has_no_alias_argument() {
        let wire = serde_json::json!({ "op": "set_config", "edit": "use_system_name" });
        let request = LocalApiRequest::SetConfig(ConfigEdit::UseSystemName {});
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
        let mut invalid = wire.clone();
        invalid["alias"] = "desk".into();
        assert!(serde_json::from_value::<LocalApiRequest>(invalid).is_err());
        assert!(matches!(
            serde_json::from_value::<LocalApiRequest>(wire).unwrap(),
            LocalApiRequest::SetConfig(ConfigEdit::UseSystemName {})
        ));
    }

    #[test]
    fn rotation_reconfirmation_is_bound_to_the_reported_round() {
        let progress = LocalApiRotationProgressDto {
            id: [7; 16],
            initiator: VerifyingKeyId::from_bytes([9; 32]),
            pending_peers: vec![],
            phase: LocalApiRotationPhase::Distributing,
            confirmation: LocalApiRotationConfirmation::Required,
        };
        let response = LocalApiAdminResult::RotationStatus {
            progress: Some(progress.clone()),
        };
        let status = serde_json::to_value(response).unwrap();
        assert_eq!(status["progress"]["confirmation"], "required");
        let LocalApiAdminResult::RotationStatus { progress: decoded } =
            serde_json::from_value(status).unwrap()
        else {
            panic!("expected rotation status");
        };
        assert_eq!(decoded, Some(progress.clone()));
        let request = LocalApiRequest::AdminAction {
            action: LocalApiAdminAction::RotationConfirm { id: progress.id },
        };
        let wire = serde_json::to_value(request).unwrap();
        assert_eq!(wire["action"]["kind"], "rotation_confirm");
        assert!(matches!(
            serde_json::from_value::<LocalApiRequest>(wire).unwrap(),
            LocalApiRequest::AdminAction {
                action: LocalApiAdminAction::RotationConfirm { id }
            } if id == progress.id
        ));
        assert!(
            serde_json::from_value::<LocalApiAdminAction>(
                serde_json::json!({ "kind": "rotation_confirm" })
            )
            .is_err()
        );
    }

    #[test]
    fn down_requires_identity_evidence_and_starting_is_not_a_final_state() {
        use LocalApiNodeIdentity::*;

        let mut status = LocalApiStatusDto {
            stage: LocalApiStage::Unconfigured,
            run_id: None,
            guest_phase: None,
            node_id: None,
            network_id: None,
            host_mode: LocalApiHostMode::WindowsService,
            access_tier: LocalApiAccessTier::Admin,
            operator: None,
            display_name: None,
            has_device_alias: false,
            active_services: vec![],
            notifications: Default::default(),
            port_mapping: None,
            pending_actions: vec![],
        };
        assert_eq!(status.configuration_identity(), Ok(Unconfigured));
        status.stage = LocalApiStage::Down;
        assert_eq!(status.configuration_identity(), Ok(RequiresOfflineRead));
        let id = NodeId::from_bytes([1; 32]);
        status.node_id = Some(id);
        assert_eq!(status.configuration_identity(), Ok(Configured(id)));
        status.stage = LocalApiStage::Starting;
        assert_eq!(
            status.configuration_identity(),
            Err(LocalApiErrorCode::Busy)
        );
        status.stage = LocalApiStage::Running;
        status.run_id = Some(NodeRunId([2; 16]));
        assert_eq!(status.configuration_identity(), Ok(Configured(id)));
        status.node_id = None;
        assert_eq!(
            status.configuration_identity(),
            Err(LocalApiErrorCode::Conflict)
        );
    }

    #[test]
    fn the_same_display_name_can_round_trip_with_either_naming_choice() {
        let wire = serde_json::json!({
            "stage": "running", "run_id": null, "guest_phase": null,
            "node_id": null, "network_id": null, "host_mode": "unix_daemon",
            "access_tier": "admin", "operator": null,
            "display_name": "desk", "has_device_alias": false,
            "active_services": [], "pending_actions": []
        });
        let mut status: LocalApiStatusDto = serde_json::from_value(wire).unwrap();
        assert_eq!(status.display_name.as_deref(), Some("desk"));
        assert!(!status.has_device_alias);
        status.has_device_alias = true;
        let restored: LocalApiStatusDto =
            serde_json::from_value(serde_json::to_value(&status).unwrap()).unwrap();
        assert_eq!(restored, status);
    }

    #[test]
    fn unprobed_and_timed_out_relays_are_not_negative_results() {
        use RelayProbeOutcome::*;

        for (probe, reachable) in [
            (NotProbed, None),
            (TimedOut, None),
            (Unreachable, Some(false)),
            (Reachable { rtt_ms: 0 }, Some(true)),
        ] {
            let row = LocalApiRelayLatencyDto {
                name: "test".into(),
                url: "https://relay.example".into(),
                probe,
                preferred: reachable == Some(true),
                session_active: false,
                cold_handshake_rtt_ms: None,
            };
            let json = serde_json::to_value(&row).unwrap();
            assert_eq!(probe.reachable(), reachable);
            assert_eq!(json["rtt_ms"].as_u64(), probe.rtt_ms());
            assert_eq!(
                serde_json::from_value::<LocalApiRelayLatencyDto>(json).unwrap(),
                row
            );
        }
    }

    #[test]
    fn only_a_qualified_target_delivers_a_redacted_receipt() {
        let package_id = DigestId::from_bytes([4; 32]);
        let waiting = LocalApiReplacementStatus::TargetQualifying { package_id };
        let mut json = serde_json::to_value(waiting).unwrap();
        json["receipt"] = serde_json::json!("signed");
        assert!(serde_json::from_value::<LocalApiReplacementStatus>(json.clone()).is_err());
        json["stage"] = serde_json::json!("target_ready");
        let status: LocalApiReplacementStatus = serde_json::from_value(json).unwrap();
        assert!(!format!("{status:?}").contains("signed"));
        let LocalApiReplacementStatus::TargetReady { receipt, .. } = status else {
            panic!("expected receipt");
        };
        let request = LocalApiRequest::AdminAction {
            action: LocalApiAdminAction::FinalizeReplacement { receipt },
        };
        assert!(!format!("{request:?}").contains("signed"));
        assert_eq!(
            serde_json::to_value(request).unwrap()["action"]["receipt"],
            "signed"
        );
    }

    #[test]
    fn listener_failure_and_clean_stop_have_distinct_stream_receipts() {
        for error in [None, Some(LocalApiErrorCode::Internal)] {
            let closed = LocalApiEvent::StreamClosed {
                stream_id: 7,
                error,
                exit_code: None,
            };
            let json = serde_json::to_value(closed).unwrap();
            assert!(json.get("exit_code").is_none());
            assert_eq!(json["error"], serde_json::json!(error));
        }
    }

    #[test]
    fn serve_entry_keeps_both_switches_and_protocol_spelling() {
        for (enabled, master_enabled) in [(true, false), (false, true)] {
            let row = LocalApiServeEntryDto::from(super::super::ServeRuleSummary {
                id: "udp".into(),
                name: "dns".into(),
                protocol: super::super::ServeRuleProtocol::Udp,
                target: "127.0.0.1:53".parse().unwrap(),
                enabled,
                master_enabled,
                allowed_peers: vec![],
            });
            assert_eq!(row.target, "udp://127.0.0.1:53");
            assert_eq!(row.label.as_deref(), Some("dns"));
            assert_eq!((row.enabled, row.master_enabled), (enabled, master_enabled));
        }
    }

    #[test]
    fn file_preflight_includes_exactly_256_mib() {
        assert!(local_api_file_fits(268_435_456));
        assert!(!local_api_file_fits(268_435_457));
        assert!(!local_api_file_fits(u64::MAX));
    }

    #[test]
    fn selector_requests_are_typed_and_redacted() {
        let id = "ab".repeat(32);
        let peer = serde_json::json!({"alias": "west"});
        let selector = serde_json::json!({"proto": "tcp", "port_start": 80, "port_end": 80});
        for request in [
            serde_json::json!({"op":"virtual_network_acl_by","provider":peer}),
            serde_json::json!({"op":"set_virtual_ip_rule_by","provider":null,
                "peer":peer,"selector":selector,"effect":"deny"}),
            serde_json::json!({"op":"set_subnet_rule_by","provider":{"key":id},
                "route_id":"office","peer":peer,"selector":selector,"effect":null,"sub_prefix":null}),
            serde_json::json!({"op":"withdraw_subnet_route_by","offer":{"bare":"office"},"provider":peer}),
            serde_json::json!({"op":"approve_subnet_route_by","offer":{"exact":id},
                "provider":peer,"route_id":null,"priority":5}),
            serde_json::json!({"op":"subnet_routes"}),
        ] {
            let decoded: LocalApiRequest = serde_json::from_value(request.clone()).unwrap();
            assert!(!format!("{decoded:?}").contains("west"));
            assert_eq!(serde_json::to_value(decoded).unwrap(), request);
        }
        let routes = LocalApiResponse::SubnetRoutes { routes: vec![] };
        assert_eq!(
            serde_json::to_value(routes).unwrap(),
            serde_json::json!({"status":"subnet_routes","routes":[]})
        );
    }

    #[test]
    fn selectors_preserve_ambiguity_provider_scope_and_exact_digests() {
        use LocalApiErrorCode::{AmbiguousPeer, NotFound};

        let a = VerifyingKeyId::from_bytes([1; 32]);
        let b = VerifyingKeyId::from_bytes([2; 32]);
        let alias = LocalApiPeerSelector::Alias("west".into());
        assert_eq!(LocalApiPeerSelector::Key(a).resolve([]), Ok(a));
        assert_eq!(alias.resolve([]), Err(NotFound));
        assert_eq!(alias.resolve([(a, "west")]), Ok(a));
        assert_eq!(
            alias.resolve([(a, "west"), (b, "west")]),
            Err(AmbiguousPeer)
        );
        let first = DigestId::from_bytes([3; 32]);
        let other = DigestId::from_bytes([4; 32]);
        let logical = first.to_string();
        let branch = SubnetOfferCandidate {
            id: first,
            route_id: "branch",
            provider: a,
            withdrawn: false,
        };
        let named = SubnetOfferCandidate {
            id: other,
            route_id: logical.as_str(),
            provider: b,
            withdrawn: false,
        };
        let withdrawn = SubnetOfferCandidate {
            provider: a,
            withdrawn: true,
            ..named
        };
        let offers = [branch, named, withdrawn];
        let bare = LocalApiOfferSelector::Bare(logical.clone());
        let exact = LocalApiOfferSelector::Exact(first);
        assert_eq!(bare.resolve(None, offers), Err(AmbiguousPeer));
        assert_eq!(bare.resolve(Some(a), offers), Ok(first));
        assert_eq!(bare.resolve(Some(b), offers), Ok(other));
        assert_eq!(exact.resolve(None, offers), Ok(first));
        assert_eq!(exact.resolve(Some(b), offers), Err(NotFound));
        let same_provider = SubnetOfferCandidate {
            provider: a,
            ..named
        };
        assert_eq!(
            bare.resolve(Some(a), [branch, same_provider]),
            Err(AmbiguousPeer)
        );
        let retired = SubnetOfferCandidate {
            withdrawn: true,
            ..branch
        };
        assert_eq!(bare.resolve(Some(a), [retired, same_provider]), Ok(other));
        let both = SubnetOfferCandidate {
            id: first,
            ..same_provider
        };
        assert_eq!(bare.resolve(Some(a), [both]), Ok(first));
    }

    #[test]
    fn netcheck_dto_defaults_missing_https_observations_and_round_trips() {
        let legacy = serde_json::json!({
            "captured_at_unix_ms": 1234,
            "udp_available": true,
            "local_ipv4": true,
            "local_ipv6": false,
            "ipv4": null,
            "ipv6": null,
            "mapping_varies_by_dest_ip": null,
            "hairpinning": null,
            "upnp": null,
            "nat_pmp": null,
            "pcp": null,
            "preferred_relay": null,
            "relays": [],
            "captive_portal_suspected": null,
            "summary_zh": "ok",
            "summary_code": "direct_ready",
            "diagnostics_redacted": true
        });
        let mut decoded: LocalApiNetcheckDto = serde_json::from_value(legacy).unwrap();
        assert!(decoded.https_observations.is_empty());

        decoded.https_observations.push(LocalApiHttpsObservationDto {
            url: "https://observe.jasper1024.com".into(),
            protocol: "udp_http3".into(),
            address: "203.0.113.10:41641".parse().unwrap(),
        });
        let wire = serde_json::to_value(&decoded).unwrap();
        let reparsed: LocalApiNetcheckDto = serde_json::from_value(wire).unwrap();
        assert_eq!(reparsed, decoded);
    }
}

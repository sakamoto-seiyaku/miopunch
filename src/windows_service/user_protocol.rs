//! Adapters between the host IPC schema and native runtime values.

use std::time::Duration;

use p2panda_core::VerifyingKey;

pub use miocube_types::host_ipc::*;

use super::media_mux::EpochScope;

/// Minimum LocalAPI-equivalent privilege for each Conn #1 operation.
/// Keep this exhaustive so new wire requests cannot bypass authorization.
pub(super) fn required_control_tier(request: &UserControlRequest) -> LocalApiAccessTier {
    use LocalApiAccessTier::{Admin, Operator, ReadOnly};
    use UserControlRequest::*;

    match request {
        Ping { .. }
        | GetUiSnapshot
        | GetDiagnosticsSnapshot
        | ExportRedactedServiceLog { .. }
        | RunNetcheck
        | VerifyRecoveryCard { .. }
        | PingMember { .. }
        | ListGuests
        | GetRemoteProviderPolicies
        | QueryRemoteProviderPolicies
        | VirtualNetworkStatus
        | VirtualNetworkAcl { .. } => ReadOnly,

        SuspendDesktopAppsForTrayExit
        | PauseNetwork
        | ResumeNetwork
        | SetLocalServiceEnabled { .. }
        | SetLocalServicePeerRule { .. }
        | AddServeRule { .. }
        | SetServeRuleEnabled { .. }
        | RemoveServeRule { .. }
        | StartForward { .. }
        | StopForward { .. }
        | CreatePrecode { .. }
        | RevokePrecode { .. }
        | CancelPairing
        | CreateInvitation
        | DeliverInvitation { .. }
        | DecideAdmission { .. }
        | SaveDeviceAlias { .. }
        | UseSystemDeviceName
        | SetMemberDataRelayEnabled { .. }
        | SetFilesEnabled { .. }
        | SetFilesAccess { .. }
        | SetFileReceiveFolder { .. }
        | SubmitFileShare { .. }
        | CancelFileShare { .. }
        | SavedFilePath { .. }
        | CancelFile { .. }
        | AbandonFile { .. }
        | ClearFilePartial { .. }
        | CheckFileResult { .. }
        | ContinueFile { .. }
        | DecideFile { .. }
        | SetClipboardEnabled { .. }
        | SetClipboardAccess { .. }
        | SetDesktopInputEnabled { .. }
        | ForceReleaseDesktopInput
        | ArrangeDesktopInput { .. }
        | SetDesktopInputPermission { .. }
        | RefreshDesktopInputDisplay { .. }
        | SaveDesktopInputLayout { .. }
        | SetDesktopStreamHostEnabled { .. }
        | SetDesktopStreamAccess { .. }
        | SetDesktopStreamHostMuteEnabled { .. }
        | CreateGuestInvitation { .. }
        | RevokeGuest { .. }
        | SetRemoteProviderPolicy { .. }
        | SetVirtualNetworkEnabled { .. }
        | AcceptSubnetRoute { .. }
        | AdvertiseSubnetRoute { .. }
        | WithdrawSubnetRoute { .. }
        // The dispatcher requires Admin if the provider is not this client.
        | SetVirtualIpRule { .. }
        | SetSubnetRule { .. } => Operator,

        PrepareEncryptedBackup { .. }
        | CreateTeam { .. }
        | JoinTeam { .. }
        | StartPairing { .. }
        | ManageDevice { .. }
        | LegacyExportRecoveryCard { .. }
        | ExportRecoveryCard { .. }
        | MarkRecoveryExported { .. }
        | AcknowledgeRecoverySaved
        | RetryAdmission
        | StartLinkThroughput { .. }
        | StopLinkThroughput { .. }
        | SetVirtualNetworkPool { .. }
        | ApproveSubnetRoute { .. }
        | RevokeSubnetRoute { .. } => Admin,
    }
}

use crate::{
    desktop_input::{Arrangement, Placement},
    desktop_stream::DesktopStreamStatus,
    manual_admission::AdmissionRequest,
    native_client::{
        ClientStatus, FileReceiveFolder, FileShareItem, FileShareItemOutcome, FileShareStatus,
        ManualJoinPhase,
    },
    native_desktop_input::{DesktopDragStatus, DesktopInputStatus},
    native_link_throughput::{
        LinkThroughputFailure, LinkThroughputResult, LinkThroughputSample, LinkThroughputStopReason,
    },
    native_member_links::{
        MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks, MemberPathQuality, MemberPing,
        MemberPingFailure, MemberPingStage,
    },
    protocol_types::{endpoint_id, node_id, verifying_key, verifying_key_id},
};

impl From<&UserViewerOpenInfo> for EpochScope {
    fn from(info: &UserViewerOpenInfo) -> Self {
        Self {
            media_epoch: info.media_epoch,
            audio_epoch: info.audio_epoch,
        }
    }
}

impl From<&FileReceiveFolder> for FileReceiveFolderDto {
    fn from(folder: &FileReceiveFolder) -> Self {
        match folder {
            FileReceiveFolder::SystemDownloads => Self::SystemDownloads,
            FileReceiveFolder::ChosenDirectory(path) => {
                Self::ChosenDirectory { path: path.clone() }
            }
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

impl From<&Placement> for PlacementDto {
    fn from(placement: &Placement) -> Self {
        Self {
            node: verifying_key_id(placement.node),
            offset: placement.offset,
            monitors: placement.monitors.clone(),
        }
    }
}

impl TryFrom<PlacementDto> for Placement {
    type Error = p2panda_core::IdentityError;

    fn try_from(dto: PlacementDto) -> Result<Self, Self::Error> {
        Ok(Self {
            node: verifying_key(dto.node)?,
            offset: dto.offset,
            monitors: dto.monitors,
        })
    }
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
            arrangement: status
                .arrangement
                .as_ref()
                .map(|layout| layout.placements().iter().map(PlacementDto::from).collect()),
            layout_version: status.layout_version.map(|(v, key)| (v, key.to_string())),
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

impl TryFrom<DesktopInputStatusDto> for DesktopInputStatus {
    type Error = String;

    fn try_from(dto: DesktopInputStatusDto) -> Result<Self, Self::Error> {
        let parse_vk = |s: &str| s.parse::<VerifyingKey>().ok();
        Ok(Self {
            capable: dto.capable,
            enabled: dto.enabled,
            available: dto.available,
            drop_error: dto.drop_error,
            standby: dto.standby.iter().filter_map(|s| parse_vk(s)).collect(),
            suspended_for_stream: dto
                .suspended_for_stream
                .iter()
                .filter_map(|s| parse_vk(s))
                .collect(),
            last_reason: dto.last_reason,
            drag: dto.drag.into(),
            arrangement: dto
                .arrangement
                .map(|placements| {
                    let placements = placements
                        .into_iter()
                        .map(Placement::try_from)
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| error.to_string())?;
                    Arrangement::new(placements).map_err(str::to_owned)
                })
                .transpose()?,
            layout_version: dto
                .layout_version
                .and_then(|(v, k)| parse_vk(&k).map(|vk| (v, vk))),
            layout_pending_peers: dto.layout_pending_peers,
            controlling: dto.controlling.as_deref().and_then(parse_vk),
            controlled_by: dto.controlled_by.as_deref().and_then(parse_vk),
            permitted_members: dto
                .permitted_members
                .iter()
                .filter_map(|s| parse_vk(s))
                .collect(),
            display_sizes: dto
                .display_sizes
                .into_iter()
                .filter_map(|(k, v)| parse_vk(&k).map(|vk| (vk, v)))
                .collect(),
            handoff_issue: dto
                .handoff_issue
                .and_then(|(k, issue)| parse_vk(&k).map(|vk| (vk, issue))),
        })
    }
}

pub(crate) fn desktop_stream_host_status(
    status: &DesktopStreamStatus,
    host_mute_enabled: bool,
) -> DesktopStreamHostStatusDto {
    DesktopStreamHostStatusDto {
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

impl From<&MemberLinks> for MemberLinksDto {
    fn from(links: &MemberLinks) -> Self {
        Self {
            network: links.network.into(),
            peers: links
                .peers
                .iter()
                .map(|peer| MemberLinkDto {
                    peer: node_id(peer.peer),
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
                                relay_via: path.relay_via.map(node_id),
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

fn parse_address_scope(value: &str) -> Option<iroh::AddressScope> {
    match value {
        "private-lan" => Some(iroh::AddressScope::PrivateLan),
        "public" => Some(iroh::AddressScope::Public),
        "overlay" => Some(iroh::AddressScope::Overlay),
        _ => None,
    }
}

impl TryFrom<MemberLinksDto> for MemberLinks {
    type Error = String;

    fn try_from(dto: MemberLinksDto) -> Result<Self, Self::Error> {
        let network = dto
            .network
            .try_into()
            .map_err(|err| format!("invalid network identity: {err}"))?;
        let mut peers = Vec::with_capacity(dto.peers.len());
        for peer in dto.peers {
            let peer_id =
                endpoint_id(peer.peer).map_err(|err| format!("invalid peer endpoint id: {err}"))?;
            let session = match peer.session {
                Some(session) => {
                    let mut paths = Vec::with_capacity(session.paths.len());
                    for path in session.paths {
                        let relay_via = match path.relay_via {
                            Some(raw) => Some(
                                endpoint_id(raw)
                                    .map_err(|err| format!("invalid relay_via id: {err}"))?,
                            ),
                            None => None,
                        };
                        paths.push(MemberLinkPath {
                            id: path.id,
                            kind: path.kind,
                            selected: path.selected,
                            address_scope: path
                                .address_scope
                                .as_deref()
                                .and_then(parse_address_scope),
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
                peer: peer_id,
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

impl From<&MemberPing> for MemberPingDto {
    fn from(ping: &MemberPing) -> Self {
        Self {
            request_id: ping.request_id,
            network: ping.network.into(),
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
            network: dto
                .network
                .try_into()
                .map_err(|err| format!("invalid network identity: {err}"))?,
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

pub(super) fn map_admission_stage(status: &ClientStatus, holds_genesis: bool) -> ServiceNodeStage {
    if status.membership_ended {
        return ServiceNodeStage::Left;
    }
    let phase = status.manual_join_phase();
    if phase == ManualJoinPhase::Complete && holds_genesis && !status.recovery_saved {
        return ServiceNodeStage::RecoveryRequired;
    }
    if status.manual_rejected {
        return ServiceNodeStage::Rejected;
    }
    match phase {
        ManualJoinPhase::Contacting => ServiceNodeStage::Contacting,
        ManualJoinPhase::AwaitingApproval => ServiceNodeStage::WaitingApproval,
        ManualJoinPhase::Joining => ServiceNodeStage::Joining,
        ManualJoinPhase::Complete => ServiceNodeStage::Ready,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_network_control_requests_require_the_expected_tier() {
        use LocalApiAccessTier::{Admin, Operator, ReadOnly};
        use UserControlRequest::*;
        use miocube_types::{DigestId, VerifyingKeyId, virtual_network::VirtualNetworkSelectorDto};

        let offer_id = DigestId::from_bytes([1; 32]);
        let peer = VerifyingKeyId::from_bytes([2; 32]);
        let selector = VirtualNetworkSelectorDto {
            proto: None,
            port_start: None,
            port_end: None,
        };
        for (request, tier) in [
            (VirtualNetworkStatus, ReadOnly),
            (VirtualNetworkAcl { provider: None }, ReadOnly),
            (SetVirtualNetworkEnabled { enabled: true }, Operator),
            (
                AcceptSubnetRoute {
                    route_id: "lan".into(),
                    enabled: true,
                    via6: true,
                },
                Operator,
            ),
            (
                AdvertiseSubnetRoute {
                    prefix: "192.168.10.0/24".into(),
                    route_id: None,
                    backup_for_route_id: Some("branch".into()),
                    label: None,
                },
                Operator,
            ),
            (WithdrawSubnetRoute { offer_id }, Operator),
            // The common dispatcher checks whether explicit providers are local.
            (
                SetVirtualIpRule {
                    provider: Some(peer),
                    peer,
                    selector: selector.clone(),
                    effect: None,
                },
                Operator,
            ),
            (
                SetSubnetRule {
                    provider: Some(peer),
                    route_id: "lan".into(),
                    peer,
                    sub_prefix: None,
                    selector,
                    effect: None,
                },
                Operator,
            ),
            (
                SetVirtualNetworkPool {
                    ipv4_cidr: "100.64.0.0/10".into(),
                    ula_prefix: Some("fd12:3456:789a::/48".into()),
                },
                Admin,
            ),
            (
                ApproveSubnetRoute {
                    offer_id,
                    approve_as_backup_for: Some("branch".into()),
                    priority: None,
                },
                Admin,
            ),
            (RevokeSubnetRoute { offer_id }, Admin),
        ] {
            let wire = serde_json::to_value(&request).unwrap();
            let decoded: UserControlRequest = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), wire);
            assert_eq!(required_control_tier(&decoded), tier, "{request:?}");
        }
    }

    #[test]
    fn both_pool_protocols_preserve_absent_or_blank_ula() {
        use serde_json::{Value, json};
        for prefix in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!("fd01::/48")),
        ] {
            let mut wire = json!({"op":"set_virtual_network_pool", "ipv4_cidr":"100.64.0.0/10"});
            if let Some(value) = prefix {
                wire["ipv6_ula_cidr"] = value;
            }
            let expected = wire["ipv6_ula_cidr"].as_str().filter(|s| !s.is_empty());
            let control: UserControlRequest = serde_json::from_value(wire.clone()).unwrap();
            let local: LocalApiRequest = serde_json::from_value(wire.clone()).unwrap();
            assert!(
                matches!(&control, UserControlRequest::SetVirtualNetworkPool { ula_prefix, .. } if ula_prefix.as_deref() == expected)
            );
            assert!(
                matches!(&local, LocalApiRequest::SetVirtualNetworkPool { ula_prefix, .. } if ula_prefix.as_deref() == expected)
            );
        }
        let bad = json!({"op":"set_virtual_network_pool","ipv4_cidr":"10.0.0.0/8","ula_prefix":"not a prefix"});
        assert!(serde_json::from_value::<UserControlRequest>(bad.clone()).is_err());
        assert!(serde_json::from_value::<LocalApiRequest>(bad).is_err());
    }

    #[test]
    fn acceptance_response_round_trips_on_both_protocols() {
        let wire = serde_json::json!({"status":"subnet_route_acceptance", "route": {
            "route_id":"branch", "site_id":7, "prefix":"192.168.10.0/24", "via6_prefix":"fd01:0:0:4601:0:7::/96",
            "label":null, "primary_provider":null, "active_provider":null, "offers":[],
            "local_accepted":true, "accept_mode":"bare_ipv4", "installed":false,
            "blocked_reason":"physical_precedence_unavailable", "overlapping_local_subnets":[],
            "bare_ipv4_preflight":{"availability":"blocked","blockers":[{"reason":"physical_precedence_unavailable","conflicts":[]}]},
            "via6_preflight":{"availability":"available"}
        }});
        let control: UserControlResponse = serde_json::from_value(wire.clone()).unwrap();
        let local: LocalApiResponse = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(control).unwrap(), wire);
        assert_eq!(serde_json::to_value(local).unwrap(), wire);
    }

    #[test]
    fn address_scope_labels_round_trip() {
        for scope in [
            iroh::AddressScope::PrivateLan,
            iroh::AddressScope::Public,
            iroh::AddressScope::Overlay,
        ] {
            assert_eq!(parse_address_scope(scope.as_str()), Some(scope));
        }
        assert_eq!(parse_address_scope("unknown"), None);
    }

    #[test]
    fn member_links_round_trip_preserves_path_scopes() {
        use crate::{management_auth::NetworkAnchor, native_client::MemberPathKind};
        use p2panda_core::{Hash, SigningKey};

        let root = SigningKey::generate().verifying_key();
        let peer = iroh::EndpointId::from_bytes(root.as_bytes()).unwrap();
        let paths = [
            iroh::AddressScope::PrivateLan,
            iroh::AddressScope::Public,
            iroh::AddressScope::Overlay,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, scope)| MemberLinkPath {
            id: index.to_string(),
            kind: MemberPathKind::Direct,
            selected: index == 0,
            address_scope: Some(scope),
            relay_via: None,
            quality: MemberPathQuality::default(),
        })
        .collect();
        let links = MemberLinks {
            network: NetworkAnchor {
                root,
                genesis: Hash::digest(b"scope-test"),
            },
            peers: vec![MemberLink {
                peer,
                display_name: None,
                session: Some(MemberLinkSession { id: None, paths }),
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: false,
        };
        let dto = MemberLinksDto::from(&links);
        assert_eq!(MemberLinks::try_from(dto).unwrap(), links);
    }
}

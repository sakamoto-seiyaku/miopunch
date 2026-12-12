//! Convert between transport/authentication values and host-facing value types.

use iroh::{EndpointId, KeyParsingError};
use miocube_core::membership_view::{MemberView, PendingAdmissionView, request_id};
use miocube_types::{
    AddressHint, DigestId, EndpointAddress, MemberAccess, MemberAccessLevel, NodeId,
    VerifyingKeyId,
    host_ipc::{
        LinkThroughputFailureDto, LinkThroughputStopReasonDto, MemberLinkDto, MemberLinkPathDto,
        MemberLinkSessionDto, MemberLinksDto, MemberPingDto, MemberPingFailureDto,
        MemberPingStageDto, MemberRoleDto, ServiceJoinRequestDto, ThroughputResultDto,
        ThroughputSampleDto,
    },
};
use p2panda_auth::{Access, AccessLevel};
use p2panda_core::{Hash, IdentityError, VerifyingKey};

use crate::{
    manual_admission::AdmissionRequest,
    native_link_throughput::{
        LinkThroughputFailure, LinkThroughputResult, LinkThroughputSample, LinkThroughputStopReason,
    },
    native_member_links::{MemberLinks, MemberPing, MemberPingStage},
};

/// Helper formatting `AdmissionRequest::request_id` consistently with NSH onboarding.
pub fn format_admission_request_id(request: &AdmissionRequest) -> String {
    request_id(request.request_id)
}

pub(crate) fn join_request_dto(request: PendingAdmissionView) -> ServiceJoinRequestDto {
    ServiceJoinRequestDto {
        id: request.id(),
        applicant: request.applicant.to_string(),
        name: request.display_name,
    }
}

pub(crate) fn member_role(member: &MemberView) -> MemberRoleDto {
    if member.administrator {
        MemberRoleDto::Administrator
    } else {
        MemberRoleDto::Member
    }
}

pub fn member_access<C>(access: Access<C>) -> MemberAccess<C> {
    let level = match access.level {
        AccessLevel::Pull => MemberAccessLevel::Pull,
        AccessLevel::Read => MemberAccessLevel::Read,
        AccessLevel::Write => MemberAccessLevel::Write,
        AccessLevel::Manage => MemberAccessLevel::Manage,
    };
    MemberAccess {
        conditions: access.conditions,
        level,
    }
}

pub fn auth_access<C>(access: MemberAccess<C>) -> Access<C> {
    let level = match access.level {
        MemberAccessLevel::Pull => AccessLevel::Pull,
        MemberAccessLevel::Read => AccessLevel::Read,
        MemberAccessLevel::Write => AccessLevel::Write,
        MemberAccessLevel::Manage => AccessLevel::Manage,
    };
    Access {
        conditions: access.conditions,
        level,
    }
}

pub fn node_id(endpoint: EndpointId) -> NodeId {
    NodeId::from_bytes(*endpoint.as_bytes())
}

pub fn endpoint_id(id: NodeId) -> Result<EndpointId, KeyParsingError> {
    EndpointId::from_bytes(id.as_bytes())
}

pub fn verifying_key_id(key: VerifyingKey) -> VerifyingKeyId {
    VerifyingKeyId::from_bytes(*key.as_bytes())
}

pub fn verifying_key(id: VerifyingKeyId) -> Result<VerifyingKey, IdentityError> {
    VerifyingKey::from_bytes(id.as_bytes())
}

pub(crate) fn endpoint_address(
    address: EndpointAddress,
) -> Result<iroh::EndpointAddr, crate::native_client::ClientError> {
    let id = endpoint_id(address.id)?;
    let mut addrs = Vec::with_capacity(address.addrs.len());
    for hint in address.addrs {
        addrs.push(match hint {
            AddressHint::Relay(url) => iroh::TransportAddr::Relay(url.parse()?),
            AddressHint::Ip(addr) => iroh::TransportAddr::Ip(addr),
            AddressHint::Custom { id, data } => {
                iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(id, &data))
            }
        });
    }
    Ok(iroh::EndpointAddr::from_parts(id, addrs))
}

pub(crate) fn digest(id: DigestId) -> Hash {
    Hash::from_bytes(*id.as_bytes())
}

// LocalAPI and companion diagnostics share one projection of the native observations.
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

#[cfg(test)]
mod tests {
    use miocube_types::NetworkId;
    use serde_json::to_value;

    use crate::management_auth::NetworkAnchor;

    use super::*;

    #[test]
    fn native_grants_and_identities_round_trip_without_changing_json() {
        for mut native in [
            Access::pull(),
            Access::read(),
            Access::write(),
            Access::manage(),
        ] {
            native.conditions = Some("/shared");
            let neutral = member_access(native.clone());
            assert_eq!(to_value(neutral).unwrap(), to_value(&native).unwrap());
            assert_eq!(auth_access(neutral), native);
        }

        let secret = [17; 32];
        let endpoint = iroh::SecretKey::from_bytes(&secret).public();
        let signing_key = p2panda_core::SigningKey::from_bytes(&secret);
        let key = signing_key.verifying_key();
        assert_eq!(endpoint_id(node_id(endpoint)).unwrap(), endpoint);
        assert_eq!(verifying_key(verifying_key_id(key)).unwrap(), key);
        assert_eq!(
            to_value(node_id(endpoint)).unwrap(),
            to_value(endpoint).unwrap()
        );
        assert_eq!(
            to_value(verifying_key_id(key)).unwrap(),
            to_value(key).unwrap()
        );

        let anchor = NetworkAnchor {
            root: key,
            genesis: Hash::from_bytes([31; 32]),
        };
        let network = NetworkId::from(anchor);
        assert_eq!(NetworkAnchor::try_from(network).unwrap(), anchor);
        assert_eq!(to_value(network).unwrap(), to_value(anchor).unwrap());
    }

    #[test]
    fn command_address_retains_all_native_address_hints() {
        let addr = iroh::EndpointAddr::from_parts(
            iroh::SecretKey::from_bytes(&[17; 32]).public(),
            [
                iroh::TransportAddr::Ip("127.0.0.1:42".parse().unwrap()),
                iroh::TransportAddr::Relay("https://example.com/".parse().unwrap()),
                iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(27, &[0, 3, 255])),
            ],
        );
        let wire = to_value(&addr).unwrap();
        let neutral: EndpointAddress = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(to_value(&neutral).unwrap(), wire);
        assert_eq!(endpoint_address(neutral).unwrap(), addr);
    }
}

//! Serializable views of virtual IPs, subnet routes, and their access rules.

use serde::{Deserialize, Serialize};

use crate::{DigestId, VerifyingKeyId};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualNetworkPoolDto {
    pub ipv4_cidr: String,
    pub ipv6_ula_cidr: String,
    pub is_custom: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualNetworkProto {
    Tcp,
    Udp,
    Icmp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualNetworkRuleEffect {
    Allow,
    Deny,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualNetworkSelectorDto {
    pub proto: Option<VirtualNetworkProto>,
    pub port_start: Option<u16>,
    pub port_end: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualIpRuleDto {
    pub provider: VerifyingKeyId,
    pub peer: VerifyingKeyId,
    pub selector: VirtualNetworkSelectorDto,
    pub effect: VirtualNetworkRuleEffect,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetRuleDto {
    pub provider: VerifyingKeyId,
    pub route_id: String,
    pub peer: VerifyingKeyId,
    pub sub_prefix: Option<String>,
    pub selector: VirtualNetworkSelectorDto,
    pub effect: VirtualNetworkRuleEffect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubnetAcceptMode {
    BareIpv4,
    Via6,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubnetOfferApproval {
    Pending,
    Approved,
    /// Verified decisions exist but cannot take effect together.
    Conflicted,
    Revoked,
    Withdrawn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubnetApprovalAction {
    Approve,
    Revoke,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubnetRouteBlockReason {
    LocalOverlap,
    RemoteOverlap,
    SiteIdCollision,
    Via6PrefixUnavailable,
    PoolOverlap,
    PhysicalPrecedenceUnavailable,
    ApprovalConflict,
    NotApproved,
    UnsupportedPlatform,
    Disabled,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetRouteBlockerDto {
    pub reason: SubnetRouteBlockReason,
    /// Physical or pool prefixes, or logical route IDs, according to the reason.
    pub conflicts: Vec<String>,
    /// Present instead of inline conflicts for a paged overview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<SubnetConflictSummaryDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetConflictSummaryDto {
    /// Identifies the ordered, caller-visible snapshot including physical
    /// prefixes, local consent and policy. Not a grant to read that view.
    pub revision: DigestId,
    pub count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubnetConflictQuery {
    pub revision: DigestId,
    pub route_id: String,
    pub mode: SubnetAcceptMode,
    pub reason: SubnetRouteBlockReason,
    pub offset: usize,
}

/// Maximum compact JSON size of the page, excluding the RPC envelope.
pub const SUBNET_CONFLICT_PAGE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetConflictPage {
    pub revision: DigestId,
    pub conflicts: Vec<String>,
    pub next_offset: Option<usize>,
}

impl SubnetConflictQuery {
    /// Supply the matching route/mode/reason after access filtering, in
    /// snapshot order. Never continue a cursor against a different revision.
    pub fn page<'a>(
        &self,
        revision: DigestId,
        mut conflicts: impl Iterator<Item = &'a str>,
    ) -> Result<SubnetConflictPage, crate::host_ipc::LocalApiErrorCode> {
        use crate::host_ipc::LocalApiErrorCode::{Conflict, InvalidArgument};

        if self.revision != revision {
            return Err(Conflict);
        }
        if self.offset != 0 && conflicts.nth(self.offset - 1).is_none() {
            return Err(InvalidArgument);
        }
        let mut page = SubnetConflictPage {
            revision,
            conflicts: Vec::new(),
            next_offset: None,
        };
        // Reserve the fixed object, hex digest and longest decimal cursor.
        // Count actual escaped bytes; reuse a single scratch string buffer.
        let mut remaining = SUBNET_CONFLICT_PAGE_BYTES - 160;
        let mut encoded = Vec::new();
        for value in conflicts {
            encoded.clear();
            if value.len() <= remaining {
                serde_json::to_writer(&mut encoded, value).expect("string to Vec");
            }
            if encoded.is_empty() || encoded.len() + 1 > remaining {
                if page.conflicts.is_empty() {
                    return Err(InvalidArgument);
                }
                page.next_offset = Some(self.offset + page.conflicts.len());
                break;
            }
            remaining -= encoded.len() + 1;
            page.conflicts.push(value.to_owned());
        }
        Ok(page)
    }
}

/// Feasibility in one host snapshot, independent of consent and installation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "availability", rename_all = "snake_case")]
pub enum SubnetRoutePreflightDto {
    Available,
    Blocked {
        blockers: Vec<SubnetRouteBlockerDto>,
    },
}

impl SubnetRoutePreflightDto {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    pub fn blockers(&self) -> &[SubnetRouteBlockerDto] {
        match self {
            Self::Available => &[],
            Self::Blocked { blockers } => blockers,
        }
    }

    pub fn block(&mut self, reason: SubnetRouteBlockReason, conflicts: Vec<String>) {
        self.push_blocker(SubnetRouteBlockerDto {
            reason,
            conflicts,
            detail: None,
        });
    }

    /// Construct a blocker from a group count without materializing its IDs.
    pub fn block_summary(
        &mut self,
        reason: SubnetRouteBlockReason,
        revision: DigestId,
        count: usize,
    ) {
        self.push_blocker(SubnetRouteBlockerDto {
            reason,
            conflicts: Vec::new(),
            detail: Some(SubnetConflictSummaryDto { revision, count }),
        });
    }

    /// Project a full preflight without cloning its conflict lists.
    pub fn overview(&self, revision: DigestId) -> Self {
        let mut view = Self::Available;
        for blocker in self.blockers() {
            if blocker.conflicts.is_empty() {
                view.push_blocker(blocker.clone());
            } else {
                view.block_summary(blocker.reason, revision, blocker.conflicts.len());
            }
        }
        view
    }

    fn push_blocker(&mut self, blocker: SubnetRouteBlockerDto) {
        match self {
            Self::Available => {
                *self = Self::Blocked {
                    blockers: vec![blocker],
                }
            }
            Self::Blocked { blockers } => blockers.push(blocker),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetOfferDto {
    pub offer_id: DigestId,
    pub provider: VerifyingKeyId,
    pub prefix: String,
    pub route_id: Option<String>,
    #[serde(default)]
    pub backup_for_route_id: Option<String>,
    pub site_id: Option<u32>,
    pub priority: u16,
    pub label: Option<String>,
    pub approval: SubnetOfferApproval,
    /// The signed frontier still holds an approval, even when ineffective.
    pub has_raw_approval: bool,
    pub provider_online: bool,
}

impl SubnetOfferDto {
    /// A display decision only. The signer rechecks authority and the frontier.
    pub fn approval_action(&self, can_approve_routes: bool) -> Option<SubnetApprovalAction> {
        use SubnetOfferApproval::*;

        if !can_approve_routes {
            None
        } else if self.has_raw_approval {
            Some(SubnetApprovalAction::Revoke)
        } else if matches!(self.approval, Pending | Revoked) {
            Some(SubnetApprovalAction::Approve)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetRouteViewDto {
    pub route_id: String,
    pub site_id: u32,
    pub prefix: String,
    pub via6_prefix: String,
    pub label: Option<String>,
    pub primary_provider: Option<VerifyingKeyId>,
    pub active_provider: Option<VerifyingKeyId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_provider: Option<VerifyingKeyId>,
    pub offers: Vec<SubnetOfferDto>,
    pub local_accepted: bool,
    pub accept_mode: Option<SubnetAcceptMode>,
    pub installed: bool,
    pub blocked_reason: Option<SubnetRouteBlockReason>,
    /// Physical overlaps for the currently selected route mode.
    pub overlapping_local_subnets: Vec<String>,
    pub bare_ipv4_preflight: SubnetRoutePreflightDto,
    pub via6_preflight: SubnetRoutePreflightDto,
}

impl SubnetRouteViewDto {
    pub fn preflight(&self, mode: SubnetAcceptMode) -> &SubnetRoutePreflightDto {
        match mode {
            SubnetAcceptMode::BareIpv4 => &self.bare_ipv4_preflight,
            SubnetAcceptMode::Via6 => &self.via6_preflight,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerVirtualIpDto {
    pub peer: VerifyingKeyId,
    pub alias: String,
    pub ipv4: Option<String>,
    pub ipv6: Option<String>,
    pub conflict_unresolved: bool,
    pub online: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualNetworkAclSnapshotDto {
    pub provider: VerifyingKeyId,
    pub virtual_ip_rules: Vec<VirtualIpRuleDto>,
    pub subnet_rules: Vec<SubnetRuleDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OverlayProbeState {
    Checked,
    Unavailable { reason: String },
}

impl Default for OverlayProbeState {
    fn default() -> Self {
        Self::Unavailable {
            reason: "host did not report an overlay probe".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalVipConflict {
    AllocationCollision,
    PhysicalOverlap,
}

/// Classify each family before filtering addresses for runtime availability.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalVipConflicts {
    pub ipv4: Option<LocalVipConflict>,
    pub ipv6: Option<LocalVipConflict>,
}

impl LocalVipConflicts {
    pub fn any(self) -> bool {
        self.ipv4.is_some() || self.ipv6.is_some()
    }

    pub fn needs_claim(self) -> bool {
        [self.ipv4, self.ipv6].contains(&Some(LocalVipConflict::AllocationCollision))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualNetworkStatusDto {
    pub supported: bool,
    pub unsupported_reason: Option<String>,
    pub enabled: bool,
    pub running: bool,
    pub interface_name: Option<String>,
    pub mtu: u16,
    pub pool: VirtualNetworkPoolDto,
    pub local_ipv4: Option<String>,
    pub local_ipv6: Option<String>,
    /// Aggregate warning from local_conflicts.any(), not a claim affordance.
    pub local_conflict_unresolved: bool,
    pub local_conflicts: LocalVipConflicts,
    pub peers: Vec<PeerVirtualIpDto>,
    pub routes: Vec<SubnetRouteViewDto>,
    pub local_physical_subnets: Vec<String>,
    pub active_conntrack_flows: usize,
    pub active_snat_flows: usize,
    pub can_edit_pool: bool,
    pub can_manage_routes: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guarantees_physical_precedence: bool,
    #[serde(default)]
    pub overlay_probe_state: OverlayProbeState,
    #[serde(default)]
    pub pool_overlay_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_manage_local: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_manage_pool: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_approve_routes: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_edit_remote_acl: bool,
}

impl VirtualNetworkStatusDto {
    pub fn can_claim_conflict_ip(&self) -> bool {
        self.can_manage_local && self.local_conflicts.needs_claim()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use std::fmt::Debug;

    fn round_trip<T: Serialize + DeserializeOwned + Debug + PartialEq>(value: &T) {
        let json = serde_json::to_string(value).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value);
    }

    #[test]
    fn dense_overview_keeps_every_reason_without_repeating_ids() {
        let revision = DigestId::from_bytes([5; 32]);
        let mut full = SubnetRoutePreflightDto::Available;
        full.block(SubnetRouteBlockReason::Disabled, vec![]);
        let ids = (0..359).map(|id| format!("{id:064}")).collect();
        full.block(SubnetRouteBlockReason::RemoteOverlap, ids);
        let view = full.overview(revision);
        let blockers = view.blockers();
        assert_eq!(blockers[0].reason, SubnetRouteBlockReason::Disabled);
        assert_eq!(blockers[1].reason, SubnetRouteBlockReason::RemoteOverlap);
        assert!(blockers[1].conflicts.is_empty());
        let detail = blockers[1].detail.as_ref().unwrap();
        assert_eq!(detail.count, 359);
        assert_eq!(detail.revision, revision);
        assert_eq!(full.blockers()[1].conflicts.len(), 359);
        round_trip(&view);
        let encoded = serde_json::to_vec(&vec![view; 360]).unwrap();
        assert!(encoded.len() < crate::host_ipc::frame::MAX_FRAME_BYTES);
    }

    #[test]
    fn conflict_pages_account_for_escaping_and_reject_stale_cursors() {
        use crate::host_ipc::LocalApiErrorCode::{Conflict, InvalidArgument};

        let revision = DigestId::from_bytes([7; 32]);
        let mut query = SubnetConflictQuery {
            revision,
            route_id: "office".into(),
            mode: SubnetAcceptMode::BareIpv4,
            reason: SubnetRouteBlockReason::RemoteOverlap,
            offset: 0,
        };
        let ids: Vec<_> = (0..3000).map(|n| format!("{n:060}\"\\\n")).collect();
        let values = || ids.iter().map(String::as_str);
        assert_eq!(
            query.page(DigestId::from_bytes([8; 32]), values()),
            Err(Conflict)
        );
        let mut all = Vec::new();
        loop {
            let page = query.page(revision, values()).unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= SUBNET_CONFLICT_PAGE_BYTES);
            assert!(!page.conflicts.is_empty());
            all.extend(page.conflicts);
            let Some(next) = page.next_offset else { break };
            assert_eq!(next, all.len());
            query.offset = next;
        }
        assert!(query.offset > 0);
        assert_eq!(all, ids);
        query.offset = usize::MAX;
        assert_eq!(query.page(revision, values()), Err(InvalidArgument));
    }

    #[test]
    fn status_and_acl_round_trip_nested_dtos() {
        let provider = VerifyingKeyId::from_bytes([1; 32]);
        let peer = VerifyingKeyId::from_bytes([2; 32]);
        let selector = VirtualNetworkSelectorDto {
            proto: Some(VirtualNetworkProto::Tcp),
            port_start: Some(80),
            port_end: Some(443),
        };
        let acl = VirtualNetworkAclSnapshotDto {
            provider,
            virtual_ip_rules: vec![VirtualIpRuleDto {
                provider,
                peer,
                selector: selector.clone(),
                effect: VirtualNetworkRuleEffect::Allow,
            }],
            subnet_rules: vec![SubnetRuleDto {
                provider,
                route_id: "route-1".into(),
                peer,
                sub_prefix: Some("192.168.1.0/25".into()),
                selector,
                effect: VirtualNetworkRuleEffect::Deny,
            }],
        };
        round_trip(&acl);
        let mut status = VirtualNetworkStatusDto {
            supported: true,
            unsupported_reason: None,
            enabled: true,
            running: true,
            interface_name: Some("mio0".into()),
            mtu: 1280,
            pool: VirtualNetworkPoolDto {
                ipv4_cidr: "100.64.0.0/10".into(),
                ipv6_ula_cidr: "fd12:3456:789a::/48".into(),
                is_custom: false,
            },
            local_ipv4: Some("100.64.0.1".into()),
            local_ipv6: Some("fd12:3456:789a::1".into()),
            local_conflict_unresolved: false,
            local_conflicts: LocalVipConflicts::default(),
            peers: vec![PeerVirtualIpDto {
                peer,
                alias: "peer".into(),
                ipv4: None,
                ipv6: Some("fd12:3456:789a::2".into()),
                conflict_unresolved: true,
                online: true,
            }],
            routes: vec![SubnetRouteViewDto {
                route_id: "route-1".into(),
                site_id: 7,
                prefix: "192.168.1.0/24".into(),
                via6_prefix: "fd12:3456:789a:1:0:7::/96".into(),
                label: Some("office".into()),
                primary_provider: Some(provider),
                active_provider: None,
                preferred_provider: None,
                offers: vec![SubnetOfferDto {
                    offer_id: DigestId::from_bytes([3; 32]),
                    provider,
                    prefix: "192.168.1.0/24".into(),
                    route_id: Some("route-1".into()),
                    backup_for_route_id: Some("route-1".into()),
                    site_id: Some(7),
                    priority: 10,
                    label: None,
                    approval: SubnetOfferApproval::Approved,
                    has_raw_approval: true,
                    provider_online: true,
                }],
                local_accepted: true,
                accept_mode: Some(SubnetAcceptMode::Via6),
                installed: false,
                blocked_reason: Some(SubnetRouteBlockReason::LocalOverlap),
                overlapping_local_subnets: vec!["fd12:3456:789a::/48".into()],
                bare_ipv4_preflight: SubnetRoutePreflightDto::Available,
                via6_preflight: SubnetRoutePreflightDto::Blocked {
                    blockers: vec![SubnetRouteBlockerDto {
                        reason: SubnetRouteBlockReason::LocalOverlap,
                        conflicts: vec!["fd12:3456:789a::/48".into()],
                        detail: None,
                    }],
                },
            }],
            local_physical_subnets: vec!["fd12:3456:789a::/48".into()],
            active_conntrack_flows: 3,
            active_snat_flows: 2,
            can_edit_pool: false,
            can_manage_routes: true,
            guarantees_physical_precedence: true,
            overlay_probe_state: OverlayProbeState::Checked,
            pool_overlay_warnings: vec!["IPv4 pool overlaps Tailscale".into()],
            can_manage_local: true,
            can_manage_pool: false,
            can_approve_routes: true,
            can_edit_remote_acl: true,
        };
        round_trip(&status);
        status.local_conflicts.ipv4 = Some(LocalVipConflict::PhysicalOverlap);
        assert!(status.local_conflicts.any());
        assert!(!status.can_claim_conflict_ip());
        status.local_conflicts.ipv6 = Some(LocalVipConflict::AllocationCollision);
        assert!(status.can_claim_conflict_ip());
        status.can_manage_local = false;
        assert!(!status.can_claim_conflict_ip());

        let offer = &mut status.routes[0].offers[0];
        offer.approval = SubnetOfferApproval::Conflicted;
        assert_eq!(
            offer.approval_action(true),
            Some(SubnetApprovalAction::Revoke)
        );
        assert_eq!(offer.approval_action(false), None);
        offer.approval = SubnetOfferApproval::Withdrawn;
        assert_eq!(
            offer.approval_action(true),
            Some(SubnetApprovalAction::Revoke)
        );
        offer.has_raw_approval = false;
        assert_eq!(offer.approval_action(true), None);
        offer.approval = SubnetOfferApproval::Revoked;
        assert_eq!(
            offer.approval_action(true),
            Some(SubnetApprovalAction::Approve)
        );
    }

    #[test]
    fn enum_tags_are_snake_case() {
        fn check<T: Serialize + DeserializeOwned + Debug + PartialEq>(values: &[(T, &str)]) {
            for (value, tag) in values {
                assert_eq!(serde_json::to_value(value).unwrap(), serde_json::json!(tag));
                round_trip(value);
            }
        }
        check(&[
            (VirtualNetworkProto::Tcp, "tcp"),
            (VirtualNetworkProto::Udp, "udp"),
            (VirtualNetworkProto::Icmp, "icmp"),
        ]);
        check(&[
            (VirtualNetworkRuleEffect::Allow, "allow"),
            (VirtualNetworkRuleEffect::Deny, "deny"),
        ]);
        check(&[
            (SubnetAcceptMode::BareIpv4, "bare_ipv4"),
            (SubnetAcceptMode::Via6, "via6"),
        ]);
        check(&[
            (SubnetOfferApproval::Pending, "pending"),
            (SubnetOfferApproval::Approved, "approved"),
            (SubnetOfferApproval::Conflicted, "conflicted"),
            (SubnetOfferApproval::Revoked, "revoked"),
            (SubnetOfferApproval::Withdrawn, "withdrawn"),
        ]);
        check(&[
            (SubnetRouteBlockReason::LocalOverlap, "local_overlap"),
            (SubnetRouteBlockReason::RemoteOverlap, "remote_overlap"),
            (SubnetRouteBlockReason::SiteIdCollision, "site_id_collision"),
            (
                SubnetRouteBlockReason::Via6PrefixUnavailable,
                "via6_prefix_unavailable",
            ),
            (SubnetRouteBlockReason::PoolOverlap, "pool_overlap"),
            (
                SubnetRouteBlockReason::PhysicalPrecedenceUnavailable,
                "physical_precedence_unavailable",
            ),
            (SubnetRouteBlockReason::NotApproved, "not_approved"),
            (
                SubnetRouteBlockReason::ApprovalConflict,
                "approval_conflict",
            ),
            (
                SubnetRouteBlockReason::UnsupportedPlatform,
                "unsupported_platform",
            ),
            (SubnetRouteBlockReason::Disabled, "disabled"),
        ]);
    }
}

/// Runtime-only complement to VirtualNetworkStatusDto. Route preflights still
/// answer whether local acceptance can be saved, regardless of VPN consent.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VirtualNetworkRuntimeDto {
    pub running: bool,
    pub authorization_state: VpnAuthorizationState,
    pub routes: std::collections::BTreeMap<String, SubnetRouteInstallability>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpnAuthorizationState {
    #[default]
    NoRevocation,
    Revoked,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum SubnetRouteInstallability {
    NotAccepted,
    PolicyBlocked(SubnetRouteBlockReason),
    Disabled,
    Revoked,
    PoolConflict,
    MissingLocalIpv4,
    MissingLocalIpv6,
    TunNotReady,
    Installed,
}

//! Consumer-side logical routes. Acceptance here does not grant access;
//! providers must check the separate subnet ACL on the original IPv4 target.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use iroh_base::EndpointId;
pub use miocube_types::virtual_network::SubnetRouteBlockReason as RouteBlockReason;
use miocube_types::virtual_network::{SubnetOfferApproval, SubnetRoutePreflightDto};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::ip_pool::{
    Ipv4Cidr, Ipv6Cidr, PeerVirtualIpAssignment, VirtualNetworkPool, decode_via6,
    via6_prefix_for_site,
};
use crate::service_policy::ServiceLedger;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetApproval {
    #[serde(default)]
    pub backup_for_route_id: Option<String>,
    pub route_id: String,
    pub site_id: u32,
    pub priority: u16,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetOfferRecord {
    pub offer_id: Hash,
    pub provider: VerifyingKey,
    pub prefix: Ipv4Cidr,
    #[serde(default, alias = "requested_route_id")]
    pub site_label: Option<String>,
    #[serde(default)]
    pub backup_for_route_id: Option<String>,
    pub priority: u16,
    pub label: Option<String>,
    pub withdrawn: bool,
    pub approval: Option<SubnetApproval>,
    /// Conflicting active approvals make this offer ineligible for routing.
    #[serde(default)]
    pub conflicted: bool,
}

/// Project both fields to SubnetOfferDto; its approval_action intersects
/// frontier eligibility with the viewer's administrative authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OfferDecision {
    pub approval: SubnetOfferApproval,
    pub has_raw_approval: bool,
}

impl SubnetOfferRecord {
    /// Use the same verified ledger snapshot that produced this record.
    pub fn decision(&self, ledger: &ServiceLedger) -> OfferDecision {
        self.project_approval(
            ledger.has_active_raw_approval(self.offer_id),
            ledger
                .previously_approved_subnet_offers()
                .contains(&self.offer_id),
        )
    }

    fn project_approval(&self, raw: bool, previous: bool) -> OfferDecision {
        use SubnetOfferApproval::*;
        let approval = if self.withdrawn {
            Withdrawn
        } else if self.conflicted {
            Conflicted
        } else if self.approval.is_some() {
            Approved
        } else if previous && !raw {
            Revoked
        } else {
            Pending
        };
        OfferDecision {
            approval,
            has_raw_approval: raw,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalRouteAcceptance {
    pub enabled: bool,
    pub via6: bool,
    #[serde(default)]
    pub accepted_prefix: Option<Ipv4Cidr>,
    #[serde(default)]
    pub accepted_site_id: Option<u32>,
}

/// A saved choice belongs to the original route ID, prefix and site, even
/// while no approval is effective. Only Matching may drive installation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsentState {
    Disabled,
    Dormant(RouteMode),
    IdentityChanged(RouteMode),
    Matching(RouteMode),
}

impl LocalRouteAcceptance {
    pub fn state(&self, route: Option<&LogicalSubnetRoute>) -> ConsentState {
        if !self.enabled {
            return ConsentState::Disabled;
        }
        let mode = if self.via6 {
            RouteMode::Via6
        } else {
            RouteMode::BareIpv4
        };
        match route {
            None => ConsentState::Dormant(mode),
            Some(route) if self.accepts(route.prefix, route.site_id) => {
                ConsentState::Matching(mode)
            }
            Some(_) => ConsentState::IdentityChanged(mode),
        }
    }

    pub fn accepts(&self, prefix: Ipv4Cidr, site_id: u32) -> bool {
        self.enabled
            && self.accepted_prefix == Some(prefix)
            && self.accepted_site_id == Some(site_id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteMode {
    BareIpv4,
    Via6,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteStatus {
    NotAccepted,
    NoRemoteProvider,
    Blocked(RouteBlockReason),
    Installed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteProvider {
    pub offer_id: Hash,
    pub provider: VerifyingKey,
    pub priority: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogicalSubnetRoute {
    pub route_id: String,
    pub site_id: u32,
    pub prefix: Ipv4Cidr,
    pub mode: RouteMode,
    pub status: RouteStatus,
    pub bare_ipv4_preflight: SubnetRoutePreflightDto,
    pub via6_preflight: SubnetRoutePreflightDto,
    pub candidate_via6_prefix: Option<Ipv6Cidr>,
    /// Present only when this 4via6 route is installed.
    pub via6_prefix: Option<Ipv6Cidr>,
    /// For a consumer table, only approved remote providers (including offline ones).
    pub providers: Vec<RouteProvider>,
}

impl LogicalSubnetRoute {
    /// A ledger/policy install candidate. Local VIPs, an active TUN and
    /// successful route application are separate data-plane requirements.
    pub fn is_install_candidate(&self) -> bool {
        self.status == RouteStatus::Installed
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderBinding {
    pub route_id: String,
    pub site_id: u32,
    pub prefix: Ipv4Cidr,
    pub mode: RouteMode,
    pub offer_id: Hash,
    pub provider: VerifyingKey,
    // A pool change invalidates both bare and 4via6 flow state.
    pool: VirtualNetworkPool,
}

/// Connected, non-overlay, non-default physical prefixes from one host snapshot.
#[derive(Clone, Debug, Default)]
pub struct PhysicalPrefixes {
    pub ipv4: Vec<Ipv4Cidr>,
    pub ipv6: Vec<Ipv6Cidr>,
}

impl PhysicalPrefixes {
    pub fn overlaps_vip(&self, vip: IpAddr) -> bool {
        match vip {
            IpAddr::V4(ip) => self.ipv4.iter().any(|net| net.contains_ip(ip)),
            IpAddr::V6(ip) => self.ipv6.iter().any(|net| net.contains_ip(ip)),
        }
    }
}

fn record_physical_overlaps(
    candidate: &mut SubnetRoutePreflightDto,
    prefixes: impl Iterator<Item = impl ToString>,
) {
    let conflicts: BTreeSet<_> = prefixes.map(|prefix| prefix.to_string()).collect();
    if !conflicts.is_empty() {
        candidate.block(
            RouteBlockReason::LocalOverlap,
            conflicts.into_iter().collect(),
        );
    }
}

/// Build once per policy projection from resolved (collision-suppressed)
/// assignments. Offer positions refer only to that same ordered snapshot.
pub struct DestinationIndex {
    peers: BTreeMap<IpAddr, VerifyingKey>,
    endpoints: BTreeMap<VerifyingKey, EndpointId>,
    offers: BTreeMap<Hash, usize>,
}

impl DestinationIndex {
    pub fn new(
        assignments: &BTreeMap<VerifyingKey, PeerVirtualIpAssignment>,
        offers: &[SubnetOfferRecord],
    ) -> Self {
        let mut peers = BTreeMap::new();
        let mut endpoints = BTreeMap::new();
        for (&peer, vip) in assignments {
            if let Some(ip) = vip.ipv4 {
                peers.insert(IpAddr::V4(ip), peer);
            }
            if let Some(ip) = vip.ipv6 {
                peers.insert(IpAddr::V6(ip), peer);
            }
            if let Ok(id) = EndpointId::from_bytes(peer.as_bytes()) {
                endpoints.insert(peer, id);
            }
        }
        let offers = offers
            .iter()
            .enumerate()
            .map(|(i, offer)| (offer.offer_id, i))
            .collect();
        Self {
            peers,
            endpoints,
            offers,
        }
    }

    pub fn peer(&self, ip: IpAddr) -> Option<VerifyingKey> {
        self.peers.get(&ip).copied()
    }

    pub fn endpoint(&self, peer: VerifyingKey) -> Option<EndpointId> {
        self.endpoints.get(&peer).copied()
    }

    pub fn offer_position(&self, id: Hash) -> Option<usize> {
        self.offers.get(&id).copied()
    }
}

// CIDRs are either disjoint or nested. Drop contained physical networks
// after sorting, so a predecessor lookup answers point queries exactly.
fn disjoint_ranges(mut ranges: Vec<(u128, u128)>) -> BTreeMap<u128, u128> {
    ranges.sort_unstable_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
    let mut result = BTreeMap::new();
    for (start, end) in ranges {
        if result
            .last_key_value()
            .is_none_or(|(_, &last)| last < start)
        {
            result.insert(start, end);
        }
    }
    result
}

fn last_v4(prefix: Ipv4Cidr) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(prefix.addr()) | (prefix.host_count() - 1) as u32)
}

const INLINE_CONFLICTS: usize = 8;

#[derive(Default)]
struct Consents {
    by_prefix: BTreeMap<Ipv4Cidr, Vec<String>>,
    ids: BTreeSet<String>,
}

impl Consents {
    fn overlaps(&self, prefix: Ipv4Cidr) -> impl Iterator<Item = &Vec<String>> {
        let ancestors = (0..prefix.prefix_len()).filter_map(move |len| {
            self.by_prefix
                .get(&Ipv4Cidr::new(prefix.addr(), len).unwrap())
        });
        let end = Ipv4Cidr::new(last_v4(prefix), 32).unwrap();
        ancestors.chain(self.by_prefix.range(prefix..=end).map(|(_, ids)| ids))
    }
}

/// A byte-bounded JSON array of visible logical IDs. Continue after the
/// last returned ID on the same topology revision.
#[derive(Debug, Eq, PartialEq)]
pub struct ConflictPage {
    pub ids: Vec<String>,
    pub more: bool,
}

pub struct SubnetRoutingTable {
    pool: VirtualNetworkPool,
    routes: BTreeMap<String, LogicalSubnetRoute>,
    ready_offers: BTreeSet<Hash>,
    installed_v4: BTreeMap<Ipv4Addr, String>,
    installed_sites: BTreeMap<u32, String>,
    physical_v4: BTreeMap<u128, u128>,
    physical_v6: BTreeMap<u128, u128>,
    accepted_bare: BTreeSet<String>,
    counts: BTreeMap<String, (usize, usize)>,
    revision: u64,
}

impl SubnetRoutingTable {
    /// Topology without a local consumer (ledger and policy inspection only).
    /// Hosts must build their data-plane projection with `for_consumer`.
    pub fn from_ledger(
        ledger: &ServiceLedger,
        acceptance: &BTreeMap<String, LocalRouteAcceptance>,
        local_physical_subnets: &PhysicalPrefixes,
        ready_offers: &BTreeSet<Hash>,
        active_pool: &VirtualNetworkPool,
        guarantees_physical_precedence: bool,
    ) -> Self {
        Self::from_offers(
            &ledger.subnet_offers(),
            acceptance,
            local_physical_subnets,
            ready_offers,
            active_pool,
            guarantees_physical_precedence,
        )
    }

    /// Reuse the verified offer snapshot, before applying readiness or ACLs.
    pub fn for_consumer(
        local: VerifyingKey,
        offers: &[SubnetOfferRecord],
        acceptance: &BTreeMap<String, LocalRouteAcceptance>,
        local_physical_subnets: &PhysicalPrefixes,
        ready_offers: &BTreeSet<Hash>,
        active_pool: &VirtualNetworkPool,
        guarantees_physical_precedence: bool,
    ) -> Self {
        Self::build(
            Some(local),
            offers,
            acceptance,
            local_physical_subnets,
            ready_offers,
            active_pool,
            guarantees_physical_precedence,
        )
    }

    fn from_offers(
        offers: &[SubnetOfferRecord],
        acceptance: &BTreeMap<String, LocalRouteAcceptance>,
        local_physical_subnets: &PhysicalPrefixes,
        ready_offers: &BTreeSet<Hash>,
        active_pool: &VirtualNetworkPool,
        guarantees_physical_precedence: bool,
    ) -> Self {
        Self::build(
            None,
            offers,
            acceptance,
            local_physical_subnets,
            ready_offers,
            active_pool,
            guarantees_physical_precedence,
        )
    }

    fn build(
        local: Option<VerifyingKey>,
        offers: &[SubnetOfferRecord],
        acceptance: &BTreeMap<String, LocalRouteAcceptance>,
        local_physical_subnets: &PhysicalPrefixes,
        ready_offers: &BTreeSet<Hash>,
        active_pool: &VirtualNetworkPool,
        guarantees_physical_precedence: bool,
    ) -> Self {
        let mut routes = BTreeMap::new();
        for offer in offers
            .iter()
            .filter(|offer| !offer.withdrawn && !offer.conflicted)
        {
            let Some(approval) = &offer.approval else {
                continue;
            };
            let route =
                routes
                    .entry(approval.route_id.clone())
                    .or_insert_with(|| LogicalSubnetRoute {
                        route_id: approval.route_id.clone(),
                        site_id: approval.site_id,
                        prefix: offer.prefix,
                        mode: RouteMode::BareIpv4,
                        status: RouteStatus::NotAccepted,
                        bare_ipv4_preflight: SubnetRoutePreflightDto::Available,
                        via6_preflight: SubnetRoutePreflightDto::Available,
                        candidate_via6_prefix: (approval.site_id != 0
                            && active_pool.ipv6_ula.prefix_len() == 48
                            && active_pool.ipv6_ula.addr().octets()[0] == 0xfd)
                            .then(|| via6_prefix_for_site(active_pool, approval.site_id)),
                        via6_prefix: None,
                        providers: Vec::new(),
                    });
            if local != Some(offer.provider)
                && (route.site_id, route.prefix) == (approval.site_id, offer.prefix)
            {
                route.providers.push(RouteProvider {
                    offer_id: offer.offer_id,
                    provider: offer.provider,
                    priority: approval.priority,
                });
            }
        }
        let mut sites: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let mut accepted_bare = Consents::default();
        for route in routes.values() {
            sites
                .entry(route.site_id)
                .or_default()
                .push(route.route_id.clone());
            if !route.providers.is_empty()
                && acceptance.get(&route.route_id).is_some_and(|choice| {
                    !choice.via6 && choice.accepts(route.prefix, route.site_id)
                })
            {
                accepted_bare
                    .by_prefix
                    .entry(route.prefix)
                    .or_default()
                    .push(route.route_id.clone());
                accepted_bare.ids.insert(route.route_id.clone());
            }
        }
        let mut installed_v4 = BTreeMap::<Ipv4Addr, Ipv4Cidr>::new();
        let mut counts = BTreeMap::new();
        let mut prefix_counts = BTreeMap::new();
        // BTreeMap order is the deterministic tie-breaker for actual installation.
        for route in routes.values_mut() {
            route
                .providers
                .sort_by_key(|provider| (provider.priority, provider.offer_id));
            let choice = acceptance.get(&route.route_id).copied().unwrap_or_default();
            let consent = choice.state(Some(route));
            let bare = &mut route.bare_ipv4_preflight;
            let via6 = &mut route.via6_preflight;
            let site_routes = &sites[&route.site_id];
            if site_routes.len() > 1 {
                let others: Vec<_> = if site_routes.len() - 1 <= INLINE_CONFLICTS {
                    site_routes
                        .iter()
                        .filter(|id| **id != route.route_id)
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                bare.block(RouteBlockReason::SiteIdCollision, others.clone());
                via6.block(RouteBlockReason::SiteIdCollision, others);
            }
            if active_pool.ipv4.overlaps(&route.prefix) {
                bare.block(
                    RouteBlockReason::PoolOverlap,
                    vec![active_pool.ipv4.to_string()],
                );
            }
            if !guarantees_physical_precedence {
                bare.block(RouteBlockReason::PhysicalPrecedenceUnavailable, Vec::new());
            }
            let local_v4 = local_physical_subnets
                .ipv4
                .iter()
                .filter(|net| net.overlaps(&route.prefix));
            record_physical_overlaps(bare, local_v4);
            let total = *prefix_counts.entry(route.prefix).or_insert_with(|| {
                accepted_bare
                    .overlaps(route.prefix)
                    .map(Vec::len)
                    .sum::<usize>()
            });
            let conflicts = total - usize::from(accepted_bare.ids.contains(&route.route_id));
            counts.insert(route.route_id.clone(), (conflicts, site_routes.len() - 1));
            if conflicts != 0 {
                // A compact blocker still blocks. Do not present a partial list
                // as complete; large groups use conflict_count/conflict_page.
                let mut others = Vec::new();
                if conflicts <= INLINE_CONFLICTS {
                    others.extend(
                        accepted_bare
                            .overlaps(route.prefix)
                            .flatten()
                            .filter(|id| **id != route.route_id)
                            .cloned(),
                    );
                    others.sort_unstable();
                }
                bare.block(RouteBlockReason::RemoteOverlap, others);
            }
            if let Some(prefix) = route.candidate_via6_prefix {
                record_physical_overlaps(
                    via6,
                    local_physical_subnets
                        .ipv6
                        .iter()
                        .filter(|net| net.overlaps(&prefix)),
                );
            } else {
                via6.block(RouteBlockReason::Via6PrefixUnavailable, Vec::new());
            }

            if route.providers.is_empty() {
                route.status = RouteStatus::NoRemoteProvider;
                continue;
            }
            if site_routes.len() > 1 {
                route.status = RouteStatus::Blocked(RouteBlockReason::SiteIdCollision);
                continue;
            }
            let ConsentState::Matching(mode) = consent else {
                continue;
            };
            route.mode = mode;
            let candidate = if choice.via6 { via6 } else { bare };
            // Preflight warns about every other consent. Only an installed
            // predecessor wins a remote-overlap tie during reconciliation.
            if let Some(blocker) = candidate.blockers().iter().find(|blocker| {
                blocker.reason != RouteBlockReason::RemoteOverlap
                    || installed_v4
                        .range(..=last_v4(route.prefix))
                        .next_back()
                        .is_some_and(|(_, net)| net.overlaps(&route.prefix))
            }) {
                route.status = RouteStatus::Blocked(blocker.reason);
            } else {
                route.status = RouteStatus::Installed;
                if choice.via6 {
                    route.via6_prefix = route.candidate_via6_prefix;
                } else {
                    installed_v4.insert(route.prefix.addr(), route.prefix);
                }
            }
        }
        let mut installed_v4 = BTreeMap::new();
        let mut installed_sites = BTreeMap::new();
        for route in routes.values().filter(|route| route.is_install_candidate()) {
            match route.mode {
                RouteMode::BareIpv4 => {
                    installed_v4.insert(route.prefix.addr(), route.route_id.clone());
                }
                RouteMode::Via6 => {
                    installed_sites.insert(route.site_id, route.route_id.clone());
                }
            }
        }
        let physical_v4 = disjoint_ranges(
            local_physical_subnets
                .ipv4
                .iter()
                .map(|&net| {
                    (
                        u128::from(u32::from(net.addr())),
                        u128::from(u32::from(last_v4(net))),
                    )
                })
                .collect(),
        );
        let physical_v6 = disjoint_ranges(
            local_physical_subnets
                .ipv6
                .iter()
                .map(|net| {
                    let start = u128::from(net.addr());
                    let mask = u128::MAX
                        .checked_shr(u32::from(net.prefix_len()))
                        .unwrap_or(0);
                    (start, start | mask)
                })
                .collect(),
        );
        Self {
            pool: *active_pool,
            routes,
            ready_offers: ready_offers.clone(),
            installed_v4,
            installed_sites,
            physical_v4,
            physical_v6,
            accepted_bare: accepted_bare.ids,
            counts,
            revision: rand::random(),
        }
    }

    /// Availability changes do not invalidate structural bindings or pages.
    pub fn set_offer_ready(&mut self, offer: Hash, ready: bool) {
        if ready {
            self.ready_offers.insert(offer);
        } else {
            self.ready_offers.remove(&offer);
        }
    }

    pub fn overlaps_vip(&self, vip: IpAddr) -> bool {
        let (ranges, addr) = match vip {
            IpAddr::V4(ip) => (&self.physical_v4, u128::from(u32::from(ip))),
            IpAddr::V6(ip) => (&self.physical_v6, u128::from(ip)),
        };
        ranges
            .range(..=addr)
            .next_back()
            .is_some_and(|(_, &last)| addr <= last)
    }

    pub fn topology_revision(&self) -> u64 {
        self.revision
    }

    /// For callers authorized to see the whole topology. ID lists larger
    /// than eight are omitted from overview blockers, never from the index.
    pub fn conflict_count(&self, route_id: &str, reason: RouteBlockReason) -> Option<usize> {
        let &(overlaps, collisions) = self.counts.get(route_id)?;
        match reason {
            RouteBlockReason::RemoteOverlap => Some(overlaps),
            RouteBlockReason::SiteIdCollision => Some(collisions),
            _ => None,
        }
    }

    /// Budget covers the JSON array including punctuation, capped at 64 KiB.
    /// None means stale, unauthorized, unsupported, or unable to fit one ID.
    pub fn conflict_page(
        &self,
        revision: u64,
        route_id: &str,
        reason: RouteBlockReason,
        after: Option<&str>,
        budget: usize,
        visible: impl Fn(&str) -> bool,
    ) -> Option<ConflictPage> {
        use std::ops::Bound::{Excluded, Unbounded};
        if revision != self.revision || !visible(route_id) {
            return None;
        }
        self.conflict_count(route_id, reason)?;
        let route = self.route(route_id)?;
        let mut remaining = budget.min(65536).checked_sub(2)?;
        let mut ids = Vec::new();
        let start = after.map_or(Unbounded, Excluded);
        for (id, other) in self.routes.range::<str, _>((start, Unbounded)) {
            if id == route_id || !visible(id) {
                continue;
            }
            let conflict = match reason {
                RouteBlockReason::RemoteOverlap => {
                    self.accepted_bare.contains(id) && route.prefix.overlaps(&other.prefix)
                }
                RouteBlockReason::SiteIdCollision => route.site_id == other.site_id,
                _ => unreachable!(),
            };
            if conflict {
                // Signed route IDs are restricted to unescaped ASCII.
                let cost = id.len() + 2 + usize::from(!ids.is_empty());
                if cost > remaining {
                    return (!ids.is_empty()).then_some(ConflictPage { ids, more: true });
                }
                remaining -= cost;
                ids.push(id.clone());
            }
        }
        Some(ConflictPage { ids, more: false })
    }

    pub fn routes(&self) -> impl Iterator<Item = &LogicalSubnetRoute> {
        self.routes.values()
    }

    pub fn route(&self, route_id: &str) -> Option<&LogicalSubnetRoute> {
        self.routes.get(route_id)
    }

    fn installed(&self, route_id: &str) -> Option<&LogicalSubnetRoute> {
        self.route(route_id)
            .filter(|route| route.status == RouteStatus::Installed)
    }

    pub fn select_provider_for_new_flow(
        &self,
        route_id: &str,
        ready_offers: &BTreeSet<Hash>,
    ) -> Option<ProviderBinding> {
        let route = self.installed(route_id)?;
        let provider = route
            .providers
            .iter()
            .find(|p| ready_offers.contains(&p.offer_id))?;
        Some(ProviderBinding {
            route_id: route_id.to_owned(),
            site_id: route.site_id,
            prefix: route.prefix,
            mode: route.mode,
            offer_id: provider.offer_id,
            provider: provider.provider,
            pool: self.pool,
        })
    }

    pub fn bind_new_flow(&self, route_id: &str) -> Option<ProviderBinding> {
        self.select_provider_for_new_flow(route_id, &self.ready_offers)
    }

    /// Structural validity is independent of the current handle exchange.
    /// Only new flows may select a different provider.
    pub fn binding_is_valid(&self, binding: &ProviderBinding) -> bool {
        self.pool == binding.pool
            && self.installed(&binding.route_id).is_some_and(|route| {
                (route.site_id, route.prefix, route.mode)
                    == (binding.site_id, binding.prefix, binding.mode)
                    && route.providers.iter().any(|provider| {
                        provider.provider == binding.provider
                            && provider.offer_id == binding.offer_id
                    })
            })
    }

    /// Returns one route, so the caller cannot retry a broader prefix on deny.
    pub fn lookup_ipv4_destination(&self, dst: Ipv4Addr) -> Option<&LogicalSubnetRoute> {
        // Installed bare prefixes are pairwise disjoint by reconciliation.
        let (_, id) = self.installed_v4.range(..=dst).next_back()?;
        self.route(id)
            .filter(|route| route.prefix.contains_unicast_host(dst))
    }

    /// Return the original destination to use in the provider's subnet ACL.
    pub fn lookup_via6_destination(
        &self,
        dst: Ipv6Addr,
    ) -> Option<(&LogicalSubnetRoute, Ipv4Addr)> {
        let (site, ipv4) = decode_via6(&self.pool, dst)?;
        let route = self.route(self.installed_sites.get(&site)?)?;
        if !route.prefix.contains_unicast_host(ipv4) {
            return None;
        }
        Some((route, ipv4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        management_auth::NetworkAnchor,
        virtual_network::{
            acl_conntrack::{EffectiveSubnetAcl, SubnetRule, VirtualIpSelector, VnRuleEffect},
            ip_pool::encode_via6,
            packet::VnProto,
        },
    };
    use p2panda_core::SigningKey;

    fn pool() -> VirtualNetworkPool {
        VirtualNetworkPool::for_anchor(&NetworkAnchor {
            root: SigningKey::generate().verifying_key(),
            genesis: Hash::digest(b"subnet routing"),
        })
    }

    fn offer(route: &str, prefix: &str, site_id: u32, priority: u16) -> SubnetOfferRecord {
        let provider = SigningKey::generate().verifying_key();
        SubnetOfferRecord {
            offer_id: Hash::digest(provider.as_bytes()),
            provider,
            prefix: prefix.parse().unwrap(),
            site_label: Some(route.into()),
            backup_for_route_id: None,
            priority,
            label: None,
            withdrawn: false,
            conflicted: false,
            approval: Some(SubnetApproval {
                backup_for_route_id: None,
                route_id: route.into(),
                site_id,
                priority,
            }),
        }
    }

    fn accepted(offer: &SubnetOfferRecord, via6: bool) -> LocalRouteAcceptance {
        LocalRouteAcceptance {
            enabled: true,
            via6,
            accepted_prefix: Some(offer.prefix),
            accepted_site_id: Some(offer.approval.as_ref().unwrap().site_id),
        }
    }

    #[test]
    fn dense_conflicts_are_counted_once_and_paged_in_stable_visible_order() {
        let template = offer("route", "10.1.0.0/16", 1, 0);
        let mut choices = BTreeMap::new();
        let mut offers = Vec::new();
        for n in 1..=360 {
            let mut item = template.clone();
            let id = format!("{n:064}");
            item.offer_id = Hash::digest(id.as_bytes());
            let approval = item.approval.as_mut().unwrap();
            approval.site_id = n;
            approval.route_id = id.clone();
            choices.insert(id, accepted(&item, false));
            offers.push(item);
        }
        let mut table = SubnetRoutingTable::from_offers(
            &offers,
            &choices,
            &PhysicalPrefixes::default(),
            &BTreeSet::new(),
            &pool(),
            true,
        );
        let revision = table.topology_revision();
        let first = format!("{:064}", 1);
        let second = format!("{:064}", 2);
        let reason = RouteBlockReason::RemoteOverlap;
        assert_eq!(table.conflict_count(&first, reason), Some(359));
        assert_eq!(
            table.routes().filter(|r| r.is_install_candidate()).count(),
            1
        );
        for route in table.routes() {
            let blocker = &route.bare_ipv4_preflight.blockers()[0];
            assert_eq!(blocker.reason, reason);
            assert!(blocker.conflicts.is_empty());
        }
        assert!(
            table
                .conflict_page(revision ^ 1, &first, reason, None, 512, |_| true)
                .is_none()
        );
        assert!(
            table
                .conflict_page(revision, &first, reason, None, 67, |_| true)
                .is_none()
        );
        assert!(
            table
                .conflict_page(revision, &first, reason, None, 512, |_| false)
                .is_none()
        );
        let mut seen: Vec<String> = Vec::new();
        loop {
            let page = table
                .conflict_page(
                    revision,
                    &first,
                    reason,
                    seen.last().map(String::as_str),
                    512,
                    |id| id != second,
                )
                .unwrap();
            assert!(serde_json::to_vec(&page.ids).unwrap().len() <= 512);
            seen.extend(page.ids);
            if !page.more {
                break;
            }
        }
        assert!(seen.iter().eq(choices.keys().skip(2)));
        assert!(table.bind_new_flow(&first).is_none());
        table.set_offer_ready(offers[0].offer_id, true);
        let binding = table.bind_new_flow(&first).unwrap();
        table.set_offer_ready(offers[0].offer_id, false);
        assert!(table.binding_is_valid(&binding));
        assert!(table.bind_new_flow(&first).is_none());
        assert_eq!(revision, table.topology_revision());
    }

    #[test]
    fn indexed_addresses_preserve_partial_collisions_and_nested_physical_ranges() {
        let item = offer("office", "192.168.10.0/24", 51, 0);
        let peer = item.provider;
        let ip = "fd00::7".parse::<Ipv6Addr>().unwrap();
        let vip = PeerVirtualIpAssignment {
            peer,
            ipv4: None,
            ipv6: Some(ip),
            conflict_unresolved: true,
        };
        let index =
            DestinationIndex::new(&BTreeMap::from([(peer, vip)]), std::slice::from_ref(&item));
        assert_eq!(index.peer(ip.into()), Some(peer));
        assert_eq!(index.peer(Ipv4Addr::LOCALHOST.into()), None);
        assert_eq!(index.endpoint(peer).unwrap().as_bytes(), peer.as_bytes());
        assert_eq!(index.offer_position(item.offer_id), Some(0));
        let physical = PhysicalPrefixes {
            ipv4: vec![
                "10.1.0.0/16".parse().unwrap(),
                "10.0.0.0/8".parse().unwrap(),
            ],
            ipv6: vec!["fd00::/128".parse().unwrap(), "fd00::/48".parse().unwrap()],
        };
        let table = SubnetRoutingTable::from_offers(
            &[item],
            &BTreeMap::new(),
            &physical,
            &BTreeSet::new(),
            &pool(),
            true,
        );
        for addr in ["10.1.0.0", "10.2.0.1", "11.0.0.0", "fd00::7", "fd01::7"] {
            let addr = addr.parse().unwrap();
            assert_eq!(physical.overlaps_vip(addr), table.overlaps_vip(addr));
        }
    }

    #[test]
    fn each_gate_is_independent_and_roaming_blocks_only_bare_ipv4() {
        let pool = pool();
        let office = offer("office", "192.168.1.0/24", 51, 2);
        let unapproved = SubnetOfferRecord {
            approval: None,
            ..office.clone()
        };
        let withdrawn = SubnetOfferRecord {
            withdrawn: true,
            ..office.clone()
        };
        let network = PhysicalPrefixes::default();
        let online = BTreeSet::from([office.offer_id]);
        let dst = "192.168.1.14".parse().unwrap();
        let bare = BTreeMap::from([("office".into(), accepted(&office, false))]);
        let via6 = BTreeMap::from([("office".into(), accepted(&office, true))]);
        for bad in [unapproved, withdrawn] {
            let table =
                SubnetRoutingTable::from_offers(&[bad], &bare, &network, &online, &pool, true);
            assert!(table.lookup_ipv4_destination(dst).is_none());
        }
        let table = SubnetRoutingTable::from_offers(
            std::slice::from_ref(&office),
            &BTreeMap::new(),
            &network,
            &online,
            &pool,
            true,
        );
        assert_eq!(
            table.route("office").unwrap().status,
            RouteStatus::NotAccepted
        );
        let table = SubnetRoutingTable::from_offers(
            std::slice::from_ref(&office),
            &bare,
            &network,
            &online,
            &pool,
            true,
        );
        assert!(table.lookup_ipv4_destination(dst).is_some());
        for non_host in ["192.168.1.0", "192.168.1.255"] {
            assert!(
                table
                    .lookup_ipv4_destination(non_host.parse().unwrap())
                    .is_none()
            );
        }
        let installed = table.bind_new_flow("office").unwrap();
        // Host recomputes when a new physical interface/network appears.
        let network = PhysicalPrefixes {
            ipv4: vec!["192.168.1.128/25".parse().unwrap()],
            ..Default::default()
        };
        let table = SubnetRoutingTable::from_offers(
            std::slice::from_ref(&office),
            &bare,
            &network,
            &online,
            &pool,
            true,
        );
        assert_eq!(
            table.route("office").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::LocalOverlap)
        );
        assert!(table.lookup_ipv4_destination(dst).is_none());
        assert!(!table.binding_is_valid(&installed));
        let table =
            SubnetRoutingTable::from_offers(&[office], &via6, &network, &online, &pool, true);
        assert_eq!(
            table
                .lookup_via6_destination(encode_via6(&pool, 51, dst))
                .unwrap()
                .1,
            dst
        );
        assert!(
            table
                .lookup_via6_destination(encode_via6(&pool, 51, "192.168.2.14".parse().unwrap()))
                .is_none()
        );
    }

    #[test]
    fn overlapping_bare_routes_do_not_fall_back_on_deny_but_can_coexist_via6() {
        let pool = pool();
        let narrow = offer("alpha", "192.168.1.0/24", 3, 0);
        let broad = offer("bravo", "192.168.0.0/16", 4, 0);
        let online = BTreeSet::from([narrow.offer_id, broad.offer_id]);
        let offers = [broad.clone(), narrow];
        let bare = BTreeMap::from([
            ("alpha".into(), accepted(&offers[1], false)),
            ("bravo".into(), accepted(&offers[0], false)),
        ]);
        let table = SubnetRoutingTable::from_offers(
            &offers,
            &bare,
            &PhysicalPrefixes::default(),
            &online,
            &pool,
            true,
        );
        assert_eq!(
            table.route("bravo").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::RemoteOverlap)
        );
        let dst = "192.168.1.14".parse().unwrap();
        let narrow_acl = EffectiveSubnetAcl::default();
        let broad_acl = EffectiveSubnetAcl::new(vec![SubnetRule {
            provider: broad.provider,
            route_id: "bravo".into(),
            site_id: 4,
            approved_prefix: broad.prefix,
            peer: broad.provider,
            sub_prefix: None,
            selector: VirtualIpSelector::default(),
            effect: VnRuleEffect::Allow,
        }]);
        assert!(broad_acl.is_allowed(dst, VnProto::Tcp, Some(443)));
        let selected = table.lookup_ipv4_destination(dst).unwrap();
        assert_eq!(selected.route_id, "alpha");
        assert!(!narrow_acl.is_allowed(dst, VnProto::Tcp, Some(443)));
        // There is no wider installed route to retry even outside alpha.
        assert!(
            table
                .lookup_ipv4_destination("192.168.2.14".parse().unwrap())
                .is_none()
        );
        let via6 = BTreeMap::from([
            ("alpha".into(), accepted(&offers[1], true)),
            ("bravo".into(), accepted(&offers[0], true)),
        ]);
        let table = SubnetRoutingTable::from_offers(
            &offers,
            &via6,
            &PhysicalPrefixes::default(),
            &online,
            &pool,
            true,
        );
        for (site, route_id) in [(3, "alpha"), (4, "bravo")] {
            let (route, original) = table
                .lookup_via6_destination(encode_via6(&pool, site, dst))
                .unwrap();
            assert_eq!(route.route_id, route_id);
            assert_eq!(original, dst);
            assert_eq!(route.via6_prefix.unwrap().prefix_len(), 96);
        }
        assert!(
            !table
                .route("alpha")
                .unwrap()
                .via6_prefix
                .unwrap()
                .overlaps(&table.route("bravo").unwrap().via6_prefix.unwrap())
        );
    }

    #[test]
    fn preflights_include_accepted_bare_routes_even_when_not_installed() {
        let pool = pool();
        let office = offer("office", "192.168.10.0/24", 51, 0);
        let branch = offer("branch", "192.168.0.0/16", 52, 0);
        let pool_offer = offer("pool", "100.64.1.0/24", 53, 0);
        let physical = PhysicalPrefixes {
            ipv4: vec!["192.168.9.0/24".parse().unwrap()],
            ..Default::default()
        };
        let offers = [office, branch, pool_offer];
        let choices = BTreeMap::from([("branch".into(), accepted(&offers[1], false))]);
        let table = SubnetRoutingTable::from_offers(
            &offers,
            &choices,
            &physical,
            &BTreeSet::new(),
            &pool,
            true,
        );
        let office = table.route("office").unwrap();
        assert_eq!(office.status, RouteStatus::NotAccepted);
        assert_eq!(
            table.route("branch").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::LocalOverlap)
        );
        for (id, reason, conflicts) in [
            ("office", RouteBlockReason::RemoteOverlap, vec!["branch"]),
            (
                "branch",
                RouteBlockReason::LocalOverlap,
                vec!["192.168.9.0/24"],
            ),
            ("pool", RouteBlockReason::PoolOverlap, vec!["100.64.0.0/10"]),
        ] {
            let route = table.route(id).unwrap();
            let blockers = route.bare_ipv4_preflight.blockers();
            assert_eq!(blockers.len(), 1);
            assert_eq!(blockers[0].reason, reason);
            assert_eq!(blockers[0].conflicts, conflicts);
            assert!(route.via6_preflight.is_available());
        }

        // A 4via6 consent or consent for an old site does not reserve bare IPv4.
        for choice in [
            accepted(&offers[1], true),
            LocalRouteAcceptance {
                accepted_site_id: Some(999),
                ..accepted(&offers[1], false)
            },
        ] {
            let choices = BTreeMap::from([("branch".into(), choice)]);
            let table = SubnetRoutingTable::from_offers(
                &offers,
                &choices,
                &physical,
                &BTreeSet::new(),
                &pool,
                true,
            );
            assert!(
                table
                    .route("office")
                    .unwrap()
                    .bare_ipv4_preflight
                    .is_available()
            );
        }
    }

    #[test]
    fn physical_ipv6_blocks_only_the_overlapping_site_candidate_before_acceptance() {
        let pool = pool();
        let site = via6_prefix_for_site(&pool, 51);
        let physical = PhysicalPrefixes {
            ipv6: vec![site],
            ..Default::default()
        };
        let offers = [
            offer("office", "192.168.10.0/24", 51, 0),
            offer("branch", "192.168.10.0/24", 52, 0),
        ];
        let table = SubnetRoutingTable::from_offers(
            &offers,
            &BTreeMap::new(),
            &physical,
            &BTreeSet::new(),
            &pool,
            true,
        );
        let office = table.route("office").unwrap();
        assert_eq!(office.status, RouteStatus::NotAccepted);
        assert!(office.bare_ipv4_preflight.is_available());
        assert_eq!(
            office.via6_preflight.blockers()[0].reason,
            RouteBlockReason::LocalOverlap
        );
        assert_eq!(
            office.via6_preflight.blockers()[0].conflicts,
            [site.to_string()]
        );
        assert!(table.route("branch").unwrap().via6_preflight.is_available());
    }

    #[test]
    fn via6_requires_a_usable_ula_and_site() {
        let pool = pool();
        for (site, pool) in [
            (0, pool),
            (
                1,
                VirtualNetworkPool {
                    ipv6_ula: "2001:db8::/48".parse().unwrap(),
                    ..pool
                },
            ),
        ] {
            let offers = [offer("office", "192.168.10.0/24", site, 0)];
            let choices = BTreeMap::from([("office".into(), accepted(&offers[0], true))]);
            let table = SubnetRoutingTable::from_offers(
                &offers,
                &choices,
                &PhysicalPrefixes::default(),
                &BTreeSet::new(),
                &pool,
                true,
            );
            let route = table.route("office").unwrap();
            assert!(route.candidate_via6_prefix.is_none());
            assert!(route.bare_ipv4_preflight.is_available());
            assert_eq!(
                route.via6_preflight.blockers()[0].reason,
                RouteBlockReason::Via6PrefixUnavailable
            );
            assert_eq!(
                route.status,
                RouteStatus::Blocked(RouteBlockReason::Via6PrefixUnavailable)
            );
        }
    }

    #[test]
    fn provider_failover_does_not_move_a_bound_flow() {
        let pool = pool();
        let backup = offer("site", "10.1.2.0/24", 12, 15);
        let main = offer("site", "10.1.2.0/24", 12, 10);
        let offers = [backup.clone(), main.clone()];
        let both = BTreeSet::from([main.offer_id, backup.offer_id]);
        let only_backup = BTreeSet::from([backup.offer_id]);
        let accept = BTreeMap::from([("site".into(), accepted(&main, false))]);
        let table = SubnetRoutingTable::from_offers(
            &offers,
            &accept,
            &PhysicalPrefixes::default(),
            &both,
            &pool,
            true,
        );
        let primary_flow = table.bind_new_flow("site").unwrap();
        assert_eq!(primary_flow.provider, main.provider);
        let backup_flow = table
            .select_provider_for_new_flow("site", &only_backup)
            .unwrap();
        assert_eq!(backup_flow.provider, backup.provider);
        // Removing the primary from new-flow selection does not revoke it.
        assert!(table.binding_is_valid(&primary_flow));
        assert!(table.binding_is_valid(&backup_flow)); // main back online; no preemption
        assert_eq!(table.bind_new_flow("site").unwrap(), primary_flow);
        let revoked = SubnetOfferRecord {
            approval: None,
            ..main
        };
        let next = SubnetRoutingTable::from_offers(
            &[revoked, backup],
            &accept,
            &PhysicalPrefixes::default(),
            &both,
            &pool,
            true,
        );
        assert!(!next.binding_is_valid(&primary_flow));
        assert!(next.binding_is_valid(&backup_flow));
        assert_eq!(next.bind_new_flow("site").unwrap(), backup_flow);
    }

    #[test]
    fn local_offer_cannot_keep_a_consumer_route_or_select_itself() {
        let local = offer("office", "10.1.2.0/24", 12, 0);
        let remote = offer("office", "10.1.2.0/24", 12, 1);
        let pool = pool();
        let choice = accepted(&local, true);
        let build = |offers: &[SubnetOfferRecord]| {
            SubnetRoutingTable::for_consumer(
                local.provider,
                offers,
                &BTreeMap::from([("office".into(), choice)]),
                &PhysicalPrefixes::default(),
                &BTreeSet::from([local.offer_id]),
                &pool,
                true,
            )
        };
        let both = [local.clone(), remote.clone()];
        let mut table = build(&both);
        let dst = encode_via6(&pool, 12, "10.1.2.7".parse().unwrap());
        assert!(table.lookup_via6_destination(dst).is_some());
        assert!(table.bind_new_flow("office").is_none());
        table.set_offer_ready(remote.offer_id, true);
        let binding = table.bind_new_flow("office").unwrap();
        assert_eq!(binding.provider, remote.provider);
        let alone = build(&both[..1]);
        assert_eq!(
            alone.route("office").unwrap().status,
            RouteStatus::NoRemoteProvider
        );
        assert!(alone.lookup_via6_destination(dst).is_none());
        assert!(!alone.binding_is_valid(&binding));
        assert_eq!(
            choice.state(build(&[]).route("office")),
            ConsentState::Dormant(RouteMode::Via6)
        );
        let changed = build(&[offer("office", "10.1.3.0/24", 12, 1)]);
        assert_eq!(
            choice.state(changed.route("office")),
            ConsentState::IdentityChanged(RouteMode::Via6)
        );
        assert!(build(&both).lookup_via6_destination(dst).is_some());
    }

    #[test]
    fn conflict_retains_the_raw_revocation_fact() {
        let mut item = offer("office", "10.1.2.0/24", 12, 0);
        item.approval = None;
        item.conflicted = true;
        let conflict = item.project_approval(true, true);
        assert_eq!(conflict.approval, SubnetOfferApproval::Conflicted);
        assert!(conflict.has_raw_approval);
        item.conflicted = false;
        assert_eq!(
            item.project_approval(false, true).approval,
            SubnetOfferApproval::Revoked
        );
        item.withdrawn = true;
        assert_eq!(
            item.project_approval(true, true).approval,
            SubnetOfferApproval::Withdrawn
        );
    }

    #[test]
    fn legacy_consent_and_changed_route_identity_do_not_install() {
        let pool = pool();
        let initial = offer("site", "10.1.2.0/24", 12, 10);
        let different_prefix = offer("site", "10.1.3.0/24", 12, 10);
        let different_site = offer("site", "10.1.2.0/24", 13, 10);
        let legacy = serde_json::from_str(r#"{"enabled":true,"via6":true}"#).unwrap();
        let choice = accepted(&initial, true);
        for (offer, consent) in [
            (initial, legacy),
            (different_prefix, choice),
            (different_site, choice),
        ] {
            let table = SubnetRoutingTable::from_offers(
                &[offer],
                &BTreeMap::from([("site".into(), consent)]),
                &PhysicalPrefixes::default(),
                &BTreeSet::new(),
                &pool,
                true,
            );
            assert_eq!(
                table.route("site").unwrap().status,
                RouteStatus::NotAccepted
            );
        }
    }

    #[test]
    fn pool_and_platform_block_only_bare_ipv4_and_sites_cannot_alias() {
        let pool = pool();
        let overlapping = offer("overlay", "100.64.1.0/24", 12, 10);
        let office = offer("office", "192.168.10.0/24", 13, 10);
        let offers = [overlapping.clone(), office.clone()];
        let choices = |via6| {
            BTreeMap::from([
                ("overlay".into(), accepted(&overlapping, via6)),
                ("office".into(), accepted(&office, via6)),
            ])
        };
        let online = BTreeSet::from([overlapping.offer_id, office.offer_id]);
        let bare = SubnetRoutingTable::from_offers(
            &offers,
            &choices(false),
            &PhysicalPrefixes::default(),
            &online,
            &pool,
            false,
        );
        assert_eq!(
            bare.route("overlay").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::PoolOverlap)
        );
        assert_eq!(
            bare.route("office").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::PhysicalPrecedenceUnavailable)
        );
        let office_bare = &bare.route("office").unwrap().bare_ipv4_preflight;
        assert_eq!(
            office_bare.blockers()[0].reason,
            RouteBlockReason::PhysicalPrecedenceUnavailable
        );
        assert!(bare.route("office").unwrap().via6_preflight.is_available());
        let physical = PhysicalPrefixes {
            ipv6: vec![via6_prefix_for_site(&pool, 12)],
            ..Default::default()
        };
        let blocked = SubnetRoutingTable::from_offers(
            &offers,
            &choices(true),
            &physical,
            &online,
            &pool,
            false,
        );
        assert_eq!(
            blocked.route("overlay").unwrap().status,
            RouteStatus::Blocked(RouteBlockReason::LocalOverlap)
        );
        assert!(physical.overlaps_vip(encode_via6(&pool, 12, Ipv4Addr::LOCALHOST).into()));
        let via6 = SubnetRoutingTable::from_offers(
            &offers,
            &choices(true),
            &PhysicalPrefixes::default(),
            &online,
            &pool,
            false,
        );
        assert!(
            via6.routes()
                .all(|route| route.status == RouteStatus::Installed)
        );
        assert!(
            via6.lookup_via6_destination(encode_via6(&pool, 12, "100.64.1.3".parse().unwrap()))
                .is_some()
        );

        let collision = offer("collision", "192.168.2.0/24", 12, 10);
        let table = SubnetRoutingTable::from_offers(
            &[overlapping.clone(), collision],
            &choices(true),
            &PhysicalPrefixes::default(),
            &online,
            &pool,
            true,
        );
        for (id, other) in [("collision", "overlay"), ("overlay", "collision")] {
            let route = table.route(id).unwrap();
            for candidate in [&route.bare_ipv4_preflight, &route.via6_preflight] {
                assert_eq!(
                    candidate.blockers()[0].reason,
                    RouteBlockReason::SiteIdCollision
                );
                assert_eq!(candidate.blockers()[0].conflicts, [other]);
                assert!(
                    !candidate
                        .blockers()
                        .iter()
                        .any(|b| b.reason == RouteBlockReason::RemoteOverlap)
                );
            }
        }
        assert_eq!(table.routes().count(), 2);
        assert!(
            table.routes().all(
                |route| route.status == RouteStatus::Blocked(RouteBlockReason::SiteIdCollision)
            )
        );
    }
}

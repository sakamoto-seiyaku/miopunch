//! Protected, bounded direct UDP candidates before any punching recommendation.
use crate::connection_coordinator::ControlFailure;
use crate::{
    admission_gate::AdmissionGate,
    control_session::ControlSession, nat_selector::LearningScope,
};
use iroh::endpoint::{
    ControlExchange, ControlMessageFormat, LocalTransportAddr, ObservationValidity, PathId,
    ReadToEndError, UdpCandidatePath, UdpObservation,
};
use n0_watcher::Watcher as _;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::time::Instant;

const LIMIT: usize = 16 * 1024;
const MAX_ADDRESSES: usize = 64;
const CANDIDATE_WINDOW: Duration = Duration::from_secs(2);
const CROSS_SUBNET_LAN_WAIT: Duration = Duration::from_millis(500);
const PATH_RETRY: Duration = Duration::from_millis(50);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Frame {
    Hello {
        network: [u8; 32],
        generation: u64,
    },
    Offer {
        nonce: [u8; 16],
        addresses: Vec<SocketAddr>,
    },
    Ready {
        nonce: [u8; 16],
    },
    Result {
        nonce: [u8; 16],
        available: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more_candidates: bool,
    },
}

async fn send(exchange: &ControlExchange, frame: Frame) -> io::Result<()> {
    let bytes = serde_json::to_vec(&frame).map_err(io::Error::other)?;
    exchange
        .send_message(
            ControlMessageFormat::EndTerminated { maximum: LIMIT },
            &bytes,
        )
        .await
}
async fn receive(exchange: &ControlExchange) -> io::Result<Frame> {
    let bytes = exchange
        .recv_message(ControlMessageFormat::EndTerminated { maximum: LIMIT })
        .await
        .map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData
                || matches!(
                    error.get_ref().and_then(|source| source.downcast_ref()),
                    Some(ReadToEndError::TooLong)
                )
            {
                ControlFailure::InvalidControl.into_io()
            } else {
                error
            }
        })?;
    serde_json::from_slice(&bytes).map_err(|_| ControlFailure::InvalidControl.into_io())
}

async fn receive_result(exchange: &ControlExchange, nonce: [u8; 16]) -> io::Result<(bool, bool)> {
    match receive(exchange).await? {
        Frame::Result {
            nonce: result,
            available,
            more_candidates,
        } if result == nonce => Ok((available, more_candidates)),
        _ => Err(ControlFailure::InvalidControl.into_io()),
    }
}

#[cfg(test)]
fn validate(addresses: &[SocketAddr]) -> io::Result<()> {
    validate_for(addresses, false)
}

fn validate_for(addresses: &[SocketAddr], allow_loopback: bool) -> io::Result<()> {
    if addresses.len() > MAX_ADDRESSES
        || addresses
            .iter()
            .any(|address| !valid_for(*address, allow_loopback))
    {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    Ok(())
}

#[cfg(test)]
fn valid(address: SocketAddr) -> bool {
    valid_for(address, false)
}

fn valid_for(address: SocketAddr, allow_loopback: bool) -> bool {
    address.port() != 0
        && (iroh::address_scope::is_advertisable_ip(address.ip())
            || (allow_loopback && address.ip().is_loopback()))
}

fn is_loopback_only_endpoint(control: &ControlSession) -> bool {
    let addr = control.endpoint().addr();
    let mut addrs = addr.ip_addrs();
    let Some(first) = addrs.next() else {
        return false;
    };
    first.ip().is_loopback() && addrs.all(|address| address.ip().is_loopback())
}

/// Post-connect quality tier of an already-open IP path.
///
/// Decoupled from the 5-tier first-dial bucket order (`BUCKET_*`): cross-subnet
/// routed LAN dials after `Public` on first-dial (so internet peers stay fast),
/// yet a validated `PrivateLan` path (same-subnet or cross-subnet) strictly
/// outranks `Public`, `HairpinPublic`, `Overlay`, and `NonDefaultVirtualBridge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ActivePathQuality {
    PrivateLan = 0,
    Public = 1,
    HairpinPublic = 2,
    Overlay = 3,
    NonDefaultVirtualBridge = 4,
}

/// Returns whether a candidate or bucket of `target` quality should still be
/// probed while an active path of `current` quality is open.
///
/// Matches `docs/specs/network/paths.md` and `member_udp.rs`: `HairpinPublic`
/// (WAN NAT hairpin) must keep `Overlay` candidates eligible alongside
/// `PrivateLan` and non-hairpin `Public` upgrades.
fn target_merits_probe_over(current: ActivePathQuality, target: ActivePathQuality) -> bool {
    match current {
        ActivePathQuality::PrivateLan => false,
        ActivePathQuality::HairpinPublic => {
            target < current || target == ActivePathQuality::Overlay
        }
        _ => target < current,
    }
}

fn bucket_target_quality(group: usize) -> Option<ActivePathQuality> {
    match group {
        BUCKET_SAME_SUBNET_LAN | BUCKET_CROSS_SUBNET_LAN => Some(ActivePathQuality::PrivateLan),
        BUCKET_PUBLIC => Some(ActivePathQuality::Public),
        BUCKET_OVERLAY => Some(ActivePathQuality::Overlay),
        BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE => Some(ActivePathQuality::NonDefaultVirtualBridge),
        _ => None,
    }
}

fn candidate_target_quality(
    addr: SocketAddr,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
    allow_loopback: bool,
) -> Option<ActivePathQuality> {
    let bucket = classify_candidate_bucket_for(addr, Some(interfaces), &[], allow_loopback)?;
    match bucket {
        BUCKET_SAME_SUBNET_LAN | BUCKET_CROSS_SUBNET_LAN => Some(ActivePathQuality::PrivateLan),
        BUCKET_PUBLIC => {
            let ip = addr.ip().to_canonical();
            if local_reflexive_ips
                .iter()
                .any(|&refl| refl.to_canonical() == ip)
            {
                Some(ActivePathQuality::HairpinPublic)
            } else {
                Some(ActivePathQuality::Public)
            }
        }
        BUCKET_OVERLAY => Some(ActivePathQuality::Overlay),
        BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE => Some(ActivePathQuality::NonDefaultVirtualBridge),
        _ => None,
    }
}

fn path_local_ip(local: &LocalTransportAddr) -> Option<IpAddr> {
    match local {
        LocalTransportAddr::Ip(ip) => *ip,
        _ => None,
    }
}

fn local_reflexive_ips(control: &ControlSession) -> Vec<IpAddr> {
    match control.endpoint().udp_observation().get() {
        UdpObservation::Fresh {
            addresses,
            validity,
            ..
        } if validity.is_current() => addresses
            .into_iter()
            .map(|addr| addr.ip().to_canonical())
            .collect(),
        _ => Vec::new(),
    }
}

fn is_only_non_default_virtual_bridge_ip(
    ip: IpAddr,
    interfaces: &iroh::address_scope::InterfaceState,
) -> bool {
    let ip = ip.to_canonical();
    let mut matched_physical = false;
    let mut matched_non_default_bridge = false;
    for iface in interfaces.interfaces.values().filter(|iface| {
        iface.is_up()
            && !iface.is_tunnel()
            && !iroh::address_scope::is_excluded_virtual_interface(iface)
    }) {
        let is_non_default_bridge =
            iface.is_virtual_bridge() && !interfaces.is_default_route_interface(iface);
        for net in iface.addrs() {
            if net.addr().to_canonical() == ip || ip_net_contains(&net, ip) {
                if is_non_default_bridge {
                    matched_non_default_bridge = true;
                } else {
                    matched_physical = true;
                }
            }
        }
    }
    matched_non_default_bridge && !matched_physical
}

fn classify_active_ip_path_quality(
    remote: SocketAddr,
    local_ip: Option<IpAddr>,
    pinned_interface_index: Option<u32>,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
    allow_loopback: bool,
) -> Option<ActivePathQuality> {
    use iroh::address_scope::AddressScope;

    if !valid_for(remote, allow_loopback) {
        return None;
    }
    let ip = remote.ip().to_canonical();
    if allow_loopback && ip.is_loopback() {
        return Some(ActivePathQuality::PrivateLan);
    }
    let scope = interfaces.classify_routed_path_scope(local_ip, pinned_interface_index, ip)?;
    match scope {
        AddressScope::Public => {
            if local_reflexive_ips
                .iter()
                .any(|&refl| refl.to_canonical() == ip)
            {
                Some(ActivePathQuality::HairpinPublic)
            } else {
                Some(ActivePathQuality::Public)
            }
        }
        AddressScope::Overlay => Some(ActivePathQuality::Overlay),
        AddressScope::PrivateLan => {
            if is_only_non_default_virtual_bridge_ip(ip, interfaces) {
                Some(ActivePathQuality::NonDefaultVirtualBridge)
            } else {
                Some(ActivePathQuality::PrivateLan)
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct CandidateProgress {
    advertised: CandidateCursor,
    received: CandidateCursor,
    last_offer: Option<ReceivedCandidates>,
    /// Set by the current negotiated active attempt on this original.
    pub(crate) active_enhanced_only: Option<bool>,
}

#[derive(Debug)]
struct ReceivedCandidates {
    generation: ObservationValidity,
    offered: BTreeSet<SocketAddr>,
    tried: BTreeSet<SocketAddr>,
}

impl CandidateProgress {
    fn observe_offer(&mut self, generation: ObservationValidity, offered: BTreeSet<SocketAddr>) {
        if self
            .last_offer
            .as_ref()
            .is_none_or(|current| current.generation != generation || current.offered != offered)
        {
            self.last_offer = Some(ReceivedCandidates {
                generation,
                offered,
                tried: BTreeSet::new(),
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn tried_addresses(&self) -> usize {
        self.last_offer
            .as_ref()
            .map_or(0, |offer| offer.tried.len())
    }
}

const BUCKET_SAME_SUBNET_LAN: usize = 0;
const BUCKET_PUBLIC: usize = 1;
const BUCKET_CROSS_SUBNET_LAN: usize = 2;
const BUCKET_OVERLAY: usize = 3;
const BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE: usize = 4;
const BUCKET_COUNT: usize = 5;

fn ip_net_contains(net: &netwatch::interfaces::IpNet, ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    match (net, ip) {
        (netwatch::interfaces::IpNet::V4(v4_net), IpAddr::V4(v4)) => {
            v4_net.prefix_len() > 0 && v4_net.contains(&v4)
        }
        (netwatch::interfaces::IpNet::V6 { net: v6_net, .. }, IpAddr::V6(v6)) => {
            v6_net.prefix_len() > 0 && v6_net.contains(&v6)
        }
        _ => false,
    }
}

fn classify_off_subnet_private_bucket(
    routed_scope: Option<iroh::address_scope::AddressScope>,
    has_physical_bypass: bool,
    has_same_family_non_tunnel: bool,
) -> Option<usize> {
    use iroh::address_scope::AddressScope;

    match routed_scope {
        None => None,
        Some(AddressScope::Overlay) => {
            if has_physical_bypass {
                Some(BUCKET_CROSS_SUBNET_LAN)
            } else {
                Some(BUCKET_OVERLAY)
            }
        }
        Some(AddressScope::PrivateLan | AddressScope::Public) => {
            if has_same_family_non_tunnel {
                Some(BUCKET_CROSS_SUBNET_LAN)
            } else {
                Some(BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE)
            }
        }
    }
}

/// Classify a candidate address into the 5-tier first-dial probing buckets:
/// `0 = Same-subnet PrivateLan (physical, default-route bridge, or peer-same-subnet bridge)`,
/// `1 = Public`,
/// `2 = Cross-subnet PrivateLan (routed LAN or tunnel-hijacked private with physical bypass)`,
/// `3 = Overlay (tunnel / CGNAT / tunnel-routed private without physical bypass)`,
/// `4 = Non-default virtual bridge / residual unroutable private`.
/// Returns `None` for any non-advertisable / forbidden address (discarded).
#[cfg(test)]
fn classify_candidate_bucket(
    addr: SocketAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    peer_ips: &[IpAddr],
) -> Option<usize> {
    classify_candidate_bucket_for(addr, interfaces, peer_ips, false)
}

fn classify_candidate_bucket_for(
    addr: SocketAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    peer_ips: &[IpAddr],
    allow_loopback: bool,
) -> Option<usize> {
    use iroh::address_scope::AddressScope;

    let ip = addr.ip().to_canonical();
    let canonical_addr = SocketAddr::new(ip, addr.port().max(1));
    if allow_loopback && ip.is_loopback() {
        return Some(BUCKET_SAME_SUBNET_LAN);
    }
    if !iroh::address_scope::is_advertisable_ip(ip) {
        return None;
    }
    let Some(state) = interfaces else {
        return match iroh::address_scope::classify_ip_scope(ip)? {
            AddressScope::PrivateLan => Some(BUCKET_SAME_SUBNET_LAN),
            AddressScope::Public => Some(BUCKET_PUBLIC),
            AddressScope::Overlay => Some(BUCKET_OVERLAY),
        };
    };

    let is_local_iface_ip = state
        .interfaces
        .values()
        .filter(|iface| iface.is_up())
        .any(|iface| iface.addrs().any(|net| net.addr().to_canonical() == ip));
    let scope = if is_local_iface_ip {
        state.classify_local_ip_scope(ip)
    } else {
        state.classify_remote_ip_scope(ip)
    }?;

    match scope {
        AddressScope::Public => Some(BUCKET_PUBLIC),
        AddressScope::Overlay => Some(BUCKET_OVERLAY),
        AddressScope::PrivateLan => {
            let mut matched_physical = false;
            let mut matched_bridge = false;
            let mut bridge_matches_peer_subnet = false;
            let mut has_same_family_non_tunnel = false;
            for iface in state.interfaces.values().filter(|iface| {
                iface.is_up()
                    && !iface.is_tunnel()
                    && !iroh::address_scope::is_excluded_virtual_interface(iface)
            }) {
                let is_non_default_bridge =
                    iface.is_virtual_bridge() && !state.is_default_route_interface(iface);
                for net in iface.addrs() {
                    let net_ip = net.addr().to_canonical();
                    if !is_non_default_bridge
                        && net_ip.is_ipv4() == ip.is_ipv4()
                        && iroh::address_scope::is_advertisable_ip(net_ip)
                    {
                        has_same_family_non_tunnel = true;
                    }
                    if net_ip == ip || ip_net_contains(&net, ip) {
                        if is_non_default_bridge {
                            matched_bridge = true;
                            if peer_ips.iter().any(|peer| ip_net_contains(&net, *peer)) {
                                bridge_matches_peer_subnet = true;
                            }
                        } else {
                            matched_physical = true;
                        }
                    }
                }
            }
            if matched_physical || bridge_matches_peer_subnet {
                return Some(BUCKET_SAME_SUBNET_LAN);
            }
            if matched_bridge {
                return Some(BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE);
            }
            let routed_scope = state.classify_routed_path_scope(None, None, ip);
            let has_physical_bypass = routed_scope == Some(AddressScope::Overlay)
                && state
                    .physical_bypass_for_tunnel_routed_private(canonical_addr)
                    .is_some();
            classify_off_subnet_private_bucket(
                routed_scope,
                has_physical_bypass,
                has_same_family_non_tunnel,
            )
        }
    }
}

fn candidate_sort_key(
    addr: SocketAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    peer_ips: &[IpAddr],
) -> (u8, u8, u8, SocketAddr) {
    if peer_ips.is_empty() {
        return iroh::address_scope::socket_addr_scope_rank(addr, interfaces, None);
    }
    peer_ips
        .iter()
        .map(|&peer| iroh::address_scope::socket_addr_scope_rank(addr, interfaces, Some(peer)))
        .min()
        .unwrap_or_else(|| iroh::address_scope::socket_addr_scope_rank(addr, interfaces, None))
}

#[derive(Debug, Default)]
struct CandidateCursor {
    offsets: [usize; BUCKET_COUNT],
}

impl CandidateCursor {
    #[cfg(test)]
    fn next_round(
        &mut self,
        addresses: Vec<SocketAddr>,
        interfaces: Option<&iroh::address_scope::InterfaceState>,
        peer_ips: &[IpAddr],
    ) -> impl Iterator<Item = (usize, SocketAddr)> + use<> {
        self.next_round_for(addresses, interfaces, peer_ips, false)
    }

    fn next_round_for(
        &mut self,
        addresses: Vec<SocketAddr>,
        interfaces: Option<&iroh::address_scope::InterfaceState>,
        peer_ips: &[IpAddr],
        allow_loopback: bool,
    ) -> impl Iterator<Item = (usize, SocketAddr)> + use<> {
        let mut groups: [Vec<SocketAddr>; BUCKET_COUNT] = Default::default();
        for address in addresses.into_iter().collect::<BTreeSet<_>>() {
            if !valid_for(address, allow_loopback) {
                continue;
            }
            let Some(bucket) =
                classify_candidate_bucket_for(address, interfaces, peer_ips, allow_loopback)
            else {
                continue;
            };
            groups[bucket].push(address);
        }
        for (group, offset) in groups.iter_mut().zip(self.offsets) {
            group.sort_by_key(|&addr| candidate_sort_key(addr, interfaces, peer_ips));
            let count = group.len();
            if count > 0 {
                group.rotate_left(offset % count);
            }
        }
        groups
            .into_iter()
            .enumerate()
            .flat_map(|(bucket, group)| group.into_iter().map(move |address| (bucket, address)))
    }
}

/// Captured validity remains local. A peer cannot replace its network epoch.
#[derive(Debug)]
pub(crate) struct DirectPath {
    pub remote: SocketAddr,
    pub scope: LearningScope,
    pub generation: ObservationValidity,
    pub connection_id: usize,
    pub id: PathId,
    pub(crate) candidate: Option<UdpCandidatePath>,
}

impl DirectPath {
    pub fn check(&self, control: &ControlSession, gate: &AdmissionGate) -> io::Result<()> {
        if control.stable_id() != self.connection_id
            || !self.generation.is_current()
            || control.nat_learning_scope(gate).as_ref() != Some(&self.scope)
            || control.is_closed()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "direct path scope changed",
            ));
        }
        Ok(())
    }

    pub(crate) fn is_current_on(&self, data: &crate::control_session::DataSession, gate: &AdmissionGate) -> bool {
        let original = data.connection();
        self.generation.is_current() && original.stable_id() == self.connection_id
            && original.close_reason().is_none() && gate.nat_learning_scope(original).as_ref() == Some(&self.scope)
    }

    pub fn retain(&mut self) {
        if let Some(path) = self.candidate.take() {
            path.retain();
        }
    }
}

pub(crate) enum DirectAttempt {
    Ready(DirectPath),
    Unavailable { more_candidates: bool },
}

struct ObservedIpPath<T> {
    id: T,
    remote: SocketAddr,
    local_ip: Option<IpAddr>,
    pinned_interface_index: Option<u32>,
}

#[cfg(test)]
fn select_best_ip_path<T: Copy>(
    paths: impl IntoIterator<Item = (T, SocketAddr)>,
    interfaces: &iroh::address_scope::InterfaceState,
) -> Option<(T, SocketAddr, ActivePathQuality)> {
    select_best_ip_path_for(
        paths.into_iter().map(|(id, remote)| ObservedIpPath {
            id,
            remote,
            local_ip: None,
            pinned_interface_index: None,
        }),
        interfaces,
        &[],
        false,
    )
}

fn select_best_ip_path_for<T: Copy>(
    paths: impl IntoIterator<Item = ObservedIpPath<T>>,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
    allow_loopback: bool,
) -> Option<(T, SocketAddr, ActivePathQuality)> {
    paths
        .into_iter()
        .filter_map(|path| {
            let quality = classify_active_ip_path_quality(
                path.remote,
                path.local_ip,
                path.pinned_interface_index,
                interfaces,
                local_reflexive_ips,
                allow_loopback,
            )?;
            Some((path.id, path.remote, quality))
        })
        .min_by_key(|(_, remote, quality)| {
            let off_subnet_lan = *quality == ActivePathQuality::PrivateLan
                && !interfaces.is_local_private_lan_subnet(remote.ip(), None);
            (*quality, off_subnet_lan)
        })
}

fn best_ip_path(
    control: &ControlSession,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
) -> Option<(PathId, SocketAddr, ActivePathQuality)> {
    let allow_loopback = is_loopback_only_endpoint(control);
    let paths = control.endpoint().paths();
    select_best_ip_path_for(
        paths.iter().filter_map(|path| match path.remote_addr() {
            iroh_base::TransportAddr::Ip(address) => {
                let local_ip = path_local_ip(path.local_addr());
                let pinned_interface_index = path
                    .local_socket_id()
                    .and_then(iroh::pinned_interface_for_local_socket);
                Some(ObservedIpPath {
                    id: path.id(),
                    remote: *address,
                    local_ip,
                    pinned_interface_index,
                })
            }
            _ => None,
        }),
        interfaces,
        local_reflexive_ips,
        allow_loopback,
    )
}

fn has_private_lan_ip_path(
    control: &ControlSession,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
) -> bool {
    best_ip_path(control, interfaces, local_reflexive_ips)
        .is_some_and(|(_, _, quality)| quality == ActivePathQuality::PrivateLan)
}

#[cfg(test)]
fn should_probe_candidates(
    existing_quality: Option<ActivePathQuality>,
    offered: &BTreeSet<SocketAddr>,
    interfaces: &iroh::address_scope::InterfaceState,
) -> bool {
    should_probe_candidates_for(existing_quality, offered, interfaces, &[], false)
}

fn should_probe_candidates_for(
    existing_quality: Option<ActivePathQuality>,
    offered: &BTreeSet<SocketAddr>,
    interfaces: &iroh::address_scope::InterfaceState,
    local_reflexive_ips: &[IpAddr],
    allow_loopback: bool,
) -> bool {
    if offered.is_empty() {
        return false;
    }
    match existing_quality {
        Some(ActivePathQuality::PrivateLan) => false,
        None => offered.iter().any(|&address| {
            valid_for(address, allow_loopback)
                && candidate_target_quality(address, interfaces, local_reflexive_ips, allow_loopback)
                    .is_some()
        }),
        Some(current) => offered.iter().any(|&address| {
            valid_for(address, allow_loopback)
                && candidate_target_quality(address, interfaces, local_reflexive_ips, allow_loopback)
                    .is_some_and(|target| target_merits_probe_over(current, target))
        }),
    }
}

fn should_stop_probing_group(
    current_quality: Option<ActivePathQuality>,
    next_group: usize,
) -> bool {
    let Some(target) = bucket_target_quality(next_group) else {
        return true;
    };
    current_quality.is_some_and(|current| !target_merits_probe_over(current, target))
}

fn peer_ips_from_paths(control: &ControlSession, allow_loopback: bool) -> Vec<IpAddr> {
    control
        .endpoint()
        .paths()
        .iter()
        .filter_map(|path| match path.remote_addr() {
            iroh_base::TransportAddr::Ip(address) if valid_for(*address, allow_loopback) => {
                Some(address.ip())
            }
            _ => None,
        })
        .collect()
}

fn session_ended() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "direct session ended")
}

async fn probe_candidates(
    control: &ControlSession,
    gate: &AdmissionGate,
    remote: Vec<SocketAddr>,
    deadline: Instant,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<(Option<UdpCandidatePath>, bool)> {
    let offered = remote.into_iter().collect::<BTreeSet<_>>();
    let allow_loopback = is_loopback_only_endpoint(control);
    let interfaces = control.endpoint().interfaces_state();
    let reflexive_ips = local_reflexive_ips(control);
    let existing_quality =
        best_ip_path(control, &interfaces, &reflexive_ips).map(|(_, _, quality)| quality);
    if !should_probe_candidates_for(
        existing_quality,
        &offered,
        &interfaces,
        &reflexive_ips,
        allow_loopback,
    ) {
        return Ok((None, !offered.is_empty()));
    }
    let deadline = deadline.min(Instant::now() + CANDIDATE_WINDOW);
    let candidate_order = gate
        .with_direct_candidates(control.endpoint(), |progress| {
            progress.observe_offer(control.endpoint().udp_network_generation(), offered.clone());
            progress.received.next_round_for(
                offered.into_iter().collect(),
                Some(&interfaces),
                &[],
                allow_loopback,
            )
        })
        .ok_or_else(session_ended)?;
    let mut owned = Vec::new();
    let mut probed_same_subnet_lan = false;
    let mut last_cross_subnet_lan_probe: Option<Instant> = None;
    let operation = async {
        for (group, address) in candidate_order {
            let current_quality =
                best_ip_path(control, &interfaces, &reflexive_ips).map(|(_, _, quality)| quality);
            if current_quality == Some(ActivePathQuality::PrivateLan) {
                return Ok(());
            }
            if should_stop_probing_group(current_quality, group) {
                if group > BUCKET_CROSS_SUBNET_LAN {
                    break;
                }
                continue;
            }
            if let Some(current) = current_quality
                && candidate_target_quality(address, &interfaces, &reflexive_ips, allow_loopback)
                    .is_none_or(|target| !target_merits_probe_over(current, target))
            {
                continue;
            }
            if group == BUCKET_SAME_SUBNET_LAN {
                probed_same_subnet_lan = true;
            }
            println!(
                "NAT_DIRECT_CANDIDATE stable_id={} target={address}",
                control.stable_id()
            );
            loop {
                check()?;
                if has_private_lan_ip_path(control, &interfaces, &reflexive_ips) {
                    return Ok(());
                }
                match control.endpoint().open_udp_candidate(address).await {
                    Ok(path) => owned.extend(path),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        // No address judgment until a usable ID and CID exist.
                        tokio::time::sleep(PATH_RETRY).await;
                        continue;
                    }
                    Err(_) => {}
                }
                gate.with_direct_candidates(control.endpoint(), |progress| {
                    progress.received.offsets[group] += 1;
                    progress.last_offer.as_mut().unwrap().tried.insert(address);
                })
                .ok_or_else(session_ended)?;
                break;
            }
            if group == BUCKET_CROSS_SUBNET_LAN {
                last_cross_subnet_lan_probe = Some(Instant::now());
            }
            tokio::time::sleep(PATH_RETRY).await;
        }
        let cross_subnet_grace_until =
            last_cross_subnet_lan_probe.map(|at| at + CROSS_SUBNET_LAN_WAIT);
        loop {
            check()?;
            if has_private_lan_ip_path(control, &interfaces, &reflexive_ips) {
                break;
            }
            let waiting_for_lan = probed_same_subnet_lan
                || cross_subnet_grace_until.is_some_and(|until| {
                    let only_non_ideal = best_ip_path(control, &interfaces, &reflexive_ips)
                        .is_none_or(|(_, _, quality)| quality >= ActivePathQuality::HairpinPublic);
                    only_non_ideal || Instant::now() < until
                });
            if !waiting_for_lan
                && best_ip_path(control, &interfaces, &reflexive_ips).is_some_and(
                    |(_, _, quality)| existing_quality.is_none_or(|prev| quality < prev),
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, io::Error>(())
    };
    if let Ok(result) = tokio::time::timeout_at(deadline, operation).await {
        result?;
    }
    check()?;
    let winner = best_ip_path(control, &interfaces, &reflexive_ips).map(|(id, _, _)| id);
    let more_candidates = gate
        .with_direct_candidates(control.endpoint(), |progress| {
            let offer = progress.last_offer.as_ref().unwrap();
            offer.tried.len() < offer.offered.len()
        })
        .ok_or_else(session_ended)?;
    // Drop the round's other allocations before entering enhanced punching.
    Ok((
        owned.into_iter().find(|path| Some(path.id()) == winner),
        more_candidates,
    ))
}

pub(crate) async fn attempt(
    control: &ControlSession,
    gate: &AdmissionGate,
    deadline: Instant,
) -> io::Result<DirectAttempt> {
    let scope = control.nat_learning_scope(gate).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "direct member proof required",
        )
    })?;
    let generation = control.endpoint().udp_network_generation();
    let connection_id = control.stable_id();
    let check = || {
        if !generation.is_current()
            || control.nat_learning_scope(gate).as_ref() != Some(&scope)
            || control.is_closed()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "direct path scope changed",
            ));
        }
        Ok(())
    };
    let allow_loopback = is_loopback_only_endpoint(control);
    let local = control
        .endpoint()
        .addr()
        .ip_addrs()
        .copied()
        .filter(|address| valid_for(*address, allow_loopback))
        .collect::<Vec<_>>();
    let available_addresses = local.len();
    let interfaces = control.endpoint().interfaces_state();
    let known_peer_ips = peer_ips_from_paths(control, allow_loopback);
    let select_local_addresses = |peer_ips: &[IpAddr]| -> io::Result<Vec<SocketAddr>> {
        gate.with_direct_candidates(control.endpoint(), |progress| {
            let cursor = &mut progress.advertised;
            cursor
                .next_round_for(local.clone(), Some(&interfaces), peer_ips, allow_loopback)
                .take(MAX_ADDRESSES)
                .map(|(group, address)| {
                    cursor.offsets[group] += 1;
                    address
                })
                .collect::<Vec<_>>()
        })
        .ok_or_else(session_ended)
    };
    let dialing = control.is_dialing_side();
    let mut addresses = if dialing {
        Vec::new()
    } else {
        select_local_addresses(&known_peer_ips)?
    };
    let mut unadvertised = !dialing && available_addresses > addresses.len();
    let log = control.diagnostic();
    if !dialing {
        println!(
            "NAT_DIRECT_LOCAL stable_id={} available={} advertised={addresses:?}",
            control.stable_id(),
            available_addresses
        );
    }
    let operation = async {
        check()?;
        let (nonce, remote) = log
            .phase("direct-hello-offer", serde_json::Value::Null)
            .run(async {
                if dialing {
                    let exchange = control.open_control_exchange().await?;
                    send(
                        &exchange,
                        Frame::Hello {
                            network: scope.network,
                            generation: scope.secret_generation,
                        },
                    )
                    .await?;
                    let Frame::Offer {
                        nonce,
                        addresses: remote,
                    } = receive(&exchange).await?
                    else {
                        return Err(ControlFailure::InvalidControl.into_io());
                    };
                    validate_for(&remote, allow_loopback)?;
                    check()?;
                    Ok::<_, io::Error>((nonce, remote))
                } else {
                    let exchange = control.accept_control_exchange().await?;
                    if !matches!(receive(&exchange).await?, Frame::Hello { network, generation }
                    if network == scope.network && generation == scope.secret_generation)
                    {
                        return Err(ControlFailure::InvalidControl.into_io());
                    }
                    let nonce = rand::random();
                    check()?;
                    send(
                        &exchange,
                        Frame::Offer {
                            nonce,
                            addresses: std::mem::take(&mut addresses),
                        },
                    )
                    .await?;
                    Ok((nonce, Vec::new()))
                }
            })
            .await?;
        if dialing {
            let mut peer_ips = known_peer_ips.clone();
            peer_ips.extend(remote.iter().map(SocketAddr::ip));
            addresses = select_local_addresses(&peer_ips)?;
            unadvertised = available_addresses > addresses.len();
            println!(
                "NAT_DIRECT_LOCAL stable_id={} available={} advertised={addresses:?}",
                control.stable_id(),
                available_addresses
            );
        }
        let ready = async {
            if dialing {
                let exchange = control.open_control_exchange().await?;
                send(&exchange, Frame::Offer { nonce, addresses }).await?;
                let reply = receive(&exchange).await?;
                if !matches!(reply, Frame::Ready { nonce: ack } if ack == nonce) {
                    return Err(ControlFailure::InvalidControl.into_io());
                }
                return Ok(remote);
            }
            let exchange = control.accept_control_exchange().await?;
            let Frame::Offer {
                nonce: offered,
                addresses: remote,
            } = receive(&exchange).await?
            else {
                return Err(ControlFailure::InvalidControl.into_io());
            };
            if offered != nonce {
                return Err(ControlFailure::InvalidControl.into_io());
            }
            validate_for(&remote, allow_loopback)?;
            check()?;
            send(&exchange, Frame::Ready { nonce }).await?;
            Ok(remote)
        };
        let remote = log
            .phase("direct-offer-ready", serde_json::Value::Null)
            .run(ready)
            .await?;
        println!(
            "NAT_DIRECT_PEER stable_id={} received={remote:?}",
            control.stable_id()
        );
        let offered_set = remote.iter().copied().collect::<BTreeSet<_>>();
        let reflexive_ips = local_reflexive_ips(control);
        let existing_before_probe =
            best_ip_path(control, &interfaces, &reflexive_ips).map(|(_, _, quality)| quality);
        let probing = dialing
            && should_probe_candidates_for(
                existing_before_probe,
                &offered_set,
                &interfaces,
                &reflexive_ips,
                allow_loopback,
            );
        let local_probe = if dialing {
            let phase = log.phase(
                "direct-probe",
                serde_json::json!({
                    "candidateCount": remote.len(),
                    "pathAlreadyPresent": has_private_lan_ip_path(control, &interfaces, &reflexive_ips),
                }),
            );
            let result = probe_candidates(control, gate, remote, deadline, check).await;
            phase.finish_with(
                match &result {
                    Err(_) => "failed",
                    Ok(_) if !probing => "skipped",
                    Ok(_) if best_ip_path(control, &interfaces, &reflexive_ips).is_some() => {
                        "succeeded"
                    }
                    Ok(_) => "unavailable",
                },
                serde_json::Value::Null,
            );
            Some(result?)
        } else {
            None
        };
        let (available, more_candidates, candidate) = log
            .phase("direct-result", serde_json::Value::Null)
            .run(async {
                if let Some((candidate, more_candidates)) = local_probe {
                    check()?;
                    let current = best_ip_path(control, &interfaces, &reflexive_ips);
                    let improved = match (existing_before_probe, current) {
                        (Some(before), Some((_, _, after))) if probing => after < before,
                        (_, Some(_)) => true,
                        (_, None) => false,
                    };
                    let exchange = control.open_control_exchange().await?;
                    send(
                        &exchange,
                        Frame::Result {
                            nonce,
                            available: improved,
                            more_candidates: more_candidates || unadvertised,
                        },
                    )
                    .await?;
                    let (available, peer_more) = receive_result(&exchange, nonce).await?;
                    Ok::<_, io::Error>((
                        available,
                        more_candidates || unadvertised || peer_more,
                        candidate,
                    ))
                } else {
                    let exchange = control.accept_control_exchange().await?;
                    let (available, peer_more) = receive_result(&exchange, nonce).await?;
                    check()?;
                    let available = available
                        && best_ip_path(control, &interfaces, &reflexive_ips).is_some();
                    let more_candidates = peer_more || unadvertised;
                    send(
                        &exchange,
                        Frame::Result {
                            nonce,
                            available,
                            more_candidates,
                        },
                    )
                    .await?;
                    Ok((available, more_candidates, None))
                }
            })
            .await?;
        if !available {
            return Ok(DirectAttempt::Unavailable { more_candidates });
        }
        check()?;
        let (id, remote, _) =
            best_ip_path(control, &interfaces, &reflexive_ips).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "negotiated direct UDP path disappeared",
                )
            })?;
        Ok(DirectAttempt::Ready(DirectPath {
            remote,
            scope: scope.clone(),
            generation: generation.clone(),
            connection_id,
            id,
            candidate: candidate.filter(|path| path.id() == id),
        }))
    };
    let initial_reflexive_ips = local_reflexive_ips(control);
    let phase = log.phase(
        "direct-candidates",
        serde_json::json!({
            "budgetMs":deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
            "candidateBudgetMs":CANDIDATE_WINDOW.as_millis() as u64,
            "existingUdp":has_private_lan_ip_path(control, &interfaces, &initial_reflexive_ips),
            "originalDialer":dialing,
        }),
    );
    let result = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "unified caller deadline exceeded",
        )),
        result = operation => result,
    };
    phase.finish(match &result {
        Ok(DirectAttempt::Ready(_)) => "succeeded",
        Ok(DirectAttempt::Unavailable { .. }) => "unavailable",
        Err(_) => "failed",
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use netwatch::interfaces::{Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State};
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn make_iface(
        name: &str,
        kind: InterfaceKind,
        is_default: bool,
        index: u32,
        addrs: Vec<IpNet>,
    ) -> Interface {
        Interface::from_spec(InterfaceSpec {
            name: name.to_string(),
            index,
            is_up: true,
            addrs,
            kind,
            is_default_route: is_default,
            ..Default::default()
        })
    }

    fn test_interface_state() -> State {
        State::from_interfaces(
            vec![
                make_iface(
                    "sim-eth0",
                    InterfaceKind::Regular,
                    true,
                    10_002,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(192, 168, 10, 20), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "sim-eth1",
                    InterfaceKind::Regular,
                    false,
                    10_003,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(10, 20, 0, 5), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "sim-docker0",
                    InterfaceKind::VirtualBridge,
                    false,
                    10_004,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                    )],
                ),
                make_iface(
                    "sim-tailscale0",
                    InterfaceKind::Tunnel,
                    false,
                    10_005,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 5), 32).unwrap(),
                    )],
                ),
                make_iface(
                    "sim-wg0",
                    InterfaceKind::Tunnel,
                    false,
                    10_006,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(10, 99, 0, 2), 24).unwrap(),
                    )],
                ),
            ],
            Some("sim-eth0".to_string()),
        )
    }

    fn wifi_cross_subnet_state() -> State {
        State::from_interfaces(
            vec![make_iface(
                "sim-wifi0",
                InterfaceKind::Regular,
                true,
                20_001,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
                )],
            )],
            Some("sim-wifi0".to_string()),
        )
    }

    #[test]
    fn valid_rejects_forbidden_ranges_and_zero_port() {
        for forbidden in [
            SocketAddr::from((Ipv4Addr::LOCALHOST, 4000)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 4000)),
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4000)),
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 4000)),
            SocketAddr::from((Ipv4Addr::new(169, 254, 1, 5), 4000)),
            SocketAddr::from((Ipv4Addr::new(198, 18, 0, 1), 4000)),
            SocketAddr::from((Ipv4Addr::new(198, 19, 255, 254), 4000)),
            SocketAddr::from((Ipv4Addr::new(224, 0, 0, 1), 4000)),
            SocketAddr::from(("fe80::1".parse::<Ipv6Addr>().unwrap(), 4000)),
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 10), 0)),
        ] {
            assert!(!valid(forbidden), "expected forbidden address: {forbidden}");
        }
        assert!(validate(&[SocketAddr::from((Ipv4Addr::LOCALHOST, 4000))]).is_err());
        assert!(validate(&[SocketAddr::from((Ipv4Addr::new(169, 254, 10, 1), 4000))]).is_err());
        assert!(validate(&[SocketAddr::from((Ipv4Addr::new(198, 18, 1, 1), 4000))]).is_err());

        for allowed in [
            SocketAddr::from((Ipv4Addr::new(192, 168, 10, 50), 4000)),
            SocketAddr::from((Ipv4Addr::new(93, 184, 216, 9), 4000)),
            SocketAddr::from((Ipv4Addr::new(100, 64, 0, 9), 4000)),
            SocketAddr::from(("fd00:10::1".parse::<Ipv6Addr>().unwrap(), 4000)),
        ] {
            assert!(valid(allowed), "expected valid address: {allowed}");
        }
    }

    #[test]
    fn candidate_cursor_orders_private_lan_public_cross_subnet_bridge_overlay_strictly() {
        let state = test_interface_state();
        let lan_default = SocketAddr::from((Ipv4Addr::new(192, 168, 10, 20), 5000));
        let lan_other = SocketAddr::from((Ipv4Addr::new(10, 20, 0, 5), 5000));
        let public = SocketAddr::from((Ipv4Addr::new(93, 184, 216, 9), 5000));
        let bridge = SocketAddr::from((Ipv4Addr::new(172, 17, 0, 1), 5000));
        let remote_off_subnet_private = SocketAddr::from((Ipv4Addr::new(172, 23, 224, 1), 5000));
        let overlay_cgnat = SocketAddr::from((Ipv4Addr::new(100, 64, 0, 5), 5000));
        let overlay_tun = SocketAddr::from((Ipv4Addr::new(10, 99, 0, 2), 5000));
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 5000));
        let link_local = SocketAddr::from((Ipv4Addr::new(169, 254, 1, 2), 5000));
        let fake_ip = SocketAddr::from((Ipv4Addr::new(198, 18, 0, 2), 5000));

        assert_eq!(
            classify_candidate_bucket(lan_default, Some(&state), &[]),
            Some(BUCKET_SAME_SUBNET_LAN)
        );
        assert_eq!(
            classify_candidate_bucket(public, Some(&state), &[]),
            Some(BUCKET_PUBLIC)
        );
        assert_eq!(
            classify_candidate_bucket(remote_off_subnet_private, Some(&state), &[]),
            Some(BUCKET_CROSS_SUBNET_LAN)
        );
        assert_eq!(
            classify_candidate_bucket(overlay_cgnat, Some(&state), &[]),
            Some(BUCKET_OVERLAY)
        );
        assert_eq!(
            classify_candidate_bucket(overlay_tun, Some(&state), &[]),
            Some(BUCKET_OVERLAY)
        );
        assert_eq!(
            classify_candidate_bucket(bridge, Some(&state), &[]),
            Some(BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE)
        );

        let input = vec![
            overlay_cgnat,
            remote_off_subnet_private,
            bridge,
            public,
            lan_other,
            lan_default,
            overlay_tun,
            loopback,
            link_local,
            fake_ip,
        ];

        // 5-tier order without same-subnet peer context:
        // SameSubnetLan (default -> other) -> Public -> CrossSubnetLan -> Overlay -> NonDefaultVirtualBridge.
        // Forbidden addresses are dropped. Subsequent rounds never interleave across buckets.
        let mut cursor = CandidateCursor::default();
        let round1: Vec<SocketAddr> = cursor
            .next_round(input.clone(), Some(&state), &[])
            .map(|(_, addr)| addr)
            .collect();
        assert_eq!(
            round1,
            vec![
                lan_default,
                lan_other,
                public,
                remote_off_subnet_private,
                overlay_tun,
                overlay_cgnat,
                bridge,
            ]
        );
        let round2: Vec<SocketAddr> = cursor
            .next_round(input.clone(), Some(&state), &[])
            .map(|(_, addr)| addr)
            .collect();
        assert_eq!(round2, round1);

        // With same-subnet peer inside docker0 (172.17.0.0/16): local bridge is promoted into SameSubnetLan ahead of Public.
        let peer_in_bridge = [IpAddr::V4(Ipv4Addr::new(172, 17, 0, 99))];
        let mut same_subnet_cursor = CandidateCursor::default();
        let promoted: Vec<SocketAddr> = same_subnet_cursor
            .next_round(input, Some(&state), &peer_in_bridge)
            .map(|(_, addr)| addr)
            .collect();
        assert_eq!(promoted[0], bridge);
        let public_pos = promoted.iter().position(|&a| a == public).unwrap();
        let lan_pos = promoted.iter().position(|&a| a == lan_default).unwrap();
        assert!(lan_pos < public_pos);
    }

    #[test]
    fn overlay_path_does_not_stop_private_lan_probing_and_best_path_prefers_private_lan() {
        let state = test_interface_state();
        let lan = SocketAddr::from((Ipv4Addr::new(192, 168, 10, 88), 5000));
        let public = SocketAddr::from((Ipv4Addr::new(93, 184, 216, 9), 5000));
        let bridge = SocketAddr::from((Ipv4Addr::new(172, 17, 0, 5), 5000));
        let overlay = SocketAddr::from((Ipv4Addr::new(100, 64, 0, 9), 5000));
        let offered = BTreeSet::from([lan, overlay]);

        // Existing Overlay must NOT stop probing when PrivateLan candidates exist.
        assert!(should_probe_candidates(
            Some(ActivePathQuality::Overlay),
            &offered,
            &state
        ));
        // Existing Public must NOT stop probing when PrivateLan candidates exist.
        assert!(should_probe_candidates(
            Some(ActivePathQuality::Public),
            &offered,
            &state
        ));
        // Existing PrivateLan stops probing.
        assert!(!should_probe_candidates(
            Some(ActivePathQuality::PrivateLan),
            &offered,
            &state
        ));
        // Existing Overlay with only Overlay offered does not need probing.
        assert!(!should_probe_candidates(
            Some(ActivePathQuality::Overlay),
            &BTreeSet::from([overlay]),
            &state
        ));

        // Non-default local virtual bridge must NEVER be treated as PrivateLan:
        // 1. Existing Public path must NOT probe non-default virtual bridge or overlay candidates.
        assert!(!should_probe_candidates(
            Some(ActivePathQuality::Public),
            &BTreeSet::from([bridge, overlay]),
            &state
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_OVERLAY
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_SAME_SUBNET_LAN
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_CROSS_SUBNET_LAN
        ));
        // 2. Existing non-default virtual bridge path MUST allow probing LAN, Public, and Overlay.
        assert!(should_probe_candidates(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            &BTreeSet::from([public]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            &BTreeSet::from([lan]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            &BTreeSet::from([bridge, overlay]),
            &state
        ));
        assert!(!should_probe_candidates(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            &BTreeSet::from([bridge]),
            &state
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::NonDefaultVirtualBridge),
            BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE
        ));
        // 3. Existing Overlay path stops before non-default virtual bridges, while still
        //    allowing PrivateLan (same- and cross-subnet) and Public upgrades.
        assert!(!should_probe_candidates(
            Some(ActivePathQuality::Overlay),
            &BTreeSet::from([bridge]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(ActivePathQuality::Overlay),
            &BTreeSet::from([public]),
            &state
        ));

        // select_best_ip_path strictly prefers PrivateLan < Public < Overlay < NonDefaultVirtualBridge.
        let best = select_best_ip_path(
            [(1u8, overlay), (2u8, bridge), (3u8, public), (4u8, lan)],
            &state,
        )
        .expect("best path");
        assert_eq!(best, (4u8, lan, ActivePathQuality::PrivateLan));
        let best_no_lan_pub = select_best_ip_path([(1u8, overlay), (2u8, bridge)], &state)
            .expect("best overlay over non-default virtual bridge");
        assert_eq!(best_no_lan_pub, (1u8, overlay, ActivePathQuality::Overlay));

        let best_no_lan = select_best_ip_path([(1u8, overlay), (2u8, bridge), (3u8, public)], &state)
            .expect("best path without LAN");
        assert_eq!(best_no_lan, (3u8, public, ActivePathQuality::Public));
    }

    #[test]
    fn cross_subnet_lan_dials_after_public_and_upgrades_out_of_public_and_hairpin() {
        let state = wifi_cross_subnet_state();
        let wan_hairpin = SocketAddr::from((Ipv4Addr::new(111, 199, 104, 226), 2465));
        let cross_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 4, 5), 54018));

        // 1. First-dial order puts Public (1) ahead of CrossSubnetLan (2) so WAN peers stay fast.
        assert_eq!(
            classify_candidate_bucket(wan_hairpin, Some(&state), &[]),
            Some(BUCKET_PUBLIC)
        );
        assert_eq!(
            classify_candidate_bucket(cross_subnet_lan, Some(&state), &[]),
            Some(BUCKET_CROSS_SUBNET_LAN)
        );
        let mut cursor = CandidateCursor::default();
        let dial_order: Vec<(usize, SocketAddr)> = cursor
            .next_round(vec![cross_subnet_lan, wan_hairpin], Some(&state), &[])
            .collect();
        assert_eq!(
            dial_order,
            vec![
                (BUCKET_PUBLIC, wan_hairpin),
                (BUCKET_CROSS_SUBNET_LAN, cross_subnet_lan),
            ]
        );

        // 2. Once Public (whether normal or WAN NAT hairpin) opens, CrossSubnetLan is NOT skipped.
        let offered = BTreeSet::from([wan_hairpin, cross_subnet_lan]);
        let reflexive = [wan_hairpin.ip()];
        assert!(should_probe_candidates_for(
            Some(ActivePathQuality::Public),
            &offered,
            &state,
            &[],
            false,
        ));
        assert!(should_probe_candidates_for(
            Some(ActivePathQuality::HairpinPublic),
            &offered,
            &state,
            &reflexive,
            false,
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_CROSS_SUBNET_LAN
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::HairpinPublic),
            BUCKET_CROSS_SUBNET_LAN
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_PUBLIC
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE
        ));

        // 3. Once 192.168.4.5:54018 connects, it ranks as PrivateLan and upgrades over Public/HairpinPublic.
        let best_over_public = select_best_ip_path_for(
            [
                ObservedIpPath {
                    id: 1u8,
                    remote: wan_hairpin,
                    local_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165))),
                    pinned_interface_index: None,
                },
                ObservedIpPath {
                    id: 2u8,
                    remote: cross_subnet_lan,
                    local_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165))),
                    pinned_interface_index: Some(20_001),
                },
            ],
            &state,
            &reflexive,
            false,
        )
        .expect("best path upgrades to cross-subnet PrivateLan");
        assert_eq!(
            best_over_public,
            (2u8, cross_subnet_lan, ActivePathQuality::PrivateLan)
        );
    }

    #[test]
    fn open_private_lan_stops_all_lower_priority_groups_immediately() {
        let state = wifi_cross_subnet_state();
        let wan = SocketAddr::from((Ipv4Addr::new(111, 199, 104, 226), 2465));
        let cross_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 4, 5), 54018));
        let same_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 5, 20), 5000));
        let overlay = SocketAddr::from((Ipv4Addr::new(100, 64, 0, 9), 5000));
        let offered = BTreeSet::from([same_subnet_lan, wan, cross_subnet_lan, overlay]);

        assert!(!should_probe_candidates(
            Some(ActivePathQuality::PrivateLan),
            &offered,
            &state
        ));
        for group in [
            BUCKET_SAME_SUBNET_LAN,
            BUCKET_PUBLIC,
            BUCKET_CROSS_SUBNET_LAN,
            BUCKET_OVERLAY,
            BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE,
        ] {
            assert!(
                should_stop_probing_group(Some(ActivePathQuality::PrivateLan), group),
                "PrivateLan must stop probing bucket {group}"
            );
        }
    }

    #[test]
    fn same_subnet_private_lan_still_dials_at_group_zero_ahead_of_public() {
        let state = wifi_cross_subnet_state();
        let same_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 5, 20), 5000));
        let public = SocketAddr::from((Ipv4Addr::new(111, 199, 104, 226), 2465));
        let cross_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 4, 5), 54018));

        assert_eq!(
            classify_candidate_bucket(same_subnet_lan, Some(&state), &[]),
            Some(BUCKET_SAME_SUBNET_LAN)
        );
        let mut cursor = CandidateCursor::default();
        let dial_order: Vec<(usize, SocketAddr)> = cursor
            .next_round(
                vec![cross_subnet_lan, public, same_subnet_lan],
                Some(&state),
                &[],
            )
            .collect();
        assert_eq!(
            dial_order,
            vec![
                (BUCKET_SAME_SUBNET_LAN, same_subnet_lan),
                (BUCKET_PUBLIC, public),
                (BUCKET_CROSS_SUBNET_LAN, cross_subnet_lan),
            ]
        );

        // When both same-subnet and cross-subnet PrivateLan paths are open, same-subnet tie-breaks first.
        let best = select_best_ip_path(
            [(1u8, public), (2u8, cross_subnet_lan), (3u8, same_subnet_lan)],
            &state,
        )
        .expect("best path");
        assert_eq!(best, (3u8, same_subnet_lan, ActivePathQuality::PrivateLan));
    }

    #[test]
    fn tunnel_routed_private_bucket_and_hairpin_quality_policy() {
        use iroh::address_scope::AddressScope;

        // Tunnel-routed private IP stays in CrossSubnetLan when physical bypass exists,
        // and falls back to Overlay only when no physical bypass is available.
        assert_eq!(
            classify_off_subnet_private_bucket(Some(AddressScope::Overlay), true, true),
            Some(BUCKET_CROSS_SUBNET_LAN)
        );
        assert_eq!(
            classify_off_subnet_private_bucket(Some(AddressScope::Overlay), false, true),
            Some(BUCKET_OVERLAY)
        );
        assert_eq!(
            classify_off_subnet_private_bucket(Some(AddressScope::PrivateLan), false, true),
            Some(BUCKET_CROSS_SUBNET_LAN)
        );
        assert_eq!(
            classify_off_subnet_private_bucket(Some(AddressScope::PrivateLan), false, false),
            Some(BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE)
        );
        assert_eq!(classify_off_subnet_private_bucket(None, false, true), None);

        // Hairpin Public ranks below non-hairpin Public and keeps non-hairpin Public,
        // CrossSubnetLan, and Overlay eligible for probing (while still stopping
        // NonDefaultVirtualBridge and duplicate hairpin candidates).
        let state = wifi_cross_subnet_state();
        let hairpin = SocketAddr::from((Ipv4Addr::new(111, 199, 104, 226), 2465));
        let remote_public = SocketAddr::from((Ipv4Addr::new(93, 184, 216, 9), 5000));
        let overlay = SocketAddr::from((Ipv4Addr::new(100, 64, 0, 9), 5000));
        let bridge = SocketAddr::from((Ipv4Addr::new(172, 17, 0, 5), 5000));
        let reflexive = [hairpin.ip()];

        assert_eq!(
            classify_active_ip_path_quality(hairpin, None, None, &state, &reflexive, false),
            Some(ActivePathQuality::HairpinPublic)
        );
        assert_eq!(
            classify_active_ip_path_quality(remote_public, None, None, &state, &reflexive, false),
            Some(ActivePathQuality::Public)
        );
        assert!(!should_probe_candidates_for(
            Some(ActivePathQuality::HairpinPublic),
            &BTreeSet::from([hairpin]),
            &state,
            &reflexive,
            false,
        ));
        assert!(should_probe_candidates_for(
            Some(ActivePathQuality::HairpinPublic),
            &BTreeSet::from([remote_public]),
            &state,
            &reflexive,
            false,
        ));
        assert!(should_probe_candidates_for(
            Some(ActivePathQuality::HairpinPublic),
            &BTreeSet::from([overlay]),
            &state,
            &reflexive,
            false,
        ));
        assert!(!should_probe_candidates_for(
            Some(ActivePathQuality::HairpinPublic),
            &BTreeSet::from([bridge]),
            &test_interface_state(),
            &reflexive,
            false,
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::HairpinPublic),
            BUCKET_CROSS_SUBNET_LAN
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::HairpinPublic),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::HairpinPublic),
            BUCKET_NON_DEFAULT_VIRTUAL_BRIDGE
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::Overlay),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(ActivePathQuality::PrivateLan),
            BUCKET_OVERLAY
        ));

        // Primary socket never reports a pinned bypass interface index.
        assert_eq!(
            iroh::pinned_interface_for_local_socket(iroh::endpoint::LocalSocketId::PRIMARY),
            None
        );
    }

    #[test]
    fn non_hairpin_public_under_corporate_vpn_still_probes_cross_subnet_lan_and_skips_overlay() {
        let state = wifi_cross_subnet_state();
        let peer_wan = SocketAddr::from((Ipv4Addr::new(111, 199, 104, 226), 2465));
        let peer_cross_subnet_lan = SocketAddr::from((Ipv4Addr::new(192, 168, 4, 5), 54018));
        let peer_overlay = SocketAddr::from((Ipv4Addr::new(100, 64, 0, 2), 54018));
        // Corporate full-tunnel VPN gives a different reflexive exit IP from peer_wan.
        let corp_vpn_reflexive = [IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77))];

        // Existing Public path is classified as non-hairpin Public (not HairpinPublic).
        assert_eq!(
            classify_active_ip_path_quality(
                peer_wan,
                None,
                None,
                &state,
                &corp_vpn_reflexive,
                false,
            ),
            Some(ActivePathQuality::Public)
        );
        // Late-arriving cross-subnet PrivateLan candidate MUST still be probed over Public.
        assert!(should_probe_candidates_for(
            Some(ActivePathQuality::Public),
            &BTreeSet::from([peer_cross_subnet_lan]),
            &state,
            &corp_vpn_reflexive,
            false,
        ));
        assert!(!should_stop_probing_group(
            Some(ActivePathQuality::Public),
            BUCKET_CROSS_SUBNET_LAN,
        ));
        // Overlay MUST remain skipped when non-hairpin Public is already healthy.
        assert!(!should_probe_candidates_for(
            Some(ActivePathQuality::Public),
            &BTreeSet::from([peer_overlay]),
            &state,
            &corp_vpn_reflexive,
            false,
        ));
        // Once the pinned physical bypass path validates, it outranks non-hairpin Public.
        let best = select_best_ip_path_for(
            [
                ObservedIpPath {
                    id: 1u8,
                    remote: peer_wan,
                    local_ip: None,
                    pinned_interface_index: None,
                },
                ObservedIpPath {
                    id: 2u8,
                    remote: peer_cross_subnet_lan,
                    local_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165))),
                    pinned_interface_index: Some(20_001),
                },
            ],
            &state,
            &corp_vpn_reflexive,
            false,
        )
        .expect("pinned cross-subnet PrivateLan must win over non-hairpin Public");
        assert_eq!(
            best,
            (2u8, peer_cross_subnet_lan, ActivePathQuality::PrivateLan)
        );
    }
}

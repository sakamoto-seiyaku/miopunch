//! Protected, bounded direct UDP candidates before any punching recommendation.
use crate::connection_coordinator::ControlFailure;
use crate::{
    admission_gate::AdmissionGate,
    control_session::ControlSession, nat_selector::LearningScope,
};
use iroh::endpoint::{
    ControlExchange, ControlMessageFormat, ObservationValidity, PathId, ReadToEndError,
    UdpCandidatePath,
};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateBucket {
    PrivateLan = 0,
    Public = 1,
    Overlay = 2,
    CrossSubnetBridge = 3,
}

impl CandidateBucket {
    const fn index(self) -> usize {
        self as usize
    }

    fn from_index(index: usize) -> Option<Self> {
        match index {
            BUCKET_PRIVATE_LAN => Some(Self::PrivateLan),
            BUCKET_PUBLIC => Some(Self::Public),
            BUCKET_CROSS_SUBNET_BRIDGE => Some(Self::CrossSubnetBridge),
            BUCKET_OVERLAY => Some(Self::Overlay),
            _ => None,
        }
    }
}

fn remote_bucket_for(
    ip: IpAddr,
    interfaces: &iroh::address_scope::InterfaceState,
    allow_loopback: bool,
) -> Option<CandidateBucket> {
    classify_candidate_bucket_for(ip, Some(interfaces), &[], allow_loopback)
        .and_then(CandidateBucket::from_index)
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

const BUCKET_PRIVATE_LAN: usize = 0;
const BUCKET_PUBLIC: usize = 1;
const BUCKET_OVERLAY: usize = 2;
const BUCKET_CROSS_SUBNET_BRIDGE: usize = 3;
const BUCKET_COUNT: usize = 4;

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

/// Classify a candidate IP into the 4 strict probing buckets:
/// `0 = PrivateLan (physical or peer-same-subnet bridge)`,
/// `1 = Public`,
/// `2 = Overlay`,
/// `3 = Cross-subnet virtual bridge / off-subnet private`.
/// Returns `None` for any non-advertisable / forbidden address (discarded).
#[cfg(test)]
fn classify_candidate_bucket(
    ip: IpAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    peer_ips: &[IpAddr],
) -> Option<usize> {
    classify_candidate_bucket_for(ip, interfaces, peer_ips, false)
}

fn classify_candidate_bucket_for(
    ip: IpAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    peer_ips: &[IpAddr],
    allow_loopback: bool,
) -> Option<usize> {
    use iroh::address_scope::AddressScope;

    let ip = ip.to_canonical();
    if allow_loopback && ip.is_loopback() {
        return Some(BUCKET_PRIVATE_LAN);
    }
    if !iroh::address_scope::is_advertisable_ip(ip) {
        return None;
    }
    let Some(state) = interfaces else {
        return match iroh::address_scope::classify_ip_scope(ip)? {
            AddressScope::PrivateLan => Some(BUCKET_PRIVATE_LAN),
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
            for iface in state
                .interfaces
                .values()
                .filter(|iface| iface.is_up() && !iface.is_tunnel())
            {
                let is_non_default_bridge =
                    iface.is_virtual_bridge() && !state.is_default_route_interface(iface);
                for net in iface.addrs() {
                    if net.addr().to_canonical() == ip || ip_net_contains(&net, ip) {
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
            if (matched_bridge && !matched_physical && !bridge_matches_peer_subnet)
                || (!matched_physical && !matched_bridge)
            {
                Some(BUCKET_CROSS_SUBNET_BRIDGE)
            } else {
                Some(BUCKET_PRIVATE_LAN)
            }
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
                classify_candidate_bucket_for(address.ip(), interfaces, peer_ips, allow_loopback)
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

#[cfg(test)]
fn select_best_ip_path<T: Copy>(
    paths: impl IntoIterator<Item = (T, SocketAddr)>,
    interfaces: &iroh::address_scope::InterfaceState,
) -> Option<(T, SocketAddr, CandidateBucket)> {
    select_best_ip_path_for(paths, interfaces, false)
}

fn select_best_ip_path_for<T: Copy>(
    paths: impl IntoIterator<Item = (T, SocketAddr)>,
    interfaces: &iroh::address_scope::InterfaceState,
    allow_loopback: bool,
) -> Option<(T, SocketAddr, CandidateBucket)> {
    paths
        .into_iter()
        .filter_map(|(id, address)| {
            if !valid_for(address, allow_loopback) {
                return None;
            }
            let bucket = remote_bucket_for(address.ip(), interfaces, allow_loopback)?;
            Some((id, address, bucket))
        })
        .min_by_key(|(_, _, bucket)| *bucket)
}

fn best_ip_path(
    control: &ControlSession,
    interfaces: &iroh::address_scope::InterfaceState,
) -> Option<(PathId, SocketAddr, CandidateBucket)> {
    let allow_loopback = is_loopback_only_endpoint(control);
    let paths = control.endpoint().paths();
    select_best_ip_path_for(
        paths.iter().filter_map(|path| match path.remote_addr() {
            iroh_base::TransportAddr::Ip(address) => Some((path.id(), *address)),
            _ => None,
        }),
        interfaces,
        allow_loopback,
    )
}

fn has_private_lan_ip_path(
    control: &ControlSession,
    interfaces: &iroh::address_scope::InterfaceState,
) -> bool {
    best_ip_path(control, interfaces)
        .is_some_and(|(_, _, bucket)| bucket == CandidateBucket::PrivateLan)
}

#[cfg(test)]
fn should_probe_candidates(
    existing_bucket: Option<CandidateBucket>,
    offered: &BTreeSet<SocketAddr>,
    interfaces: &iroh::address_scope::InterfaceState,
) -> bool {
    should_probe_candidates_for(existing_bucket, offered, interfaces, false)
}

fn should_probe_candidates_for(
    existing_bucket: Option<CandidateBucket>,
    offered: &BTreeSet<SocketAddr>,
    interfaces: &iroh::address_scope::InterfaceState,
    allow_loopback: bool,
) -> bool {
    if offered.is_empty() {
        return false;
    }
    match existing_bucket {
        Some(CandidateBucket::PrivateLan) => false,
        None => offered.iter().any(|address| {
            valid_for(*address, allow_loopback)
                && remote_bucket_for(address.ip(), interfaces, allow_loopback).is_some()
        }),
        Some(current) => offered.iter().any(|address| {
            valid_for(*address, allow_loopback)
                && remote_bucket_for(address.ip(), interfaces, allow_loopback)
                    .is_some_and(|bucket| bucket < current)
        }),
    }
}

fn should_stop_probing_group(current_bucket: Option<CandidateBucket>, next_group: usize) -> bool {
    current_bucket.is_some_and(|current| {
        current == CandidateBucket::PrivateLan || next_group >= current.index()
    })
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
    let existing_bucket = best_ip_path(control, &interfaces).map(|(_, _, bucket)| bucket);
    if !should_probe_candidates_for(existing_bucket, &offered, &interfaces, allow_loopback) {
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
    let mut probed_private_lan = false;
    let operation = async {
        for (group, address) in candidate_order {
            let current_bucket = best_ip_path(control, &interfaces).map(|(_, _, bucket)| bucket);
            if current_bucket == Some(CandidateBucket::PrivateLan) {
                return Ok(());
            }
            if should_stop_probing_group(current_bucket, group) {
                break;
            }
            if group == BUCKET_PRIVATE_LAN {
                probed_private_lan = true;
            }
            println!(
                "NAT_DIRECT_CANDIDATE stable_id={} target={address}",
                control.stable_id()
            );
            loop {
                check()?;
                if has_private_lan_ip_path(control, &interfaces) {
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
            tokio::time::sleep(PATH_RETRY).await;
        }
        loop {
            check()?;
            if has_private_lan_ip_path(control, &interfaces) {
                break;
            }
            if !probed_private_lan
                && best_ip_path(control, &interfaces).is_some_and(|(_, _, bucket)| {
                    existing_bucket.is_none_or(|prev| bucket < prev)
                })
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
    let winner = best_ip_path(control, &interfaces).map(|(id, _, _)| id);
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
        let existing_before_probe = best_ip_path(control, &interfaces).map(|(_, _, bucket)| bucket);
        let probing = dialing
            && should_probe_candidates_for(
                existing_before_probe,
                &offered_set,
                &interfaces,
                allow_loopback,
            );
        let local_probe = if dialing {
            let phase = log.phase(
                "direct-probe",
                serde_json::json!({
                    "candidateCount": remote.len(),
                    "pathAlreadyPresent": has_private_lan_ip_path(control, &interfaces),
                }),
            );
            let result = probe_candidates(control, gate, remote, deadline, check).await;
            phase.finish_with(
                match &result {
                    Err(_) => "failed",
                    Ok(_) if !probing => "skipped",
                    Ok(_) if best_ip_path(control, &interfaces).is_some() => "succeeded",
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
                    let current = best_ip_path(control, &interfaces);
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
                    let available = available && best_ip_path(control, &interfaces).is_some();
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
        let (id, remote, _) = best_ip_path(control, &interfaces).ok_or_else(|| {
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
    let phase = log.phase(
        "direct-candidates",
        serde_json::json!({
            "budgetMs":deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
            "candidateBudgetMs":CANDIDATE_WINDOW.as_millis() as u64,
            "existingUdp":has_private_lan_ip_path(control, &interfaces),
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
                    "eth0",
                    InterfaceKind::Regular,
                    true,
                    2,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(192, 168, 10, 20), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "eth1",
                    InterfaceKind::Regular,
                    false,
                    3,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(10, 20, 0, 5), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "docker0",
                    InterfaceKind::VirtualBridge,
                    false,
                    4,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                    )],
                ),
                make_iface(
                    "tailscale0",
                    InterfaceKind::Tunnel,
                    false,
                    5,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 5), 32).unwrap(),
                    )],
                ),
                make_iface(
                    "wg0",
                    InterfaceKind::Tunnel,
                    false,
                    6,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(10, 99, 0, 2), 24).unwrap(),
                    )],
                ),
            ],
            Some("eth0".to_string()),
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

        // Without same-subnet peer context: PrivateLan (default -> other) -> Public -> Overlay -> cross-subnet bridge / off-subnet private.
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
                overlay_tun,
                overlay_cgnat,
                remote_off_subnet_private,
                bridge,
            ]
        );
        let round2: Vec<SocketAddr> = cursor
            .next_round(input.clone(), Some(&state), &[])
            .map(|(_, addr)| addr)
            .collect();
        assert_eq!(round2, round1);

        // With same-subnet peer inside docker0 (172.17.0.0/16): local bridge is promoted into PrivateLan ahead of Public.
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
            Some(CandidateBucket::Overlay),
            &offered,
            &state
        ));
        // Existing Public must NOT stop probing when PrivateLan candidates exist.
        assert!(should_probe_candidates(
            Some(CandidateBucket::Public),
            &offered,
            &state
        ));
        // Existing PrivateLan stops probing.
        assert!(!should_probe_candidates(
            Some(CandidateBucket::PrivateLan),
            &offered,
            &state
        ));
        // Existing Overlay with only Overlay offered does not need probing.
        assert!(!should_probe_candidates(
            Some(CandidateBucket::Overlay),
            &BTreeSet::from([overlay]),
            &state
        ));

        // Bucket 2 (cross-subnet local virtual bridge) must NEVER be treated as PrivateLan:
        // 1. Existing Public path must NOT probe cross-subnet bridge candidates.
        assert!(!should_probe_candidates(
            Some(CandidateBucket::Public),
            &BTreeSet::from([bridge, overlay]),
            &state
        ));
        assert!(should_stop_probing_group(
            Some(CandidateBucket::Public),
            BUCKET_CROSS_SUBNET_BRIDGE
        ));
        assert!(!should_stop_probing_group(
            Some(CandidateBucket::Public),
            BUCKET_PRIVATE_LAN
        ));
        // 2. Existing cross-subnet bridge path MUST allow probing PrivateLan, Public, and Overlay.
        assert!(should_probe_candidates(
            Some(CandidateBucket::CrossSubnetBridge),
            &BTreeSet::from([public]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(CandidateBucket::CrossSubnetBridge),
            &BTreeSet::from([lan]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(CandidateBucket::CrossSubnetBridge),
            &BTreeSet::from([bridge, overlay]),
            &state
        ));
        assert!(!should_probe_candidates(
            Some(CandidateBucket::CrossSubnetBridge),
            &BTreeSet::from([bridge]),
            &state
        ));
        assert!(!should_stop_probing_group(
            Some(CandidateBucket::CrossSubnetBridge),
            BUCKET_OVERLAY
        ));
        assert!(should_stop_probing_group(
            Some(CandidateBucket::CrossSubnetBridge),
            BUCKET_CROSS_SUBNET_BRIDGE
        ));
        // 3. Existing Overlay path stops before cross-subnet virtual bridges, while still
        //    allowing PrivateLan and Public upgrades.
        assert!(!should_probe_candidates(
            Some(CandidateBucket::Overlay),
            &BTreeSet::from([bridge]),
            &state
        ));
        assert!(should_probe_candidates(
            Some(CandidateBucket::Overlay),
            &BTreeSet::from([public]),
            &state
        ));

        // select_best_ip_path strictly prefers PrivateLan < Public < Overlay < CrossSubnetBridge.
        let best = select_best_ip_path(
            [(1u8, overlay), (2u8, bridge), (3u8, public), (4u8, lan)],
            &state,
        )
        .expect("best path");
        assert_eq!(best, (4u8, lan, CandidateBucket::PrivateLan));
        let best_no_lan_pub = select_best_ip_path([(1u8, overlay), (2u8, bridge)], &state)
            .expect("best overlay over cross-subnet bridge");
        assert_eq!(best_no_lan_pub, (1u8, overlay, CandidateBucket::Overlay));

        let best_no_lan = select_best_ip_path([(1u8, overlay), (2u8, bridge), (3u8, public)], &state)
            .expect("best path without LAN");
        assert_eq!(best_no_lan, (3u8, public, CandidateBucket::Public));
    }
}

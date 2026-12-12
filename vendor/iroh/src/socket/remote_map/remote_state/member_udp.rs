//! Candidate selection and retry state for ordinary UDP on one member connection.

use std::net::IpAddr;

use netwatch::interfaces::{
    AddressScope, State as InterfaceState, classify_ip_scope, socket_addr_scope_rank,
};

use super::{
    BTreeSet, FxHashMap, HOLEPUNCH_ATTEMPTS_INTERVAL, HashSet, HolepunchAttempt, Instant,
    LOCAL_PROBE_GRACE, MemberPathPolicy, PathId, SocketAddr, transports,
};

#[derive(Debug, Default)]
struct FamilyProbes {
    last_exchange: Option<HolepunchAttempt>,
    cursor: usize,
    network_refresh: bool,
    refresh_peers: BTreeSet<SocketAddr>,
}

#[derive(Debug, Default)]
pub(super) struct MemberUdpProbes {
    families: [FamilyProbes; 2],
    rotated_at: Option<Instant>,
    known_probes: FxHashMap<SocketAddr, Instant>,
    // At most one extra target for the current period of concurrent business.
    additional_direct: Option<SocketAddr>,
}

pub(super) struct DirectPaths {
    pub(super) ready: Vec<PathId>,
    pub(super) good_udp: bool,
    pub(super) good_private_lan_udp: bool,
    pub(super) healthy_tcp: bool,
    pub(super) verified: BTreeSet<SocketAddr>,
}

/// Inputs held constant while the actor applies one reevaluation.
pub(super) struct ProbeConditions<'a> {
    pub(super) direct: &'a DirectPaths,
    pub(super) interfaces: Option<&'a InterfaceState>,
    pub(super) peer_ip: Option<IpAddr>,
    pub(super) refresh: [bool; 2],
    pub(super) adding_direct: bool,
    pub(super) paused: [bool; 2],
    pub(super) now: Instant,
}

/// Snapshot of local/remote candidate sets inspected for unfinished same-round `PrivateLan` probing.
pub(super) struct PrivateLanRoundInput<'a> {
    pub(super) is_server: bool,
    pub(super) local_all: &'a BTreeSet<SocketAddr>,
    pub(super) announced: &'a [SocketAddr],
    pub(super) known_unverified: &'a BTreeSet<SocketAddr>,
    pub(super) advertised_remote: Option<&'a [SocketAddr]>,
    pub(super) policy: &'a MemberPathPolicy,
}

impl ProbeConditions<'_> {
    fn is_private_local(&self, addr: &SocketAddr) -> bool {
        scope_with_state(Some(addr.ip()), addr.ip(), self.interfaces)
            == Some(AddressScope::PrivateLan)
    }

    fn is_private_lan(&self, addr: &SocketAddr) -> bool {
        private_lan_target(addr.ip(), self.interfaces)
    }

    pub(super) fn can_probe(&self, addr: &SocketAddr) -> bool {
        self.allowed(addr, self.is_private_lan(addr))
    }

    pub(super) fn can_advertise(&self, addr: &SocketAddr) -> bool {
        self.allowed(addr, self.is_private_local(addr))
    }

    fn allowed(&self, addr: &SocketAddr, private_lan: bool) -> bool {
        let canonical_v6 = usize::from(addr.ip().to_canonical().is_ipv6());
        if self.paused[canonical_v6] {
            return false;
        }
        // Anti-starvation: never block same-round PrivateLan native UDP probing merely
        // because an Overlay UDP path or direct TCP path became healthy first.
        if private_lan && !self.direct.good_private_lan_udp {
            return true;
        }
        self.adding_direct || !self.direct.healthy_tcp || self.refresh[usize::from(addr.is_ipv6())]
    }
}

pub(super) fn private_lan_target(ip: IpAddr, interfaces: Option<&InterfaceState>) -> bool {
    match interfaces {
        Some(state) => state.is_private_lan_probe_target(ip),
        None => classify_ip_scope(ip) == Some(AddressScope::PrivateLan),
    }
}

pub(super) fn scope_with_state(
    local_ip: Option<IpAddr>,
    ip: IpAddr,
    interfaces: Option<&InterfaceState>,
) -> Option<AddressScope> {
    match interfaces {
        Some(state) => state.classify_path_scope(local_ip, ip),
        None => classify_ip_scope(ip),
    }
}

impl MemberUdpProbes {
    pub(super) fn peer_added(&mut self, address: SocketAddr) {
        self.families[usize::from(address.is_ipv6())]
            .refresh_peers
            .insert(address);
    }

    pub(super) fn peer_removed(&mut self, address: &SocketAddr) {
        self.families[usize::from(address.is_ipv6())]
            .refresh_peers
            .remove(address);
    }

    pub(super) fn network_changed(&mut self, changed: [bool; 2], valid: &HashSet<SocketAddr>) {
        self.known_probes
            .retain(|addr, _| valid.contains(addr) || !changed[usize::from(addr.is_ipv6())]);
        if self
            .additional_direct
            .is_some_and(|addr| changed[usize::from(addr.is_ipv6())])
        {
            self.additional_direct = None;
        }
        for (family, changed) in self.families.iter_mut().zip(changed) {
            if changed {
                family.last_exchange = None;
                family.network_refresh = true;
            }
        }
    }

    /// Reports per-family (`[ipv4, ipv6]`) whether same-round `PrivateLan` native UDP
    /// candidate probing or exchange still has unfinished work.
    ///
    /// Returns `[false, false]` once a `PrivateLan` native UDP path is healthy, or once every
    /// known `PrivateLan` candidate and exchange in the current round has already been
    /// attempted.
    pub(super) fn pending_private_lan_families(
        &self,
        input: &PrivateLanRoundInput<'_>,
        update: &ProbeConditions<'_>,
    ) -> [bool; 2] {
        if update.direct.good_private_lan_udp {
            return [false, false];
        }
        let mut pending = [false, false];
        for addr in input.known_unverified {
            if update.is_private_lan(addr)
                && update.allowed(addr, true)
                && !self.known_probes.contains_key(addr)
            {
                pending[usize::from(addr.is_ipv6())] = true;
            }
        }
        if input.is_server {
            // Server must still advertise its PrivateLan local candidates even if
            // Overlay UDP or direct TCP came up first.
            for addr in input.local_all {
                if update.is_private_local(addr)
                    && update.allowed(addr, true)
                    && !input.announced.contains(addr)
                    && !self.recently_probed(addr.is_ipv6(), update.now, |_| true)
                {
                    pending[usize::from(addr.is_ipv6())] = true;
                }
            }
            return pending;
        }
        let Some(advertised_remote) = input.advertised_remote else {
            return pending;
        };
        for ipv6 in [false, true] {
            let family = usize::from(ipv6);
            if pending[family] || update.paused[family] {
                continue;
            }
            let local_private: BTreeSet<_> = input
                .local_all
                .iter()
                .copied()
                .filter(|addr| {
                    addr.is_ipv6() == ipv6
                        && update.is_private_local(addr)
                        && update.allowed(addr, true)
                })
                .collect();
            if local_private.is_empty() {
                continue;
            }
            let remote_private: BTreeSet<_> = advertised_remote
                .iter()
                .copied()
                .filter(|addr| {
                    addr.is_ipv6() == ipv6
                        && update.is_private_lan(addr)
                        && input.policy.permits(transports::Addr::Ip(*addr))
                        && !update.direct.verified.contains(addr)
                })
                .collect();
            let last = self.families[family].last_exchange.as_ref();
            let covered_by_last = last.is_some_and(|last| {
                local_private.is_subset(&last.local_candidates)
                    && remote_private.is_subset(&last.remote_candidates)
            });
            if !covered_by_last && (!remote_private.is_empty() || last.is_none()) {
                pending[family] = true;
            }
        }
        pending
    }

    pub(super) fn refresh_needed(
        &mut self,
        verified: &BTreeSet<SocketAddr>,
        local: &BTreeSet<SocketAddr>,
        advertised: Option<&[SocketAddr]>,
    ) -> [bool; 2] {
        std::array::from_fn(|index| {
            let family = &mut self.families[index];
            let in_family = |addr: &SocketAddr| addr.is_ipv6() == (index == 1);
            if verified.iter().any(in_family) {
                family.network_refresh = false;
            }
            if !verified.is_disjoint(&family.refresh_peers) {
                family.refresh_peers.clear();
            }
            // While the peer still advertises a verified binding in this
            // family, additional addresses belong to normal path balancing.
            // Keep them pending so withdrawing that binding can wake repair.
            // On the server a new REACH_OUT is itself a request to probe.
            let peer_refresh = !family.refresh_peers.is_empty()
                && !advertised.is_some_and(|addresses| {
                    addresses
                        .iter()
                        .any(|addr| in_family(addr) && verified.contains(addr))
                });
            (family.network_refresh || peer_refresh) && local.iter().any(in_family)
        })
    }

    pub(super) fn clear_additional_direct(&mut self) {
        self.additional_direct = None;
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn waiting_for_candidates(&self, now: Instant) -> bool {
        self.families
            .iter()
            .filter_map(|f| f.last_exchange.as_ref())
            .any(|last| {
                last.remote_candidates.is_empty() && now - last.when < HOLEPUNCH_ATTEMPTS_INTERVAL
            })
    }

    pub(super) fn local_window(
        &mut self,
        all: &BTreeSet<SocketAddr>,
        limit: usize,
        update: &ProbeConditions<'_>,
    ) -> BTreeSet<SocketAddr> {
        if all.len() > limit
            && (update.direct.ready.is_empty() || update.refresh.contains(&true))
            && self
                .rotated_at
                .is_none_or(|last| update.now - last >= HOLEPUNCH_ATTEMPTS_INTERVAL)
        {
            if self.rotated_at.is_some() {
                for (family, refresh) in self.families.iter_mut().zip(update.refresh) {
                    if update.direct.ready.is_empty() || refresh {
                        family.cursor = family.cursor.wrapping_add((limit / 2).max(1));
                    }
                }
            }
            self.rotated_at = Some(update.now);
        }
        member_candidate_window(
            all,
            limit,
            self.families.each_ref().map(|f| f.cursor),
            update.interfaces,
            update.peer_ip,
        )
    }

    pub(super) fn known_targets(
        &mut self,
        known: &BTreeSet<SocketAddr>,
        explicit: &BTreeSet<SocketAddr>,
        balancing: bool,
        update: &ProbeConditions<'_>,
    ) -> Vec<SocketAddr> {
        self.known_probes.retain(|remote, last| {
            known.contains(remote) || update.now - *last < HOLEPUNCH_ATTEMPTS_INTERVAL
        });
        if let Some(previous) = self.additional_direct
            && ((!known.contains(&previous) && !self.known_probes.contains_key(&previous))
                || self
                    .known_probes
                    .get(&previous)
                    .is_some_and(|last| update.now - *last >= HOLEPUNCH_ATTEMPTS_INTERVAL))
        {
            self.additional_direct = None;
        }
        let probe_rank = |addr: &SocketAddr| {
            if let Some(state) = update.interfaces
                && state.is_private_lan_probe_target(addr.ip())
            {
                state.socket_addr_priority_for_scope(
                    *addr,
                    update.peer_ip,
                    Some(AddressScope::PrivateLan),
                )
            } else {
                socket_addr_scope_rank(*addr, update.interfaces, update.peer_ip)
            }
        };
        let mut ordered_known: Vec<SocketAddr> = known.iter().copied().collect();
        ordered_known.sort_by_cached_key(probe_rank);
        let mut ordered_explicit: Vec<SocketAddr> = explicit.iter().copied().collect();
        ordered_explicit.sort_by_cached_key(probe_rank);

        let additional = if balancing {
            self.additional_direct.or_else(|| {
                let candidates: Vec<SocketAddr> = ordered_explicit
                    .iter()
                    .chain(ordered_known.iter())
                    .copied()
                    .filter(|addr| update.can_probe(addr))
                    .collect();
                candidates
                    .iter()
                    .copied()
                    .find(|addr| !self.known_probes.contains_key(addr))
                    .or_else(|| {
                        candidates
                            .into_iter()
                            .min_by_key(|addr| self.known_probes.get(addr).copied())
                    })
            })
        } else {
            None
        };
        let may_retry = update.refresh.contains(&true)
            || !update.direct.good_udp
            || (balancing && self.additional_direct.is_none());
        ordered_known
            .into_iter()
            .filter(|addr| {
                let is_private_lan = update.is_private_lan(addr);
                let private_lan_followup = is_private_lan && !update.direct.good_private_lan_udp;
                let wanted = if balancing {
                    additional == Some(*addr)
                } else {
                    explicit.contains(addr)
                        || update.refresh[usize::from(addr.is_ipv6())]
                        || update.paused.contains(&true)
                        || private_lan_followup
                };
                // For a PrivateLan follow-up when Overlay UDP or direct TCP is already healthy,
                // complete the current round once per candidate rather than retrying forever if
                // physical LAN is unreachable.
                let allow_retry_for_addr = if private_lan_followup
                    && (update.direct.good_udp || update.direct.healthy_tcp)
                    && !update.refresh[usize::from(addr.is_ipv6())]
                {
                    false
                } else {
                    may_retry
                };
                wanted
                    && update.allowed(addr, is_private_lan)
                    && self.known_probes.get(addr).is_none_or(|last| {
                        allow_retry_for_addr && update.now - *last >= HOLEPUNCH_ATTEMPTS_INTERVAL
                    })
            })
            .collect()
    }

    pub(super) fn probe_started(&mut self, remote: SocketAddr, now: Instant, balancing: bool) {
        self.known_probes.insert(remote, now);
        if balancing {
            self.additional_direct = Some(remote);
        }
    }

    fn recently_probed(
        &self,
        ipv6: bool,
        now: Instant,
        eligible: impl Fn(&SocketAddr) -> bool,
    ) -> bool {
        self.known_probes.iter().any(|(remote, sent)| {
            remote.is_ipv6() == ipv6 && now - *sent < LOCAL_PROBE_GRACE && eligible(remote)
        })
    }

    pub(super) fn enhanced_fallback(&self, needed: [bool; 2], now: Instant) -> [bool; 2] {
        std::array::from_fn(|index| {
            let recent_exchange = self.families[index]
                .last_exchange
                .as_ref()
                .is_some_and(|last| now - last.when < LOCAL_PROBE_GRACE);
            needed[index] && !recent_exchange && !self.recently_probed(index == 1, now, |_| true)
        })
    }

    pub(super) fn server_advertisements(
        &self,
        local: BTreeSet<SocketAddr>,
        announced: &[SocketAddr],
        update: &ProbeConditions<'_>,
    ) -> BTreeSet<SocketAddr> {
        let verified = &update.direct.verified;
        let have_ipv6 = verified
            .iter()
            .any(|addr| addr.ip().to_canonical().is_ipv6());
        local
            .into_iter()
            .filter(|addr| {
                let private = update.is_private_local(addr);
                let private_lan_needed = private && !update.direct.good_private_lan_udp;
                announced.contains(addr)
                    || (!self.recently_probed(addr.is_ipv6(), update.now, |_| true)
                        && update.allowed(addr, private)
                        && (verified.is_empty()
                            || update.refresh[usize::from(addr.is_ipv6())]
                            || private_lan_needed
                            || (addr.ip().to_canonical().is_ipv6() && !have_ipv6)))
            })
            .collect()
    }

    pub(super) fn next_exchange(
        &self,
        ipv6: bool,
        local: &BTreeSet<SocketAddr>,
        advertised: &[SocketAddr],
        known: &BTreeSet<SocketAddr>,
        policy: &MemberPathPolicy,
        update: &ProbeConditions<'_>,
    ) -> Option<HolepunchAttempt> {
        let family = usize::from(ipv6);
        if update.paused[family] {
            return None;
        }
        let only_private_lan = !update.direct.good_private_lan_udp
            && !update.refresh[family]
            && !update.adding_direct
            && (update.direct.good_udp || update.direct.healthy_tcp);

        let local_candidates: BTreeSet<_> = local
            .iter()
            .copied()
            .filter(|addr| {
                let private = update.is_private_local(addr);
                addr.is_ipv6() == ipv6
                    && update.allowed(addr, private)
                    && (!only_private_lan || private)
            })
            .collect();
        if local_candidates.is_empty() {
            return None;
        }
        let remote_candidates: BTreeSet<_> = advertised
            .iter()
            .copied()
            .filter(|addr| {
                addr.is_ipv6() == ipv6
                    && policy.permits(transports::Addr::Ip(*addr))
                    && (!only_private_lan || update.is_private_lan(addr))
            })
            .collect();
        let verified = &update.direct.verified;
        let last = self.families[family].last_exchange.as_ref();
        let needs_private_lan_exchange = !update.direct.good_private_lan_udp
            && (!remote_candidates.is_subset(verified)
                || (only_private_lan
                    && last
                        .is_none_or(|last| !local_candidates.is_subset(&last.local_candidates))));

        if self.recently_probed(ipv6, update.now, |addr| {
            let private = update.is_private_lan(addr);
            update.allowed(addr, private) && (!only_private_lan || private)
        }) || (!verified.is_empty()
            && !needs_private_lan_exchange
            && remote_candidates.is_subset(verified)
            && !known.iter().any(|addr| addr.is_ipv6() == ipv6))
        {
            return None;
        }
        if last.is_some_and(|last| {
            local_candidates.is_subset(&last.local_candidates)
                && remote_candidates.is_subset(&last.remote_candidates)
                && (update.direct.good_udp
                    || update.direct.healthy_tcp
                    || update.now - last.when < HOLEPUNCH_ATTEMPTS_INTERVAL)
        }) {
            return None;
        }
        Some(HolepunchAttempt {
            when: update.now,
            local_candidates,
            remote_candidates,
        })
    }

    pub(super) fn exchange_started(&mut self, ipv6: bool, attempt: HolepunchAttempt) {
        self.families[usize::from(ipv6)].last_exchange = Some(attempt);
    }
}

/// Give higher-priority scopes (`PrivateLan -> Public -> Overlay`) and within `PrivateLan`
/// same-subnet / default-route primary NICs (ahead of non-default virtual bridges) first claim
/// on QNT's negotiated window, balancing IPv4/IPv6 with rotation within each scope tier.
fn is_off_subnet_virtual_bridge(scope_rank: u8, same_subnet_rank: u8, iface_tier: u8) -> bool {
    const PRIVATE_LAN_SCOPE_RANK: u8 = 0;
    const SAME_SUBNET_MATCH: u8 = 0;
    const VIRTUAL_BRIDGE_MIN_TIER: u8 = 2;
    scope_rank == PRIVATE_LAN_SCOPE_RANK
        && same_subnet_rank != SAME_SUBNET_MATCH
        && iface_tier >= VIRTUAL_BRIDGE_MIN_TIER
}

fn member_candidate_window(
    candidates: &BTreeSet<SocketAddr>,
    limit: usize,
    cursors: [usize; 2],
    interfaces: Option<&InterfaceState>,
    peer_ip: Option<IpAddr>,
) -> BTreeSet<SocketAddr> {
    if candidates.len() <= limit {
        return candidates.clone();
    }
    let mut tiers: [[Vec<SocketAddr>; 2]; 5] = Default::default();
    for addr in candidates.iter().copied() {
        let (scope_rank, same_subnet_rank, iface_tier, _) =
            socket_addr_scope_rank(addr, interfaces, peer_ip);
        // Host-only virtual bridges (`vEthernet`, `docker0`, `VMnet`) that do NOT match the
        // peer's subnet are unlikely to reach an off-host peer over the internet. Bucket them
        // after `Public` (and still before `Overlay`) so 3+ Hyper-V/Docker bridges never starve
        // the peer's Public STUN address out of Round 1, while keeping same-subnet bridges in
        // tier 0 (`PrivateLan` primary).
        let bucket = if is_off_subnet_virtual_bridge(scope_rank, same_subnet_rank, iface_tier) {
            2
        } else {
            match scope_rank {
                0 => 0,
                1 => 1,
                2 => 3,
                _ => 4,
            }
        };
        tiers[bucket][usize::from(addr.is_ipv6())].push(addr);
    }
    for [v4, v6] in &mut tiers {
        v4.sort_by_key(|addr| socket_addr_scope_rank(*addr, interfaces, peer_ip));
        v6.sort_by_key(|addr| socket_addr_scope_rank(*addr, interfaces, peer_ip));
    }
    let mut ordered = Vec::with_capacity(candidates.len());
    for [v4, v6] in tiers {
        for index in 0..v4.len().max(v6.len()) {
            for (family, cursor) in [&v4, &v6].into_iter().zip(cursors) {
                if index < family.len() {
                    ordered.push(family[(cursor % family.len() + index) % family.len()]);
                }
            }
        }
    }
    ordered.into_iter().take(limit).collect()
}

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
#[doc(hidden)]
pub fn verify_private_lan_anti_starvation_invariants() {
    use netwatch::interfaces::{Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net};
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn v4(a: u8, b: u8, c: u8, d: u8, port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    }

    let now = Instant::now();
    let overlay = v4(100, 64, 0, 2, 4000);
    let wg_overlay = v4(10, 9, 0, 2, 4000);
    let public = v4(93, 184, 216, 9, 4000);
    let private_lan = v4(192, 168, 1, 20, 4000);
    let docker_bridge = v4(172, 17, 0, 1, 4000);
    let local_private = v4(192, 168, 1, 10, 5000);
    let local_overlay = v4(100, 64, 0, 1, 5000);

    let wg_state = InterfaceState::from_interfaces(
        vec![
            Interface::from_spec(InterfaceSpec {
                name: "wg0".to_string(),
                description: Some("WireGuard Tunnel".to_string()),
                index: 9,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 1), 8).unwrap(),
                )],
                kind: InterfaceKind::Tunnel,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "docker0".to_string(),
                index: 5,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                )],
                kind: InterfaceKind::VirtualBridge,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "eth0".to_string(),
                index: 2,
                is_up: true,
                addrs: vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 10), 24).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 1, 1, 2), 24).unwrap()),
                ],
                kind: InterfaceKind::Regular,
                is_default_route: true,
                ..Default::default()
            }),
        ],
        Some("eth0".to_string()),
    );

    // 1. Probing order is PrivateLan (primary LAN before docker0) -> Public -> Overlay.
    let known_all = BTreeSet::from([overlay, wg_overlay, public, docker_bridge, private_lan]);
    let empty_direct = DirectPaths {
        ready: Vec::new(),
        good_udp: false,
        good_private_lan_udp: false,
        healthy_tcp: false,
        verified: BTreeSet::new(),
    };
    let cond_all = ProbeConditions {
        direct: &empty_direct,
        interfaces: Some(&wg_state),
        peer_ip: None,
        refresh: [false, false],
        adding_direct: false,
        paused: [false, false],
        now,
    };
    let mut probes = MemberUdpProbes::default();
    let ordered = probes.known_targets(&known_all, &known_all, false, &cond_all);
    assert_eq!(ordered[0], private_lan);
    assert_eq!(ordered[1], docker_bridge);
    assert_eq!(ordered[2], public);
    assert!(ordered[3..].contains(&overlay) && ordered[3..].contains(&wg_overlay));

    // 2. Direct TCP already healthy: PrivateLan UDP MUST still be probed; Overlay/wg0 MUST NOT.
    let known_lan = BTreeSet::from([private_lan]);
    let local_all = BTreeSet::from([local_private, local_overlay]);
    let policy = MemberPathPolicy::new(None, |_| true);
    let tcp_first = DirectPaths {
        ready: vec![PathId::ZERO],
        good_udp: false,
        good_private_lan_udp: false,
        healthy_tcp: true,
        verified: BTreeSet::new(),
    };
    let cond_tcp = ProbeConditions {
        direct: &tcp_first,
        interfaces: Some(&wg_state),
        peer_ip: Some(private_lan.ip()),
        refresh: [false, false],
        adding_direct: false,
        paused: [false, false],
        now,
    };
    assert!(cond_tcp.can_probe(&private_lan));
    assert!(!cond_tcp.can_probe(&overlay));
    assert!(!cond_tcp.can_probe(&wg_overlay));

    let mut probes_tcp = MemberUdpProbes::default();
    let client_input = PrivateLanRoundInput {
        is_server: false,
        local_all: &local_all,
        announced: &[],
        known_unverified: &known_lan,
        advertised_remote: Some(&[private_lan]),
        policy: &policy,
    };
    assert_eq!(
        probes_tcp.pending_private_lan_families(&client_input, &cond_tcp),
        [true, false]
    );
    let server_input = PrivateLanRoundInput {
        is_server: true,
        local_all: &local_all,
        announced: &[],
        known_unverified: &BTreeSet::new(),
        advertised_remote: None,
        policy: &policy,
    };
    assert_eq!(
        probes_tcp.pending_private_lan_families(&server_input, &cond_tcp),
        [true, false]
    );
    let tcp_targets = probes_tcp.known_targets(&known_lan, &BTreeSet::new(), false, &cond_tcp);
    assert_eq!(tcp_targets, vec![private_lan]);

    // The /8 is only a hint: the Ethernet /24 still qualifies for the
    // private-only exchange, without admitting the tunnel-only peer.
    let eth = v4(10, 1, 1, 2, 5000);
    let wg = v4(10, 8, 0, 1, 5000);
    let peer = v4(10, 1, 1, 3, 4000);
    let locals = BTreeSet::from([eth, wg]);
    let remotes = BTreeSet::from([peer, wg_overlay]);
    let attempt = probes_tcp
        .next_exchange(
            false,
            &locals,
            &[peer, wg_overlay],
            &remotes,
            &policy,
            &cond_tcp,
        )
        .expect("overlapping LAN should still be probed");
    assert_eq!(attempt.local_candidates, BTreeSet::from([eth]));
    assert_eq!(attempt.remote_candidates, BTreeSet::from([peer]));
    assert_eq!(
        probes_tcp.server_advertisements(locals, &[], &cond_tcp),
        BTreeSet::from([eth])
    );
    assert_eq!(
        probes_tcp.known_targets(&remotes, &BTreeSet::new(), false, &cond_tcp),
        vec![peer]
    );

    // 3. Overlay UDP (100.64.x.x or wg0) verified & healthy first: PrivateLan UDP MUST NOT starve.
    for verified_overlay in [overlay, wg_overlay] {
        let overlay_first = DirectPaths {
            ready: vec![PathId::ZERO],
            good_udp: true,
            good_private_lan_udp: false,
            healthy_tcp: false,
            verified: BTreeSet::from([verified_overlay]),
        };
        let cond_overlay = ProbeConditions {
            direct: &overlay_first,
            interfaces: Some(&wg_state),
            peer_ip: Some(private_lan.ip()),
            refresh: [false, false],
            adding_direct: false,
            paused: [false, false],
            now,
        };
        assert!(cond_overlay.can_probe(&private_lan));
        let mut probes_ov = MemberUdpProbes::default();
        let srv_in = PrivateLanRoundInput {
            is_server: true,
            local_all: &local_all,
            announced: &[local_overlay],
            known_unverified: &BTreeSet::new(),
            advertised_remote: None,
            policy: &policy,
        };
        assert_eq!(
            probes_ov.pending_private_lan_families(&srv_in, &cond_overlay),
            [true, false]
        );
        let server_ads =
            probes_ov.server_advertisements(local_all.clone(), &[local_overlay], &cond_overlay);
        assert!(server_ads.contains(&local_private));
        let targets = probes_ov.known_targets(&known_lan, &BTreeSet::new(), false, &cond_overlay);
        assert_eq!(targets, vec![private_lan]);
        probes_ov.probe_started(private_lan, now, false);
        assert!(
            probes_ov
                .known_targets(&known_lan, &BTreeSet::new(), false, &cond_overlay)
                .is_empty()
        );
    }

    // 4. Candidate window prioritizes primary PrivateLan (192.168.1.10) over docker0 (172.17.0.1)
    //    and both over Public & Overlay, even when limit is tight.
    let mut all = BTreeSet::new();
    for i in 1..=8 {
        all.insert(v4(100, 64, 0, i, 4000));
    }
    let lan_primary = v4(192, 168, 1, 10, 4000);
    let pub_a = v4(1, 1, 1, 1, 4000);
    all.insert(lan_primary);
    all.insert(docker_bridge);
    all.insert(pub_a);
    let window_one = member_candidate_window(&all, 1, [0, 0], Some(&wg_state), None);
    assert_eq!(window_one, BTreeSet::from([lan_primary]));
    // Same-subnet docker peer promotes docker_bridge to slot 1!
    let window_docker = member_candidate_window(
        &all,
        1,
        [0, 0],
        Some(&wg_state),
        Some(IpAddr::V4(Ipv4Addr::new(172, 17, 0, 99))),
    );
    assert_eq!(window_docker, BTreeSet::from([docker_bridge]));
}

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
#[doc(hidden)]
pub fn verify_additional_direct_advances_past_failing_candidate() {
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::Duration,
    };

    let cand_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 4000);
    let cand_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)), 4000);
    let cand_c = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 3)), 4000);
    let known = BTreeSet::from([cand_a, cand_b, cand_c]);
    let explicit = BTreeSet::new();

    let direct = DirectPaths {
        ready: vec![PathId::ZERO],
        good_udp: true,
        good_private_lan_udp: true,
        healthy_tcp: false,
        verified: BTreeSet::new(),
    };
    let t0 = Instant::now();
    let make_cond = |now| ProbeConditions {
        direct: &direct,
        interfaces: None,
        peer_ip: None,
        refresh: [false, false],
        adding_direct: true,
        paused: [false, false],
        now,
    };

    let mut probes = MemberUdpProbes::default();

    // t0: starts with first candidate A.
    assert_eq!(
        probes.known_targets(&known, &explicit, true, &make_cond(t0)),
        vec![cand_a]
    );
    probes.probe_started(cand_a, t0, true);

    // Before HOLEPUNCH_ATTEMPTS_INTERVAL: stays pinned to A, no new probe fired.
    assert!(
        probes
            .known_targets(
                &known,
                &explicit,
                true,
                &make_cond(t0 + Duration::from_secs(1))
            )
            .is_empty()
    );

    // After HOLEPUNCH_ATTEMPTS_INTERVAL: A timed out, advances to unprobed B.
    let t1 = t0 + HOLEPUNCH_ATTEMPTS_INTERVAL;
    assert_eq!(
        probes.known_targets(&known, &explicit, true, &make_cond(t1)),
        vec![cand_b]
    );
    probes.probe_started(cand_b, t1, true);

    // Next interval: B timed out, advances to unprobed C.
    let t2 = t1 + HOLEPUNCH_ATTEMPTS_INTERVAL;
    assert_eq!(
        probes.known_targets(&known, &explicit, true, &make_cond(t2)),
        vec![cand_c]
    );
    probes.probe_started(cand_c, t2, true);

    // Next interval: all candidates have been probed, falls back to oldest (A).
    let t3 = t2 + HOLEPUNCH_ATTEMPTS_INTERVAL;
    assert_eq!(
        probes.known_targets(&known, &explicit, true, &make_cond(t3)),
        vec![cand_a]
    );
}

#[cfg(test)]
mod tests {
    #[cfg(not(wasm_browser))]
    #[test]
    fn address_scope_and_private_lan_anti_starvation() {
        super::verify_private_lan_anti_starvation_invariants();
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn additional_direct_advances_past_failing_candidate_after_interval() {
        super::verify_additional_direct_advances_past_failing_candidate();
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn virtual_bridge_private_lan_does_not_starve_public_candidate_in_first_window() {
        super::verify_virtual_bridge_does_not_starve_public_candidate();
    }
}

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
#[doc(hidden)]
pub fn verify_virtual_bridge_does_not_starve_public_candidate() {
    use netwatch::interfaces::{
        Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State as InterfaceState,
    };
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn v4(a: u8, b: u8, c: u8, d: u8, port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    }

    let lan = v4(172, 31, 11, 75, 5000);
    let veth1 = v4(172, 24, 0, 1, 5000);
    let veth2 = v4(172, 25, 0, 1, 5000);
    let veth3 = v4(172, 26, 0, 1, 5000);
    let public = v4(112, 97, 81, 20, 10226);

    let state = InterfaceState::from_interfaces(
        vec![
            Interface::from_spec(InterfaceSpec {
                name: "WLAN".to_string(),
                description: Some("Intel Wi-Fi 6".to_string()),
                index: 1,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 31, 11, 75), 24).unwrap(),
                )],
                kind: InterfaceKind::Regular,
                is_default_route: true,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "vEthernet (Default Switch)".to_string(),
                description: Some("Hyper-V Virtual Ethernet Adapter".to_string()),
                index: 2,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 24, 0, 1), 20).unwrap(),
                )],
                kind: InterfaceKind::VirtualBridge,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "vEthernet (WSL)".to_string(),
                description: Some("Hyper-V Virtual Ethernet Adapter #2".to_string()),
                index: 3,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 25, 0, 1), 20).unwrap(),
                )],
                kind: InterfaceKind::VirtualBridge,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "vEthernet (DockerNAT)".to_string(),
                description: Some("Hyper-V Virtual Ethernet Adapter #3".to_string()),
                index: 4,
                is_up: true,
                addrs: vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 26, 0, 1), 20).unwrap(),
                )],
                kind: InterfaceKind::VirtualBridge,
                ..Default::default()
            }),
        ],
        Some("WLAN".to_string()),
    );

    let candidates: BTreeSet<SocketAddr> = [lan, veth1, veth2, veth3, public].into_iter().collect();
    let window = member_candidate_window(&candidates, 4, [0, 0], Some(&state), None);
    assert!(
        window.contains(&lan),
        "Round 1 must keep default-route physical LAN candidate: {window:?}"
    );
    assert!(
        window.contains(&public),
        "Round 1 must include Public STUN candidate instead of starving it behind host-only vEthernet switches: {window:?}"
    );
}

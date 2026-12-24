//! Candidate selection and retry state for ordinary UDP on one member connection.

use std::{net::IpAddr, time::Duration};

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
    // Verified peer addresses that were actually observed in the peer's
    // advertised list; only withdrawing one of these should wake repair when
    // another verified direct path in this family is already live.
    advertised_verified: BTreeSet<SocketAddr>,
    // Bounded count of QNT exchange rounds attempted while upgrading toward
    // PrivateLan (e.g. from Public, HairpinPublic, Overlay, or direct TCP).
    private_lan_exchange_attempts: u8,
}

const SECONDARY_CLOSED_COOLDOWN: Duration = Duration::from_secs(60);
/// Bounded number of periodic retries for `PrivateLan` probes, QNT exchanges,
/// and physical-bypass `PoolSocket` probes while no `PrivateLan` UDP path is
/// healthy yet (e.g. when `Public`, `HairpinPublic`, `Overlay`, or direct TCP
/// connects first).
const PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS: u8 = 4;

#[derive(Debug, Default)]
pub(super) struct MemberUdpProbes {
    families: [FamilyProbes; 2],
    rotated_at: Option<Instant>,
    known_probes: FxHashMap<SocketAddr, Instant>,
    known_probe_attempts: FxHashMap<SocketAddr, u8>,
    // Bounded per-remote physical-bypass PoolSocket probe attempts (last attempt +
    // attempt count) in the current network epoch so a missed unpunched first shot
    // retries cleanly on the connection's reused pinned PoolSocket.
    #[cfg(not(wasm_browser))]
    physical_bypass_probes: FxHashMap<SocketAddr, (Instant, u8)>,
    // Recently closed secondary direct IP paths that were not admitted into the
    // balancing pool; suppress immediate re-probing to prevent 6s flapping loops.
    secondary_closed: FxHashMap<SocketAddr, Instant>,
    // Secondary direct IP remotes whose actual routed path scope mismatched the
    // selected primary (e.g. RFC1918 remote routed through an Overlay subnet
    // router). Suppressed while primary UDP is healthy until network_changed.
    scope_mismatched: BTreeSet<SocketAddr>,
    // At most one extra target for the current period of concurrent business.
    additional_direct: Option<SocketAddr>,
}

pub(super) struct DirectPaths {
    pub(super) ready: Vec<PathId>,
    pub(super) primary_scope: Option<AddressScope>,
    pub(super) good_udp: bool,
    pub(super) good_private_lan_udp: bool,
    pub(super) only_hairpin_public: bool,
    pub(super) healthy_tcp: bool,
    pub(super) best_tcp_scope: Option<AddressScope>,
    pub(super) verified: BTreeSet<SocketAddr>,
}

/// Inputs held constant while the actor applies one reevaluation.
pub(super) struct ProbeConditions<'a> {
    pub(super) direct: &'a DirectPaths,
    pub(super) interfaces: Option<&'a InterfaceState>,
    pub(super) peer_ip: Option<IpAddr>,
    #[cfg(not(wasm_browser))]
    pub(super) physical_bypass_locals: &'a BTreeSet<SocketAddr>,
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

    fn is_physical_bypass_local(&self, addr: &SocketAddr) -> bool {
        #[cfg(not(wasm_browser))]
        {
            self.physical_bypass_locals.contains(addr)
        }
        #[cfg(wasm_browser)]
        {
            let _ = addr;
            false
        }
    }

    fn can_balance_candidate(&self, addr: &SocketAddr) -> bool {
        if !self.can_probe(addr) {
            return false;
        }
        let candidate_scope = scope_with_state(None, addr.ip(), self.interfaces);
        match self.direct.primary_scope {
            // Overlay primary never splits streams (`path_selection.rs`).
            Some(AddressScope::Overlay) => false,
            // Only candidates in the exact same AddressScope can join the split pool.
            Some(primary_scope) => candidate_scope == Some(primary_scope),
            // Primary is a non-UDP direct path (e.g. direct TCP): allow non-Overlay UDP.
            None => candidate_scope != Some(AddressScope::Overlay),
        }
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
        // Hairpin Public UDP must not suppress Overlay follow-up probing.
        if self.direct.only_hairpin_public
            && scope_with_state(None, addr.ip(), self.interfaces) == Some(AddressScope::Overlay)
        {
            return true;
        }
        // Same-scope or better-scope UDP upgrade over Direct TCP (paths.md / ADR 0026):
        // e.g. when Overlay TCP (`172.29`) is healthy, Overlay/Public/PrivateLan UDP
        // remains eligible to probe and upgrade it.
        if self.direct.healthy_tcp
            && !self.direct.good_udp
            && let Some(tcp_scope) = self.direct.best_tcp_scope
            && let Some(candidate_scope) = scope_with_state(None, addr.ip(), self.interfaces)
            && scope_tier_rank(candidate_scope) <= scope_tier_rank(tcp_scope)
        {
            return true;
        }
        self.adding_direct || !self.direct.healthy_tcp || self.refresh[usize::from(addr.is_ipv6())]
    }
}

pub(super) fn scope_tier_rank(scope: AddressScope) -> u8 {
    match scope {
        AddressScope::PrivateLan => 0,
        AddressScope::Public => 1,
        AddressScope::Overlay => 2,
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

pub(super) fn scope_with_routed_state(
    local_ip: Option<IpAddr>,
    pinned_interface_index: Option<u32>,
    ip: IpAddr,
    interfaces: Option<&InterfaceState>,
) -> Option<AddressScope> {
    match interfaces {
        Some(state) => state.classify_routed_path_scope(local_ip, pinned_interface_index, ip),
        None => classify_ip_scope(ip),
    }
}

impl MemberUdpProbes {
    pub(super) fn peer_added(&mut self, address: SocketAddr) {
        self.known_probes.remove(&address);
        self.known_probe_attempts.remove(&address);
        #[cfg(not(wasm_browser))]
        self.physical_bypass_probes.remove(&address);
        self.secondary_closed.remove(&address);
        self.scope_mismatched.remove(&address);
        let family = &mut self.families[usize::from(address.is_ipv6())];
        if family
            .last_exchange
            .as_ref()
            .is_some_and(|last| !last.remote_candidates.contains(&address))
        {
            family.private_lan_exchange_attempts = 0;
        }
        family.refresh_peers.insert(address);
    }

    pub(super) fn peer_removed(&mut self, address: &SocketAddr) {
        self.known_probes.remove(address);
        self.known_probe_attempts.remove(address);
        #[cfg(not(wasm_browser))]
        self.physical_bypass_probes.remove(address);
        self.secondary_closed.remove(address);
        self.scope_mismatched.remove(address);
        self.families[usize::from(address.is_ipv6())]
            .refresh_peers
            .remove(address);
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn has_physical_bypass_attempts_remaining(&self, remote: &SocketAddr) -> bool {
        self.physical_bypass_probes
            .get(remote)
            .is_none_or(|(_, attempts)| *attempts < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS)
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn can_attempt_physical_bypass(&self, remote: &SocketAddr, now: Instant) -> bool {
        match self.physical_bypass_probes.get(remote) {
            None => true,
            Some((last, attempts)) => {
                *attempts < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS
                    && now.saturating_duration_since(*last) >= HOLEPUNCH_ATTEMPTS_INTERVAL
            }
        }
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn record_physical_bypass_attempt(&mut self, remote: SocketAddr, now: Instant) {
        let entry = self
            .physical_bypass_probes
            .entry(remote)
            .or_insert((now, 0));
        entry.0 = now;
        entry.1 = entry.1.saturating_add(1);
    }

    /// Re-enables bounded `PrivateLan` / physical-bypass probing for `remote` when a
    /// sibling connection to the same peer actually validates a `PrivateLan` path to
    /// `remote` (proving any router pinhole / physical LAN route to `remote` is live).
    pub(super) fn notify_sibling_private_lan_established(&mut self, remote: SocketAddr) {
        self.secondary_closed.remove(&remote);
        self.scope_mismatched.remove(&remote);
        self.known_probes.remove(&remote);
        self.known_probe_attempts.remove(&remote);
        #[cfg(not(wasm_browser))]
        self.physical_bypass_probes.remove(&remote);
        let family = usize::from(remote.is_ipv6());
        self.families[family].private_lan_exchange_attempts = 0;
    }

    pub(super) fn secondary_closed(
        &mut self,
        address: SocketAddr,
        scope_mismatch: bool,
        now: Instant,
    ) {
        self.secondary_closed.insert(address, now);
        if scope_mismatch {
            self.scope_mismatched.insert(address);
        }
        if self.additional_direct == Some(address) {
            self.additional_direct = None;
        }
    }

    pub(super) fn network_changed(&mut self, changed: [bool; 2], valid: &HashSet<SocketAddr>) {
        self.known_probes
            .retain(|addr, _| valid.contains(addr) || !changed[usize::from(addr.is_ipv6())]);
        self.known_probe_attempts
            .retain(|addr, _| valid.contains(addr) || !changed[usize::from(addr.is_ipv6())]);
        #[cfg(not(wasm_browser))]
        self.physical_bypass_probes
            .retain(|addr, _| !changed[usize::from(addr.is_ipv6())]);
        self.secondary_closed
            .retain(|addr, _| !changed[usize::from(addr.is_ipv6())]);
        self.scope_mismatched
            .retain(|addr| !changed[usize::from(addr.is_ipv6())]);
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
                family.advertised_verified.clear();
                family.private_lan_exchange_attempts = 0;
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
            let can_attempt = self.known_probe_attempts.get(addr).copied().unwrap_or(0)
                < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS;
            let suppressed_secondary = update.direct.good_udp
                && !update.direct.only_hairpin_public
                && (self.secondary_closed.contains_key(addr)
                    || self.scope_mismatched.contains(addr));
            if update.is_private_lan(addr)
                && update.allowed(addr, true)
                && !suppressed_secondary
                && can_attempt
            {
                pending[usize::from(addr.is_ipv6())] = true;
            }
        }
        #[cfg(not(wasm_browser))]
        for addr in input
            .known_unverified
            .iter()
            .chain(update.direct.verified.iter())
        {
            let family = usize::from(addr.is_ipv6());
            if !pending[family]
                && !update.paused[family]
                && input.policy.permits(transports::Addr::Ip(*addr))
                && update.interfaces.is_some_and(|ifs| {
                    ifs.physical_bypass_for_tunnel_routed_private(*addr).is_some()
                })
                && self.has_physical_bypass_attempts_remaining(addr)
            {
                pending[family] = true;
            }
        }
        if input.is_server {
            // Server must still advertise its PrivateLan local candidates (including
            // any connection-owned physical-bypass PoolSocket) even if Public,
            // Overlay UDP, or direct TCP came up first.
            for addr in input.local_all {
                if update.is_private_local(addr)
                    && update.allowed(addr, true)
                    && !input.announced.contains(addr)
                    && (!self.recently_probed(addr.is_ipv6(), update.now, |_| true)
                        || update.is_physical_bypass_local(addr))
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
                    let bypass_needed = {
                        #[cfg(not(wasm_browser))]
                        {
                            update.interfaces.is_some_and(|ifs| {
                                ifs.physical_bypass_for_tunnel_routed_private(*addr).is_some()
                            }) && self.has_physical_bypass_attempts_remaining(addr)
                        }
                        #[cfg(wasm_browser)]
                        {
                            false
                        }
                    };
                    addr.is_ipv6() == ipv6
                        && update.is_private_lan(addr)
                        && input.policy.permits(transports::Addr::Ip(*addr))
                        && (!update.direct.verified.contains(addr) || bypass_needed)
                })
                .collect();
            let last = self.families[family].last_exchange.as_ref();
            let covered_by_last = last.is_some_and(|last| {
                local_private.is_subset(&last.local_candidates)
                    && remote_private.is_subset(&last.remote_candidates)
            });
            let upgrade_retry_remaining = !remote_private.is_empty()
                && self.families[family].private_lan_exchange_attempts
                    < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS;
            if (!covered_by_last && (!remote_private.is_empty() || last.is_none()))
                || upgrade_retry_remaining
            {
                pending[family] = true;
            }
        }
        pending
    }

    /// Reports per-family (`[ipv4, ipv6]`) whether `Overlay` follow-up work is still
    /// pending while the connection's only healthy UDP path is a NAT-hairpin `Public` path.
    pub(super) fn pending_overlay_followup_families(
        &self,
        input: &PrivateLanRoundInput<'_>,
        update: &ProbeConditions<'_>,
    ) -> [bool; 2] {
        if !update.direct.only_hairpin_public {
            return [false, false];
        }
        let mut pending = [false, false];
        for addr in input.known_unverified {
            if scope_with_state(None, addr.ip(), update.interfaces) == Some(AddressScope::Overlay)
                && update.allowed(addr, false)
                && !self.known_probes.contains_key(addr)
            {
                pending[usize::from(addr.is_ipv6())] = true;
            }
        }
        if input.is_server {
            for addr in input.local_all {
                if scope_with_state(Some(addr.ip()), addr.ip(), update.interfaces)
                    == Some(AddressScope::Overlay)
                    && update.allowed(addr, false)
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
            let remote_overlay: BTreeSet<_> = advertised_remote
                .iter()
                .copied()
                .filter(|addr| {
                    addr.is_ipv6() == ipv6
                        && scope_with_state(None, addr.ip(), update.interfaces)
                            == Some(AddressScope::Overlay)
                        && input.policy.permits(transports::Addr::Ip(*addr))
                        && !update.direct.verified.contains(addr)
                })
                .collect();
            if remote_overlay.is_empty() {
                continue;
            }
            let last = self.families[family].last_exchange.as_ref();
            let covered_by_last =
                last.is_some_and(|last| remote_overlay.is_subset(&last.remote_candidates));
            if !covered_by_last {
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
            let has_verified = verified.iter().any(in_family);
            if has_verified {
                family.network_refresh = false;
            }
            if !verified.is_disjoint(&family.refresh_peers) {
                family.refresh_peers.clear();
            }
            if let Some(addresses) = advertised {
                for addr in addresses {
                    if in_family(addr) && verified.contains(addr) {
                        family.advertised_verified.insert(*addr);
                    }
                }
                family
                    .advertised_verified
                    .retain(|addr| verified.contains(addr) || addresses.contains(addr));
            }
            // While the peer still has a live verified binding in this family
            // and has not withdrawn any previously-advertised verified binding
            // (which also covers NAT-translated verified paths such as WSL2
            // host NAT or symmetric NAT whose mapped port never appears in
            // `advertised`), additional peer addresses belong to normal path
            // balancing rather than continuous repair.
            let withdrew_advertised_verified = advertised.is_some_and(|addresses| {
                family
                    .advertised_verified
                    .iter()
                    .any(|addr| verified.contains(addr) && !addresses.contains(addr))
            });
            let verified_still_live = has_verified && !withdrew_advertised_verified;
            let peer_refresh = !family.refresh_peers.is_empty() && !verified_still_live;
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
        self.secondary_closed.retain(|_, closed_at| {
            update.now.saturating_duration_since(*closed_at) < SECONDARY_CLOSED_COOLDOWN
        });
        if let Some(previous) = self.additional_direct
            && ((!known.contains(&previous) && !self.known_probes.contains_key(&previous))
                || self.secondary_closed.contains_key(&previous)
                || self.scope_mismatched.contains(&previous)
                || !update.can_balance_candidate(&previous)
                || self
                    .known_probes
                    .get(&previous)
                    .is_some_and(|last| update.now - *last >= HOLEPUNCH_ATTEMPTS_INTERVAL))
        {
            self.additional_direct = None;
        }
        let probe_rank = |addr: &SocketAddr| {
            netwatch::interfaces::candidate_priority_key(*addr, update.interfaces, update.peer_ip)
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
                    .filter(|addr| {
                        update.can_balance_candidate(addr)
                            && !self.secondary_closed.contains_key(addr)
                            && !self.scope_mismatched.contains(addr)
                    })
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
                let candidate_scope = scope_with_state(None, addr.ip(), update.interfaces);
                let overlay_followup = update.direct.only_hairpin_public
                    && candidate_scope == Some(AddressScope::Overlay);
                let direct_scope_followup = !update.direct.good_udp
                    && matches!(
                        candidate_scope,
                        Some(AddressScope::Public | AddressScope::Overlay)
                    );
                let wanted = if balancing {
                    additional == Some(*addr)
                } else {
                    explicit.contains(addr)
                        || update.refresh[usize::from(addr.is_ipv6())]
                        || update.paused.contains(&true)
                        || private_lan_followup
                        || overlay_followup
                        || direct_scope_followup
                };
                // Whenever no PrivateLan UDP path is healthy yet (including non-hairpin
                // Public under a full-tunnel corporate VPN, hairpin Public, Overlay, or
                // direct TCP), allow bounded periodic retries for PrivateLan candidates so
                // a missed unpunched first probe or late peer punch still upgrades to LAN.
                // Overlay and same-scope TCP->UDP follow-ups stay one-shot.
                let private_lan_upgrade_retry = private_lan_followup
                    && self
                        .known_probe_attempts
                        .get(addr)
                        .copied()
                        .unwrap_or(0)
                        < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS;
                let allow_retry_for_addr = if private_lan_upgrade_retry {
                    true
                } else if (private_lan_followup || overlay_followup || direct_scope_followup)
                    && (update.direct.good_udp || update.direct.healthy_tcp)
                    && !update.refresh[usize::from(addr.is_ipv6())]
                {
                    false
                } else {
                    may_retry
                };
                let suppressed_secondary = update.direct.good_udp
                    && !update.direct.only_hairpin_public
                    && (self.secondary_closed.contains_key(addr)
                        || self.scope_mismatched.contains(addr));
                wanted
                    && !suppressed_secondary
                    && update.allowed(addr, is_private_lan)
                    && self.known_probes.get(addr).is_none_or(|last| {
                        allow_retry_for_addr && update.now - *last >= HOLEPUNCH_ATTEMPTS_INTERVAL
                    })
            })
            .collect()
    }

    pub(super) fn probe_started(&mut self, remote: SocketAddr, now: Instant, balancing: bool) {
        self.known_probes.insert(remote, now);
        let attempts = self.known_probe_attempts.entry(remote).or_insert(0);
        *attempts = attempts.saturating_add(1);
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
                let overlay_needed = update.direct.only_hairpin_public
                    && scope_with_state(Some(addr.ip()), addr.ip(), update.interfaces)
                        == Some(AddressScope::Overlay);
                announced.contains(addr)
                    || ((!self.recently_probed(addr.is_ipv6(), update.now, |_| true)
                        || update.is_physical_bypass_local(addr))
                        && update.allowed(addr, private)
                        && (verified.is_empty()
                            || update.refresh[usize::from(addr.is_ipv6())]
                            || private_lan_needed
                            || overlay_needed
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
            && !update.direct.only_hairpin_public
            && !update.refresh[family]
            && !update.adding_direct
            && (update.direct.good_udp
                || (update.direct.healthy_tcp
                    && update
                        .direct
                        .best_tcp_scope
                        .is_none_or(|scope| scope == AddressScope::PrivateLan)));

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
        let has_bypass_remote_needing_upgrade = {
            #[cfg(not(wasm_browser))]
            {
                !update.direct.good_private_lan_udp
                    && remote_candidates.iter().any(|addr| {
                        update.interfaces.is_some_and(|ifs| {
                            ifs.physical_bypass_for_tunnel_routed_private(*addr).is_some()
                        }) && self.has_physical_bypass_attempts_remaining(addr)
                    })
            }
            #[cfg(wasm_browser)]
            {
                false
            }
        };
        let has_unverified_private_remote = remote_candidates
            .iter()
            .any(|addr| update.is_private_lan(addr) && !verified.contains(addr));
        let needs_private_lan_exchange = (!update.direct.good_private_lan_udp
            || update.direct.only_hairpin_public)
            && (!remote_candidates.is_subset(verified)
                || has_bypass_remote_needing_upgrade
                || (only_private_lan
                    && last
                        .is_none_or(|last| !local_candidates.is_subset(&last.local_candidates))));
        let has_physical_bypass_local = local_candidates
            .iter()
            .any(|addr| update.is_physical_bypass_local(addr));

        if (!has_physical_bypass_local
            && self.recently_probed(ipv6, update.now, |addr| {
                let private = update.is_private_lan(addr);
                update.allowed(addr, private) && (!only_private_lan || private)
            }))
            || (!verified.is_empty()
                && !needs_private_lan_exchange
                && remote_candidates.is_subset(verified)
                && !known.iter().any(|addr| addr.is_ipv6() == ipv6))
        {
            return None;
        }
        let private_lan_retry_due = !update.direct.good_private_lan_udp
            && (has_unverified_private_remote || has_bypass_remote_needing_upgrade)
            && self.families[family].private_lan_exchange_attempts
                < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS;
        let hairpin_retry_due = update.direct.only_hairpin_public
            && !remote_candidates.is_subset(verified)
            && self.families[family].private_lan_exchange_attempts
                < PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS;
        let retry_due = private_lan_retry_due || hairpin_retry_due;
        if last.is_some_and(|last| {
            local_candidates.is_subset(&last.local_candidates)
                && remote_candidates.is_subset(&last.remote_candidates)
                && (if retry_due {
                    update.now - last.when < HOLEPUNCH_ATTEMPTS_INTERVAL
                } else {
                    update.direct.good_udp
                        || update.direct.healthy_tcp
                        || update.now - last.when < HOLEPUNCH_ATTEMPTS_INTERVAL
                })
        }) {
            return None;
        }
        Some(HolepunchAttempt {
            when: update.now,
            local_candidates,
            remote_candidates,
        })
    }

    pub(super) fn exchange_started(
        &mut self,
        ipv6: bool,
        attempt: HolepunchAttempt,
        count_private_lan_upgrade: bool,
    ) {
        let family = &mut self.families[usize::from(ipv6)];
        family.last_exchange = Some(attempt);
        if count_private_lan_upgrade {
            family.private_lan_exchange_attempts =
                family.private_lan_exchange_attempts.saturating_add(1);
        }
    }
}

/// Give higher-priority scopes (`PrivateLan (same-subnet / physical) -> Public -> Overlay -> off-subnet VirtualBridge / off-subnet private`)
/// first claim on QNT's negotiated window, balancing IPv4/IPv6 with rotation within each tier.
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
        let (bucket, _, _, _, _) =
            netwatch::interfaces::candidate_priority_key(addr, interfaces, peer_ip);
        let bucket = usize::from(bucket).min(tiers.len() - 1);
        tiers[bucket][usize::from(addr.is_ipv6())].push(addr);
    }
    for [v4, v6] in &mut tiers {
        v4.sort_by_key(|addr| {
            netwatch::interfaces::candidate_priority_key(*addr, interfaces, peer_ip)
        });
        v6.sort_by_key(|addr| {
            netwatch::interfaces::candidate_priority_key(*addr, interfaces, peer_ip)
        });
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

    // 1. Probing order is PrivateLan (physical / same-subnet) -> Public -> Overlay -> off-subnet virtual bridge.
    let known_all = BTreeSet::from([overlay, wg_overlay, public, docker_bridge, private_lan]);
    let empty_direct = DirectPaths {
        ready: Vec::new(),
        primary_scope: None,
        good_udp: false,
        good_private_lan_udp: false,
        only_hairpin_public: false,
        healthy_tcp: false,
        best_tcp_scope: None,
        verified: BTreeSet::new(),
    };
    let no_bypass = BTreeSet::new();
    let cond_all = ProbeConditions {
        direct: &empty_direct,
        interfaces: Some(&wg_state),
        peer_ip: None,
        physical_bypass_locals: &no_bypass,
        refresh: [false, false],
        adding_direct: false,
        paused: [false, false],
        now,
    };
    let mut probes = MemberUdpProbes::default();
    let ordered = probes.known_targets(&known_all, &known_all, false, &cond_all);
    assert_eq!(ordered[0], private_lan);
    assert_eq!(ordered[1], public);
    assert!(ordered[2..4].contains(&overlay) && ordered[2..4].contains(&wg_overlay));
    assert_eq!(ordered[4], docker_bridge);

    // 2. Direct TCP already healthy: PrivateLan UDP MUST still be probed; Overlay/wg0 MUST NOT.
    let known_lan = BTreeSet::from([private_lan]);
    let local_all = BTreeSet::from([local_private, local_overlay]);
    let policy = MemberPathPolicy::new(None, |_| true);
    let tcp_first = DirectPaths {
        ready: vec![PathId::ZERO],
        primary_scope: None,
        good_udp: false,
        good_private_lan_udp: false,
        only_hairpin_public: false,
        healthy_tcp: true,
        best_tcp_scope: None,
        verified: BTreeSet::new(),
    };
    let cond_tcp = ProbeConditions {
        direct: &tcp_first,
        interfaces: Some(&wg_state),
        peer_ip: Some(private_lan.ip()),
        physical_bypass_locals: &no_bypass,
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
            primary_scope: Some(AddressScope::Overlay),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([verified_overlay]),
        };
        let cond_overlay = ProbeConditions {
            direct: &overlay_first,
            interfaces: Some(&wg_state),
            peer_ip: Some(private_lan.ip()),
            physical_bypass_locals: &no_bypass,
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
        primary_scope: None,
        good_udp: true,
        good_private_lan_udp: true,
        only_hairpin_public: false,
        healthy_tcp: false,
        best_tcp_scope: None,
        verified: BTreeSet::new(),
    };
    let t0 = Instant::now();
    let no_bypass = BTreeSet::new();
    let make_cond = |now| ProbeConditions {
        direct: &direct,
        interfaces: None,
        peer_ip: None,
        physical_bypass_locals: &no_bypass,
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

    #[cfg(not(wasm_browser))]
    #[test]
    fn balancing_skips_cross_scope_overlay_and_respects_secondary_close_cooldown() {
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let overlay = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 10, 8)), 58489);
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 58489);
        let lan_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 90)), 58489);
        let known = BTreeSet::from([overlay, public, lan_b]);
        let explicit = BTreeSet::new();
        let t0 = Instant::now();

        // Primary is PrivateLan: only same-scope PrivateLan candidate is eligible for balancing;
        // Overlay and Public must never be probed for balancing.
        let lan_primary = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::PrivateLan),
            good_udp: true,
            good_private_lan_udp: true,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::new(),
        };
        let no_bypass = BTreeSet::new();
        macro_rules! make_cond {
            ($direct:expr, $now:expr) => {
                ProbeConditions {
                    direct: $direct,
                    interfaces: None,
                    peer_ip: None,
                    physical_bypass_locals: &no_bypass,
                    refresh: [false, false],
                    adding_direct: true,
                    paused: [false, false],
                    now: $now,
                }
            };
        }

        let mut probes = MemberUdpProbes::default();
        assert_eq!(
            probes.known_targets(&BTreeSet::from([overlay, public]), &explicit, true, &make_cond!(&lan_primary, t0)),
            Vec::<SocketAddr>::new()
        );
        assert_eq!(
            probes.known_targets(&known, &explicit, true, &make_cond!(&lan_primary, t0)),
            vec![lan_b]
        );
        probes.probe_started(lan_b, t0, true);

        // If close_secondary_ip closes lan_b after 6s, do not immediately re-probe it.
        let t_close = t0 + Duration::from_secs(6);
        probes.secondary_closed(lan_b, false, t_close);
        assert!(
            probes
                .known_targets(&known, &explicit, true, &make_cond!(&lan_primary, t_close + Duration::from_millis(20)))
                .is_empty()
        );
        // After cooldown expires, lan_b becomes eligible again.
        assert_eq!(
            probes.known_targets(
                &known,
                &explicit,
                true,
                &make_cond!(&lan_primary, t_close + SECONDARY_CLOSED_COOLDOWN)
            ),
            vec![lan_b]
        );

        // Overlay primary never triggers balancing probes.
        let overlay_primary = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::Overlay),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::new(),
        };
        let mut probes_ov = MemberUdpProbes::default();
        assert!(
            probes_ov
                .known_targets(&known, &explicit, true, &make_cond!(&overlay_primary, t0))
                .is_empty()
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn refresh_needed_handles_nat_translated_verified_path_and_wakes_on_withdrawal() {
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let mut probes = MemberUdpProbes::default();
        let local = BTreeSet::from([SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 6)), 5000)]);
        let wsl_advertised = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5)), 43395);
        let wsl_nat_verified = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 89)), 43395);
        probes.peer_added(wsl_advertised);

        // Verified path is NAT-translated (never appeared in advertised); must NOT spin peer_refresh.
        let verified = BTreeSet::from([wsl_nat_verified]);
        assert_eq!(
            probes.refresh_needed(&verified, &local, Some(&[wsl_advertised])),
            [false, false]
        );

        // If the NAT-translated verified path disappears, peer_refresh wakes immediately.
        assert_eq!(
            probes.refresh_needed(&BTreeSet::new(), &local, Some(&[wsl_advertised])),
            [true, false]
        );

        // For an advertised verified binding, withdrawing it still wakes peer_refresh.
        let mut probes2 = MemberUdpProbes::default();
        let old_adv = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 89)), 4000);
        let new_adv = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 90)), 4000);
        probes2.peer_added(old_adv);
        let v_old = BTreeSet::from([old_adv]);
        assert_eq!(
            probes2.refresh_needed(&v_old, &local, Some(&[old_adv])),
            [false, false]
        );
        probes2.peer_added(new_adv);
        assert_eq!(
            probes2.refresh_needed(&v_old, &local, Some(&[old_adv, new_adv])),
            [false, false]
        );
        // Peer withdraws old_adv -> wakes repair immediately.
        assert_eq!(
            probes2.refresh_needed(&v_old, &local, Some(&[new_adv])),
            [true, false]
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn scope_mismatched_secondary_close_suppresses_reprobe_until_primary_fails_or_network_changes() {
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let subnet_router_remote =
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5)), 43395);
        let known = BTreeSet::from([subnet_router_remote]);
        let explicit = BTreeSet::from([subnet_router_remote]);
        let healthy_primary = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::PrivateLan),
            good_udp: true,
            good_private_lan_udp: true,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::new(),
        };
        let failed_primary = DirectPaths {
            ready: vec![],
            primary_scope: None,
            good_udp: false,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::new(),
        };
        let t0 = Instant::now();
        let mut probes = MemberUdpProbes::default();
        probes.secondary_closed(subnet_router_remote, true, t0);

        let no_bypass = BTreeSet::new();
        macro_rules! make_cond {
            ($direct:expr, $now:expr) => {
                ProbeConditions {
                    direct: $direct,
                    interfaces: None,
                    peer_ip: None,
                    physical_bypass_locals: &no_bypass,
                    refresh: [true, false],
                    adding_direct: false,
                    paused: [false, false],
                    now: $now,
                }
            };
        }
        // Even past cooldown and with refresh=true, mismatched-scope remote is suppressed while good_udp=true.
        let t_later = t0 + SECONDARY_CLOSED_COOLDOWN + Duration::from_secs(30);
        assert!(
            probes
                .known_targets(&known, &explicit, false, &make_cond!(&healthy_primary, t_later))
                .is_empty()
        );
        // If primary UDP fails (good_udp=false), failover immediately re-enables it.
        assert_eq!(
            probes.known_targets(&known, &explicit, false, &make_cond!(&failed_primary, t_later)),
            vec![subnet_router_remote]
        );
        // On network_changed, scope_mismatched is cleared.
        probes.network_changed([true, false], &HashSet::new());
        assert_eq!(
            probes.known_targets(&known, &explicit, false, &make_cond!(&healthy_primary, t_later)),
            vec![subnet_router_remote]
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn overlay_tcp_allows_same_scope_overlay_udp_upgrade_once() {
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State as InterfaceState,
        };
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let vpn_local = Ipv4Addr::new(172, 29, 195, 110);
        let vpn_remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 29, 211, 72)), 54000);
        let state = InterfaceState::from_interfaces(
            vec![Interface::from_spec(InterfaceSpec {
                name: "Ethernet 2".to_string(),
                description: Some("Cisco AnyConnect Virtual Miniport".to_string()),
                index: 20,
                is_up: true,
                addrs: vec![IpNet::V4(Ipv4Net::new(vpn_local, 16).unwrap())],
                kind: InterfaceKind::Tunnel,
                ..Default::default()
            })],
            None,
        );
        let overlay_tcp = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: None,
            good_udp: false,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: true,
            best_tcp_scope: Some(AddressScope::Overlay),
            verified: BTreeSet::new(),
        };
        let t0 = Instant::now();
        let no_bypass = BTreeSet::new();
        let cond = ProbeConditions {
            direct: &overlay_tcp,
            interfaces: Some(&state),
            peer_ip: None,
            physical_bypass_locals: &no_bypass,
            refresh: [false, false],
            adding_direct: false,
            paused: [false, false],
            now: t0,
        };
        assert!(cond.can_probe(&vpn_remote));
        let mut probes = MemberUdpProbes::default();
        let known = BTreeSet::from([vpn_remote]);
        // Even when not in `explicit`, Overlay UDP candidate is probed once to upgrade Overlay TCP.
        assert_eq!(
            probes.known_targets(&known, &BTreeSet::new(), false, &cond),
            vec![vpn_remote]
        );
        probes.probe_started(vpn_remote, t0, false);
        // After one probe round while Overlay TCP is healthy, do not spin indefinitely if UDP is blocked.
        let cond_later = ProbeConditions {
            now: t0 + HOLEPUNCH_ATTEMPTS_INTERVAL + Duration::from_secs(1),
            ..cond
        };
        assert!(
            probes
                .known_targets(&known, &BTreeSet::new(), false, &cond_later)
                .is_empty()
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn hairpin_public_keeps_overlay_private_lan_retries_and_enhanced_fallback_active() {
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State as InterfaceState,
        };
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let wifi_ip = Ipv4Addr::new(192, 168, 5, 165);
        let ts_ip = Ipv4Addr::new(100, 64, 0, 1);
        let state = InterfaceState::from_interfaces(
            vec![
                Interface::from_spec(InterfaceSpec {
                    name: "Wi-Fi".to_string(),
                    index: 5,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(wifi_ip, 24).unwrap())],
                    kind: InterfaceKind::Regular,
                    is_default_route: true,
                    ..Default::default()
                }),
                Interface::from_spec(InterfaceSpec {
                    name: "Tailscale".to_string(),
                    index: 12,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(ts_ip, 10).unwrap())],
                    kind: InterfaceKind::Tunnel,
                    ..Default::default()
                }),
            ],
            Some("Wi-Fi".to_string()),
        );

        let local_lan = SocketAddr::new(IpAddr::V4(wifi_ip), 5000);
        let local_overlay = SocketAddr::new(IpAddr::V4(ts_ip), 5000);
        let local_all = BTreeSet::from([local_lan, local_overlay]);

        let hairpin_public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(111, 199, 104, 226)), 2465);
        let peer_lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5)), 54018);
        let peer_overlay = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)), 54018);
        let known = BTreeSet::from([peer_lan, peer_overlay]);
        let advertised = [hairpin_public, peer_lan, peer_overlay];
        let policy = MemberPathPolicy::new(None, |_| true);

        let hairpin_direct = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::Public),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: true,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([hairpin_public]),
        };
        let t0 = Instant::now();
        let no_bypass = BTreeSet::new();
        macro_rules! make_cond {
            ($direct:expr, $now:expr) => {
                ProbeConditions {
                    direct: $direct,
                    interfaces: Some(&state),
                    peer_ip: Some(peer_lan.ip()),
                    physical_bypass_locals: &no_bypass,
                    refresh: [false, false],
                    adding_direct: false,
                    paused: [false, false],
                    now: $now,
                }
            };
        }
        let client_input = PrivateLanRoundInput {
            is_server: false,
            local_all: &local_all,
            announced: &[],
            known_unverified: &known,
            advertised_remote: Some(&advertised),
            policy: &policy,
        };

        let mut probes = MemberUdpProbes::default();
        let cond0 = make_cond!(&hairpin_direct, t0);

        // 1. Both PrivateLan and Overlay follow-up stay pending under hairpin Public.
        assert_eq!(
            probes.pending_private_lan_families(&client_input, &cond0),
            [true, false]
        );
        assert_eq!(
            probes.pending_overlay_followup_families(&client_input, &cond0),
            [true, false]
        );
        let targets0 = probes.known_targets(&known, &BTreeSet::new(), false, &cond0);
        assert!(targets0.contains(&peer_lan));
        assert!(targets0.contains(&peer_overlay));
        probes.probe_started(peer_lan, t0, false);
        probes.probe_started(peer_overlay, t0, false);

        // 2. PrivateLan retries periodically up to PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS (4),
        //    while Overlay does not spin past its first shot.
        for round in 1..PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS {
            let t = t0 + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(round);
            let cond = make_cond!(&hairpin_direct, t);
            assert_eq!(
                probes.pending_private_lan_families(&client_input, &cond),
                [true, false]
            );
            let targets = probes.known_targets(&known, &BTreeSet::new(), false, &cond);
            assert_eq!(targets, vec![peer_lan]);
            probes.probe_started(peer_lan, t, false);
        }
        // After 4 total shots, PrivateLan known_targets retry stops cleanly.
        let t_exhausted =
            t0 + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS);
        assert!(
            probes
                .known_targets(
                    &known,
                    &BTreeSet::new(),
                    false,
                    &make_cond!(&hairpin_direct, t_exhausted),
                )
                .is_empty()
        );

        // 3. next_exchange includes BOTH PrivateLan and Overlay (not restricted to private-only)
        //    and retries up to PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS rounds.
        let mut ex_probes = MemberUdpProbes::default();
        for round in 0..PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS {
            let t = t0 + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(round);
            let attempt = ex_probes
                .next_exchange(
                    false,
                    &local_all,
                    &advertised,
                    &known,
                    &policy,
                    &make_cond!(&hairpin_direct, t),
                )
                .expect("hairpin Public must keep PrivateLan + Overlay exchange active");
            assert!(attempt.remote_candidates.contains(&peer_lan));
            assert!(attempt.remote_candidates.contains(&peer_overlay));
            ex_probes.exchange_started(false, attempt, true);
        }
        // After LOCAL_PROBE_GRACE, enhanced_fallback stays active while still on hairpin Public.
        let t_after_grace = t0
            + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS)
            + LOCAL_PROBE_GRACE;
        assert_eq!(
            ex_probes.enhanced_fallback([true, false], t_after_grace),
            [true, false]
        );

        // 4. Once a non-hairpin PrivateLan path validates, hairpin follow-up stops immediately.
        let lan_validated = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::PrivateLan),
            good_udp: true,
            good_private_lan_udp: true,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([hairpin_public, peer_lan]),
        };
        let cond_lan = make_cond!(&lan_validated, t_after_grace);
        assert_eq!(
            probes.pending_private_lan_families(&client_input, &cond_lan),
            [false, false]
        );
        assert_eq!(
            probes.pending_overlay_followup_families(&client_input, &cond_lan),
            [false, false]
        );

        // 5. Once a non-hairpin Public path validates, Overlay follow-up stops immediately.
        let non_hairpin_public = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::Public),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([hairpin_public]),
        };
        let cond_pub = make_cond!(&non_hairpin_public, t_after_grace);
        assert_eq!(
            probes.pending_overlay_followup_families(&client_input, &cond_pub),
            [false, false]
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn non_hairpin_public_under_corporate_vpn_upgrades_to_late_private_lan_via_physical_bypass() {
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State as InterfaceState,
        };
        use std::net::{IpAddr, Ipv4Addr};
        use super::*;

        let wifi_ip = Ipv4Addr::new(192, 168, 5, 165);
        let ts_ip = Ipv4Addr::new(100, 64, 10, 8);
        let corp_vpn_ip = Ipv4Addr::new(172, 29, 195, 110);
        let state = InterfaceState::from_interfaces(
            vec![
                Interface::from_spec(InterfaceSpec {
                    name: "Wi-Fi".to_string(),
                    index: 5,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(wifi_ip, 24).unwrap())],
                    kind: InterfaceKind::Regular,
                    is_default_route: true,
                    ..Default::default()
                }),
                Interface::from_spec(InterfaceSpec {
                    name: "Tailscale".to_string(),
                    index: 44,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(ts_ip, 10).unwrap())],
                    kind: InterfaceKind::Tunnel,
                    ..Default::default()
                }),
                Interface::from_spec(InterfaceSpec {
                    name: "Cisco AnyConnect".to_string(),
                    index: 20,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(corp_vpn_ip, 16).unwrap())],
                    kind: InterfaceKind::Tunnel,
                    ..Default::default()
                }),
            ],
            Some("Wi-Fi".to_string()),
        );

        let local_primary = SocketAddr::new(IpAddr::V4(wifi_ip), 5000);
        let local_bypass = SocketAddr::new(IpAddr::V4(wifi_ip), 59123);
        let local_overlay = SocketAddr::new(IpAddr::V4(ts_ip), 5000);
        let local_all = BTreeSet::from([local_primary, local_bypass, local_overlay]);
        let bypass_locals = BTreeSet::from([local_bypass]);

        // Full-tunnel corporate VPN gives a different reflexive IP from MAIN's home WAN IP,
        // so MAIN's Public path is non-hairpin (`only_hairpin_public: false`).
        let peer_public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(111, 199, 104, 226)), 2465);
        let peer_lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5)), 54018);
        let peer_lan_late = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 4, 6)), 54019);
        let peer_overlay = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)), 54018);
        let policy = MemberPathPolicy::new(None, |_| true);

        let non_hairpin_public = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::Public),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([peer_public]),
        };
        let t0 = Instant::now();
        macro_rules! make_cond {
            ($direct:expr, $now:expr) => {
                ProbeConditions {
                    direct: $direct,
                    interfaces: Some(&state),
                    peer_ip: Some(peer_lan.ip()),
                    physical_bypass_locals: &bypass_locals,
                    refresh: [false, false],
                    adding_direct: false,
                    paused: [false, false],
                    now: $now,
                }
            };
        }

        let known = BTreeSet::from([peer_lan, peer_overlay]);
        let advertised = [peer_public, peer_lan, peer_overlay];
        let client_input = PrivateLanRoundInput {
            is_server: false,
            local_all: &local_all,
            announced: &[local_primary],
            known_unverified: &known,
            advertised_remote: Some(&advertised),
            policy: &policy,
        };

        let mut probes = MemberUdpProbes::default();
        let cond0 = make_cond!(&non_hairpin_public, t0);

        // 1. Non-hairpin Public keeps Overlay suppressed while PrivateLan stays pending.
        assert_eq!(
            probes.pending_overlay_followup_families(&client_input, &cond0),
            [false, false]
        );
        assert_eq!(
            probes.pending_private_lan_families(&client_input, &cond0),
            [true, false]
        );

        // 2. Client probes PrivateLan (never Overlay), AND next_exchange fires immediately
        //    on the same tick without waiting behind recently_probed because a physical-bypass
        //    local port is ready to be advertised in REACH_OUT!
        for round in 0..PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS {
            let t = t0 + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(round);
            let cond = make_cond!(&non_hairpin_public, t);
            assert_eq!(
                probes.known_targets(&known, &BTreeSet::new(), false, &cond),
                vec![peer_lan]
            );
            probes.probe_started(peer_lan, t, false);
            assert!(probes.can_attempt_physical_bypass(&peer_lan, t));
            probes.record_physical_bypass_attempt(peer_lan, t);

            let attempt = probes
                .next_exchange(false, &local_all, &advertised, &known, &policy, &cond)
                .expect("PrivateLan QNT exchange must run and advertise physical-bypass port");
            assert!(attempt.local_candidates.contains(&local_bypass));
            assert!(!attempt.local_candidates.contains(&local_overlay));
            assert_eq!(attempt.remote_candidates, BTreeSet::from([peer_lan]));
            probes.exchange_started(false, attempt, true);
        }

        // 3. After 4 bounded retries, PrivateLan probing, QNT exchange, and physical-bypass stop cleanly.
        let t_exhausted =
            t0 + HOLEPUNCH_ATTEMPTS_INTERVAL * u32::from(PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS);
        let cond_ex = make_cond!(&non_hairpin_public, t_exhausted);
        assert!(
            probes
                .known_targets(&known, &BTreeSet::new(), false, &cond_ex)
                .is_empty()
        );
        assert!(!probes.can_attempt_physical_bypass(&peer_lan, t_exhausted));
        assert!(
            probes
                .next_exchange(false, &local_all, &advertised, &known, &policy, &cond_ex)
                .is_none()
        );

        // 4. Late-arriving new PrivateLan candidate resets exchange budget and probes cleanly.
        probes.peer_added(peer_lan_late);
        let known_late = BTreeSet::from([peer_lan, peer_lan_late, peer_overlay]);
        let adv_late = [peer_public, peer_lan, peer_lan_late, peer_overlay];
        assert!(probes.can_attempt_physical_bypass(&peer_lan_late, t_exhausted));
        assert_eq!(
            probes.known_targets(&known_late, &BTreeSet::new(), false, &cond_ex),
            vec![peer_lan_late]
        );
        let late_attempt = probes
            .next_exchange(false, &local_all, &adv_late, &known_late, &policy, &cond_ex)
            .expect("late PrivateLan candidate must trigger fresh QNT REACH_OUT");
        assert!(late_attempt.local_candidates.contains(&local_bypass));
        assert!(late_attempt.remote_candidates.contains(&peer_lan_late));
        assert!(!late_attempt.remote_candidates.contains(&peer_overlay));

        // 5. Server side immediately advertises the physical-bypass port even right after probe_started.
        let srv_input = PrivateLanRoundInput {
            is_server: true,
            local_all: &local_all,
            announced: &[local_primary],
            known_unverified: &BTreeSet::new(),
            advertised_remote: None,
            policy: &policy,
        };
        let mut srv_probes = MemberUdpProbes::default();
        srv_probes.probe_started(peer_lan, t0, false);
        assert_eq!(
            srv_probes.pending_private_lan_families(&srv_input, &cond0),
            [true, false]
        );
        let srv_ads = srv_probes.server_advertisements(local_all.clone(), &[local_primary], &cond0);
        assert!(srv_ads.contains(&local_bypass));
        assert!(!srv_ads.contains(&local_overlay));

        // 6. When a sibling connection (e.g. ControlSession) later establishes a real
        // PrivateLan path to `peer_lan` after our 4 initial attempts were exhausted
        // (and even after an unpinned Overlay path to `peer_lan` was secondary-closed),
        // `notify_sibling_private_lan_established` re-enables bounded PrivateLan probing.
        probes.secondary_closed(peer_lan, true, t_exhausted);
        assert!(!probes.has_physical_bypass_attempts_remaining(&peer_lan));
        probes.notify_sibling_private_lan_established(peer_lan);
        assert!(probes.has_physical_bypass_attempts_remaining(&peer_lan));
        assert!(probes.can_attempt_physical_bypass(&peer_lan, t_exhausted));
        assert_eq!(
            probes.known_targets(
                &known,
                &BTreeSet::new(),
                false,
                &make_cond!(&non_hairpin_public, t_exhausted)
            ),
            vec![peer_lan]
        );

        // 7. Once PrivateLan validates, all follow-up stops immediately.
        let lan_ready = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::PrivateLan),
            good_udp: true,
            good_private_lan_udp: true,
            only_hairpin_public: false,
            healthy_tcp: false,
            best_tcp_scope: None,
            verified: BTreeSet::from([peer_public, peer_lan]),
        };
        assert_eq!(
            probes.pending_private_lan_families(&client_input, &make_cond!(&lan_ready, t_exhausted)),
            [false, false]
        );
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

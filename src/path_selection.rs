//! Connection quality and explicit preference within the already qualified paths.
use iroh::endpoint::transports::{
    ConnectionPathSelector, FourTuple, PathSelection, PathSelectionContext,
};
use n0_future::time::Instant;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Preferences rank permitted paths; resource disables always remain decisive.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum PathPreference {
    #[default]
    Quality,
    PreferDirect,
    PreferRelay,
}

/// Bounded reevaluation of existing paths, separate from discovery/probe budgets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathSelectionPolicy {
    pub preference: PathPreference,
    /// One reevaluation per connection at this interval, without catch-up bursts.
    pub reevaluation_interval_ms: u64,
}
impl Default for PathSelectionPolicy {
    fn default() -> Self {
        Self {
            preference: PathPreference::Quality,
            reevaluation_interval_ms: 1000,
        }
    }
}
impl PathSelectionPolicy {
    /// Native builders pass actual RTC installation, rather than feature support.
    pub(crate) fn selector_with_native_rtc(
        &self,
        rtc_installed: bool,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        let carriers = CarrierClasses::native(rtc_installed);
        self.selector_with_carriers(carriers)
    }

    pub(crate) fn selector_with_carriers(
        &self,
        carriers: CarrierClasses,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        if !(250..=30_000).contains(&self.reevaluation_interval_ms) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path reevaluation interval must be 250..=30000 milliseconds",
            ));
        }
        Ok(Arc::new(QualityPathSelector {
            policy: self.clone(),
            carriers,
            member_memory: Mutex::new(MemberFusionMemory::default()),
        }))
    }
}

/// Kinds of installed custom carriers, never permission for an address or M.
/// The selector receives only paths already qualified by iroh for that M.
#[derive(Clone, Debug, Default)]
pub(crate) struct CarrierClasses {
    direct: Arc<[u64]>,
    relay: Arc<[u64]>,
}

/// Kind of data carrier observed on a member session.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberPathKind {
    Direct,
    Relay,
}

impl CarrierClasses {
    pub(crate) fn new(
        direct: impl IntoIterator<Item = u64>,
        relay: impl IntoIterator<Item = u64>,
    ) -> Self {
        Self {
            direct: direct.into_iter().collect(),
            relay: relay.into_iter().collect(),
        }
    }

    pub(crate) fn native(rtc_installed: bool) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let carriers = Self::new(
            [crate::tcp_transport::DATA_TRANSPORT_ID],
            [crate::member_transport::DATA_TRANSPORT_ID],
        );
        #[cfg(target_arch = "wasm32")]
        let carriers = Self::default();
        #[cfg(all(not(target_arch = "wasm32"), feature = "rtc-probe"))]
        {
            let mut carriers = carriers;
            if rtc_installed {
                carriers.direct = carriers
                    .direct
                    .iter()
                    .copied()
                    .chain([crate::rtc_transport::TRANSPORT_ID])
                    .collect();
            }
            carriers
        }
        #[cfg(any(target_arch = "wasm32", not(feature = "rtc-probe")))]
        {
            let _ = rtc_installed;
            carriers
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn classify(&self, address: &iroh::TransportAddr) -> Option<MemberPathKind> {
        match address {
            iroh::TransportAddr::Ip(_) => Some(MemberPathKind::Direct),
            iroh::TransportAddr::Relay(_) => Some(MemberPathKind::Relay),
            iroh::TransportAddr::Custom(addr) if self.direct.contains(&addr.id()) => {
                Some(MemberPathKind::Direct)
            }
            iroh::TransportAddr::Custom(addr) if self.relay.contains(&addr.id()) => {
                Some(MemberPathKind::Relay)
            }
            _ => None,
        }
    }

    fn tier(&self, path: &FourTuple, preference: PathPreference) -> u8 {
        match preference {
            PathPreference::Quality => 0,
            PathPreference::PreferDirect => u8::from(
                !(path.is_ip()
                    || matches!(path, FourTuple::Custom { remote, .. } if self.direct.contains(&remote.id()))),
            ),
            PathPreference::PreferRelay => u8::from(!self.is_relay(path)),
        }
    }

    fn is_relay(&self, path: &FourTuple) -> bool {
        path.is_relay()
            || matches!(path, FourTuple::Custom { remote, .. } if self.relay.contains(&remote.id()))
    }
}

/// The score uses measured RTT after carrier preference, with unchanged jitter
/// hysteresis. Keeping this value separate makes the same rule testable without
/// constructing or authorizing a synthetic connection path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct PathScore(u8, Duration);
impl PathScore {
    pub(crate) fn new(
        path: &FourTuple,
        rtt: Duration,
        preference: PathPreference,
        carriers: &CarrierClasses,
    ) -> Self {
        Self(carriers.tier(path, preference), rtt)
    }

    pub(crate) fn should_replace(self, current: Option<Self>) -> bool {
        current.is_none_or(|old| {
            self.0 < old.0
                || (self.0 == old.0 && self.1.saturating_add(Duration::from_millis(5)) <= old.1)
        })
    }
}

#[derive(Debug)]
struct QualityPathSelector {
    policy: PathSelectionPolicy,
    carriers: CarrierClasses,
    member_memory: Mutex<MemberFusionMemory>,
}
impl ConnectionPathSelector for QualityPathSelector {
    fn reevaluation_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(self.policy.reevaluation_interval_ms))
    }

    fn uses_path_health(&self) -> bool {
        true
    }

    fn select(&self, context: &PathSelectionContext<'_>) -> PathSelection {
        if context.is_member_fusion() {
            return self.select_member_fusion(context);
        }
        let mut best = None;
        let mut best_confirmed = None;
        let mut current = None;
        let mut current_suspect = false;
        for path in context.paths() {
            let is_current = context.is_current(&path);
            if path.is_suspect() {
                current_suspect |= is_current;
                continue;
            }
            let Some(stats) = path.stats() else { continue };
            let key = PathScore::new(
                path.network_path(),
                stats.rtt,
                self.policy.preference,
                &self.carriers,
            );
            if is_current {
                current = Some(key);
            }
            if context.has_fresh_ack(&stats)
                && best_confirmed
                    .as_ref()
                    .is_none_or(|(_, previous)| key < *previous)
            {
                best_confirmed = Some((path.clone(), key));
            }
            if best.as_ref().is_none_or(|(_, previous)| key < *previous) {
                best = Some((path, key));
            }
        }
        let mut selection = PathSelection::none();
        if current_suspect {
            if let Some((path, _)) = best_confirmed {
                selection.set(&path);
            }
            return selection;
        }
        if let Some((path, key)) = best {
            // Keep iroh's five-millisecond hysteresis against jitter. Relay is
            // equal to direct by default; an explicit preference changes tiers.
            if key.should_replace(current) {
                selection.set(&path);
            }
        }
        selection
    }
}

const IPV6_RTT_ADVANTAGE_NS: i128 = Duration::from_millis(3).as_nanos() as i128;
const PRIVATE_SCOPE_TIE_NS: i128 = Duration::from_millis(10).as_nanos() as i128;
const BASELINE_UPGRADE_MIN_DIFF: Duration = Duration::from_millis(20);
const BASELINE_UPGRADE_UP_DELAY: Duration = Duration::from_secs(5);
const STREAM_PATH_MIN_MARGIN: Duration = Duration::from_millis(15);
const DEGRADATION_SAMPLE_MIN_INTERVAL: Duration = Duration::from_millis(800);
const DEGRADATION_SUSTAINED_TICKS: u8 = 3;
const DEGRADATION_MIN_TX_DATAGRAMS: u64 = 20;
const DEGRADATION_MIN_LOST_PACKETS: u64 = 10;
const DEGRADATION_LOSS_NUMERATOR: u64 = 20; // >= 5% loss (delta_lost * 20 >= delta_tx)
const DEGRADATION_BLOAT_FLOOR: Duration = Duration::from_millis(200);
const DEGRADATION_BLOAT_PEER_MARGIN: Duration = Duration::from_millis(100);
const DEGRADATION_BASE_BACKOFF: Duration = Duration::from_secs(30);
const DEGRADATION_MAX_BACKOFF: Duration = Duration::from_secs(300);
const DEGRADATION_CLEAN_RESET_AFTER: Duration = Duration::from_secs(300);
const CONNECTION_MEMORY_IDLE_PRUNE: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
struct MemberFusionMemory {
    connections: HashMap<usize, ConnectionMemory>,
}

#[derive(Debug)]
struct ConnectionMemory {
    last_seen: Instant,
    network_generation: u64,
    known_direct_ids: BTreeSet<u32>,
    paths: HashMap<u32, PathMemory>,
    upgrade_candidate: Option<(u32, Instant)>,
}

impl ConnectionMemory {
    fn new(now: Instant, network_generation: u64) -> Self {
        Self {
            last_seen: now,
            network_generation,
            known_direct_ids: BTreeSet::new(),
            paths: HashMap::new(),
            upgrade_candidate: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PathMemory {
    last_seen: Instant,
    prev_tx: u64,
    prev_lost: u64,
    prev_genuine_congestion: u64,
    prev_pto: u32,
    last_sample_at: Instant,
    bad_streak: u8,
    degraded_until: Option<Instant>,
    degrade_count: u8,
    clean_since: Option<Instant>,
}

impl PathMemory {
    fn from_candidate(candidate: &MemberCandidate, now: Instant) -> Self {
        Self {
            last_seen: now,
            prev_tx: candidate.tx_datagrams,
            prev_lost: candidate.lost_packets,
            prev_genuine_congestion: candidate.genuine_congestion_events,
            prev_pto: candidate.pto_count,
            last_sample_at: now,
            bad_streak: 0,
            degraded_until: None,
            degrade_count: 0,
            clean_since: Some(now),
        }
    }

    fn is_degraded(&self, now: Instant) -> bool {
        self.degraded_until.is_some_and(|until| now < until)
    }

    fn clear_degraded(&mut self, now: Instant) {
        self.bad_streak = 0;
        self.degraded_until = None;
        self.degrade_count = 0;
        self.clean_since = Some(now);
    }

    fn mark_degraded(&mut self, now: Instant) {
        self.degrade_count = self.degrade_count.saturating_add(1).min(5);
        let multiplier = 1u32 << (self.degrade_count - 1);
        let backoff = DEGRADATION_BASE_BACKOFF
            .saturating_mul(multiplier)
            .min(DEGRADATION_MAX_BACKOFF);
        self.degraded_until = Some(now + backoff);
        self.bad_streak = 0;
        self.clean_since = None;
    }
}

#[derive(Debug, Clone)]
struct MemberCandidate {
    index: usize,
    path_id: u32,
    tier: u8,
    is_current: bool,
    is_suspect: bool,
    is_direct: bool,
    is_tcp: bool,
    address_scope: Option<iroh::AddressScope>,
    remote_ip: Option<IpAddr>,
    rtt: Duration,
    baseline_rtt: Duration,
    biased_baseline_ns: i128,
    tx_datagrams: u64,
    lost_packets: u64,
    genuine_congestion_events: u64,
    pto_count: u32,
}

impl MemberCandidate {
    fn is_private_lan(&self) -> bool {
        self.address_scope == Some(iroh::AddressScope::PrivateLan)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MemberDecision {
    switch_to: Option<usize>,
    stream_indices: Vec<usize>,
}

fn member_remote_socket_addr(path: &FourTuple) -> (Option<SocketAddr>, bool) {
    if let iroh::endpoint::transports::Addr::Ip(sa) = path.remote() {
        return (Some(sa), false);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let FourTuple::Custom { remote, .. } = path
        && let Ok(sa) = crate::tcp_transport::TcpTransport::socket_addr(remote)
    {
        return (Some(sa), true);
    }
    (None, false)
}

fn baseline_upgrade_margin(current_baseline: Duration) -> Duration {
    let pct_30 = current_baseline.saturating_mul(30) / 100;
    BASELINE_UPGRADE_MIN_DIFF.max(pct_30)
}

fn compare_initial_candidates(a: &MemberCandidate, b: &MemberCandidate) -> std::cmp::Ordering {
    if a.tier != b.tier {
        return a.tier.cmp(&b.tier);
    }
    if a.is_direct && b.is_direct && a.address_scope != b.address_scope {
        let diff = (a.biased_baseline_ns - b.biased_baseline_ns).abs();
        if diff <= PRIVATE_SCOPE_TIE_NS
            && let (Some(sa), Some(sb)) = (a.address_scope, b.address_scope)
        {
            return sa.cmp(&sb);
        }
    }
    a.biased_baseline_ns
        .cmp(&b.biased_baseline_ns)
        .then_with(|| b.is_tcp.cmp(&a.is_tcp))
        .then_with(|| a.path_id.cmp(&b.path_id))
}

fn evaluate_member_fusion(
    memory: &mut MemberFusionMemory,
    conn_id: usize,
    network_generation: u64,
    now: Instant,
    candidates: &[MemberCandidate],
) -> MemberDecision {
    memory.connections.retain(|id, entry| {
        *id == conn_id
            || now.saturating_duration_since(entry.last_seen) < CONNECTION_MEMORY_IDLE_PRUNE
    });
    let conn = memory
        .connections
        .entry(conn_id)
        .or_insert_with(|| ConnectionMemory::new(now, network_generation));
    conn.last_seen = now;

    // Detect real access-network or topology changes (network_change_generation bumped or a
    // brand-new direct PathId appeared) and immediately clear stale per-path degradation
    // backoffs. Do NOT treat an already-known idle path aging out of `has_fresh_ack` as a
    // topology change or delete its backoff state while it is still degraded/recent.
    let live_ids: BTreeSet<u32> = candidates.iter().map(|c| c.path_id).collect();
    let live_direct_ids: BTreeSet<u32> = candidates
        .iter()
        .filter(|c| c.is_direct)
        .map(|c| c.path_id)
        .collect();
    let new_direct_appeared = !conn.known_direct_ids.is_empty()
        && live_direct_ids
            .iter()
            .any(|id| !conn.known_direct_ids.contains(id));
    let topology_changed = network_generation != conn.network_generation || new_direct_appeared;
    conn.network_generation = network_generation;
    if topology_changed {
        for entry in conn.paths.values_mut() {
            entry.clear_degraded(now);
        }
    }
    conn.paths.retain(|id, entry| {
        live_ids.contains(id)
            || entry.is_degraded(now)
            || now.saturating_duration_since(entry.last_seen) < CONNECTION_MEMORY_IDLE_PRUNE
    });
    conn.known_direct_ids
        .retain(|id| live_direct_ids.contains(id) || conn.paths.contains_key(id));
    conn.known_direct_ids.extend(live_direct_ids);

    for c in candidates {
        let entry = conn
            .paths
            .entry(c.path_id)
            .or_insert_with(|| PathMemory::from_candidate(c, now));
        entry.last_seen = now;
        if let Some(until) = entry.degraded_until
            && now >= until
        {
            entry.degraded_until = None;
            entry.clean_since = Some(now);
        }
    }

    // Update active-load degradation state on the current direct path only.
    if let Some(current) = candidates.iter().find(|c| c.is_current && !c.is_suspect) {
        let best_peer_rtt = candidates
            .iter()
            .filter(|c| {
                c.path_id != current.path_id && !c.is_suspect && c.tier == current.tier
            })
            .map(|c| c.rtt)
            .min();
        if let Some(entry) = conn.paths.get_mut(&current.path_id)
            && now.saturating_duration_since(entry.last_sample_at)
                >= DEGRADATION_SAMPLE_MIN_INTERVAL
        {
            let delta_tx = current.tx_datagrams.saturating_sub(entry.prev_tx);
            let delta_lost = current.lost_packets.saturating_sub(entry.prev_lost);
            let delta_genuine_cong = current
                .genuine_congestion_events
                .saturating_sub(entry.prev_genuine_congestion);
            let delta_pto = current.pto_count.saturating_sub(entry.prev_pto);

            entry.prev_tx = current.tx_datagrams;
            entry.prev_lost = current.lost_packets;
            entry.prev_genuine_congestion = current.genuine_congestion_events;
            entry.prev_pto = current.pto_count;
            entry.last_sample_at = now;

            if current.is_direct {
                if delta_pto >= 3 {
                    // Hard PTO burst: zero extra wait, immediately demote so traffic escapes.
                    entry.mark_degraded(now);
                } else if delta_tx >= DEGRADATION_MIN_TX_DATAGRAMS || delta_pto >= 2 {
                    let severe_loss = delta_lost >= DEGRADATION_MIN_LOST_PACKETS
                        && delta_lost.saturating_mul(DEGRADATION_LOSS_NUMERATOR) >= delta_tx
                        && (delta_genuine_cong >= 2 || delta_pto >= 1);
                    let pto_stall = delta_pto >= 2;
                    let extreme_bloat = current.rtt >= DEGRADATION_BLOAT_FLOOR
                        && current.rtt >= current.baseline_rtt.saturating_mul(4)
                        && best_peer_rtt.is_some_and(|peer_rtt| {
                            peer_rtt.saturating_add(DEGRADATION_BLOAT_PEER_MARGIN) <= current.rtt
                        });

                    if severe_loss || pto_stall || extreme_bloat {
                        entry.bad_streak = entry.bad_streak.saturating_add(1);
                        entry.clean_since = None;
                        if entry.bad_streak >= DEGRADATION_SUSTAINED_TICKS {
                            entry.mark_degraded(now);
                        }
                    } else {
                        entry.bad_streak = 0;
                        let clean_since = *entry.clean_since.get_or_insert(now);
                        if !entry.is_degraded(now)
                            && entry.degrade_count > 0
                            && now.saturating_duration_since(clean_since)
                                >= DEGRADATION_CLEAN_RESET_AFTER
                        {
                            entry.degrade_count = 0;
                        }
                    }
                }
            }
        }
    }

    let healthy: Vec<&MemberCandidate> = candidates.iter().filter(|c| !c.is_suspect).collect();
    if healthy.is_empty() {
        conn.upgrade_candidate = None;
        return MemberDecision::default();
    }

    let is_degraded = |c: &MemberCandidate| {
        conn.paths
            .get(&c.path_id)
            .is_some_and(|entry| entry.is_degraded(now))
    };

    let best = healthy
        .iter()
        .copied()
        .min_by(|a, b| {
            a.tier
                .cmp(&b.tier)
                .then_with(|| is_degraded(a).cmp(&is_degraded(b)))
                .then_with(|| compare_initial_candidates(a, b))
        })
        .expect("healthy is non-empty");

    let current_healthy = healthy.iter().copied().find(|c| c.is_current);
    let mut decision = MemberDecision::default();

    match current_healthy {
        // Case 1: no current path or current is suspect -> 0-cooldown immediate failover.
        None => {
            conn.upgrade_candidate = None;
            decision.switch_to = Some(best.index);
        }
        // Case 2: cross-tier upgrade (e.g. relay -> direct) -> 0-cooldown immediate switch.
        Some(current) if best.tier < current.tier => {
            conn.upgrade_candidate = None;
            decision.switch_to = Some(best.index);
        }
        // Case 3: current path is degraded and a non-degraded same-tier path exists -> 0-cooldown escape.
        Some(current)
            if best.tier == current.tier
                && is_degraded(current)
                && !is_degraded(best)
                && best.path_id != current.path_id =>
        {
            conn.upgrade_candidate = None;
            decision.switch_to = Some(best.index);
        }
        // Case 4: both current and best are healthy, non-degraded, same tier.
        // Never compare loaded sRTT; only upgrade on a large unloaded min_rtt (or LAN vs hairpin)
        // advantage that persists across BASELINE_UPGRADE_UP_DELAY.
        Some(current)
            if best.tier == current.tier
                && !is_degraded(current)
                && !is_degraded(best)
                && best.path_id != current.path_id =>
        {
            let margin_ns = baseline_upgrade_margin(current.baseline_rtt).as_nanos() as i128;
            let lan_over_hairpin = best.is_direct
                && current.is_direct
                && best.is_private_lan()
                && !current.is_private_lan()
                && best.biased_baseline_ns
                    <= current.biased_baseline_ns.saturating_add(PRIVATE_SCOPE_TIE_NS);
            let major_baseline_win =
                best.biased_baseline_ns.saturating_add(margin_ns) <= current.biased_baseline_ns;

            if lan_over_hairpin || major_baseline_win {
                let since = match conn.upgrade_candidate {
                    Some((id, since)) if id == best.path_id => since,
                    _ => {
                        conn.upgrade_candidate = Some((best.path_id, now));
                        now
                    }
                };
                if now.saturating_duration_since(since) >= BASELINE_UPGRADE_UP_DELAY {
                    conn.upgrade_candidate = None;
                    decision.switch_to = Some(best.index);
                }
            } else {
                conn.upgrade_candidate = None;
            }
        }
        Some(_) => {
            conn.upgrade_candidate = None;
        }
    }

    // Build stream_paths for per-stream distribution: decoupled from loaded sRTT.
    let effective = decision
        .switch_to
        .map(|idx| &candidates[idx])
        .or(current_healthy)
        .unwrap_or(best);
    if effective.is_direct && effective.tier == best.tier {
        let has_healthy_private = healthy
            .iter()
            .any(|c| c.is_direct && c.tier == effective.tier && !is_degraded(c) && c.is_private_lan());
        let mut eligible: Vec<&MemberCandidate> = healthy
            .iter()
            .copied()
            .filter(|c| {
                c.is_direct
                    && c.tier == effective.tier
                    && c.is_tcp == effective.is_tcp
                    && !is_degraded(c)
                    && (!has_healthy_private || c.is_private_lan())
            })
            .collect();
        eligible.sort_unstable_by(|a, b| compare_initial_candidates(a, b));
        if let Some(anchor) = eligible.first().copied() {
            let best_baseline_ns = anchor.biased_baseline_ns;
            let margin_ns = (STREAM_PATH_MIN_MARGIN.as_nanos() as i128)
                .max(best_baseline_ns.max(0) / 2);
            let mut seen_ips: Vec<IpAddr> = Vec::new();
            // Always place the effective selected path first if eligible.
            if eligible.iter().any(|c| c.path_id == effective.path_id) {
                decision.stream_indices.push(effective.index);
                if let Some(ip) = effective.remote_ip {
                    seen_ips.push(ip.to_canonical());
                }
            }
            for c in eligible {
                if c.path_id == effective.path_id {
                    continue;
                }
                if c.biased_baseline_ns > best_baseline_ns.saturating_add(margin_ns) {
                    continue;
                }
                // Deduplicate same remote IP (e.g. UDP + TCP on the exact same LAN IP)
                // so a single-NIC LAN pair keeps TCP as zero-cooldown standby without
                // splitting flows onto QUIC-over-TCP over the same bottleneck.
                if let Some(ip) = c.remote_ip {
                    let canonical = ip.to_canonical();
                    if seen_ips.contains(&canonical) {
                        continue;
                    }
                    seen_ips.push(canonical);
                }
                decision.stream_indices.push(c.index);
            }
        }
    }

    decision
}

impl QualityPathSelector {
    fn select_member_fusion(&self, context: &PathSelectionContext<'_>) -> PathSelection {
        let mut psds = Vec::new();
        let mut candidates = Vec::new();
        let mut conn_id = 0usize;

        for psd in context.paths() {
            let Some(stats) = psd.stats() else {
                continue;
            };
            let network_path = psd.network_path();
            let tier = match self.policy.preference {
                PathPreference::Quality => u8::from(self.carriers.is_relay(network_path)),
                preference => self.carriers.tier(network_path, preference),
            };
            let (remote_sa, is_tcp) = member_remote_socket_addr(network_path);
            let remote_ip = remote_sa.map(|sa| sa.ip());
            let is_ipv6 = remote_ip.is_some_and(|ip| ip.is_ipv6());
            let address_scope = remote_ip.and_then(|ip| context.classify_ip_scope(ip));
            let is_direct = !self.carriers.is_relay(network_path);
            let baseline_rtt = stats.min_rtt.unwrap_or(stats.rtt);
            let biased_baseline_ns = (baseline_rtt.as_nanos() as i128)
                .saturating_sub(if is_ipv6 { IPV6_RTT_ADVANTAGE_NS } else { 0 });
            let (cid, path_id) = psd
                .member_path_key()
                .unwrap_or((0, candidates.len() as u32));
            if cid != 0 {
                conn_id = cid;
            }
            let index = psds.len();
            psds.push(psd);
            candidates.push(MemberCandidate {
                index,
                path_id,
                tier,
                is_current: context.is_current(&psds[index]),
                is_suspect: psds[index].is_suspect(),
                is_direct,
                is_tcp,
                address_scope,
                remote_ip,
                rtt: stats.rtt,
                baseline_rtt,
                biased_baseline_ns,
                tx_datagrams: stats.udp_tx.datagrams,
                lost_packets: stats.lost_packets,
                genuine_congestion_events: stats
                    .congestion_events
                    .saturating_sub(stats.spurious_congestion_events),
                pto_count: stats.pto_count,
            });
        }

        let mut selection = PathSelection::none();
        if candidates.is_empty() {
            return selection;
        }
        let network_generation = context.member_network_generation();
        let decision = {
            let mut memory = self
                .member_memory
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let now = Instant::now();
            evaluate_member_fusion(&mut memory, conn_id, network_generation, now, &candidates)
        };
        if let Some(idx) = decision.switch_to {
            selection.set(&psds[idx]);
        }
        for idx in decision.stream_indices {
            selection.push_stream_path(&psds[idx]);
        }
        selection
    }
}

#[cfg(test)]
mod member_fusion_selector_tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn make_candidate(
        index: usize,
        path_id: u32,
        ip: IpAddr,
        is_tcp: bool,
        rtt_ms: u64,
        min_rtt_ms: u64,
    ) -> MemberCandidate {
        let baseline = Duration::from_millis(min_rtt_ms);
        MemberCandidate {
            index,
            path_id,
            tier: 0,
            is_current: false,
            is_suspect: false,
            is_direct: true,
            is_tcp,
            address_scope: iroh::address_scope::classify_ip_scope(ip),
            remote_ip: Some(ip),
            rtt: Duration::from_millis(rtt_ms),
            baseline_rtt: baseline,
            biased_baseline_ns: (baseline.as_nanos() as i128)
                .saturating_sub(if ip.is_ipv6() { IPV6_RTT_ADVANTAGE_NS } else { 0 }),
            tx_datagrams: 0,
            lost_packets: 0,
            genuine_congestion_events: 0,
            pto_count: 0,
        }
    }

    fn make_relay(index: usize, path_id: u32, rtt_ms: u64) -> MemberCandidate {
        let rtt = Duration::from_millis(rtt_ms);
        MemberCandidate {
            index,
            path_id,
            tier: 1,
            is_current: false,
            is_suspect: false,
            is_direct: false,
            is_tcp: false,
            address_scope: None,
            remote_ip: None,
            rtt,
            baseline_rtt: rtt,
            biased_baseline_ns: rtt.as_nanos() as i128,
            tx_datagrams: 0,
            lost_packets: 0,
            genuine_congestion_events: 0,
            pto_count: 0,
        }
    }

    #[test]
    fn relay_upgrades_to_direct_immediately_and_suspect_direct_fails_over_immediately() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));

        // Relay -> Direct: 0 cooldown, immediate switch.
        let mut relay = make_relay(0, 1, 20);
        relay.is_current = true;
        let direct = make_candidate(1, 3, lan, false, 45, 4);
        let d1 = evaluate_member_fusion(&mut mem, 1, 0, t0, &[relay.clone(), direct.clone()]);
        assert_eq!(d1.switch_to, Some(1));

        // Direct becomes suspect 100ms later -> 0 cooldown immediate failover to relay.
        let mut relay2 = make_relay(0, 1, 20);
        relay2.is_current = false;
        let mut direct2 = direct;
        direct2.is_current = true;
        direct2.is_suspect = true;
        let d2 = evaluate_member_fusion(
            &mut mem,
            1,
            0,
            t0 + Duration::from_millis(100),
            &[relay2, direct2],
        );
        assert_eq!(d2.switch_to, Some(0));
    }

    #[test]
    fn lan_loaded_rtt_does_not_flap_to_idle_tcp_or_public_hairpin() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let hairpin = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));

        let mut udp_lan = make_candidate(0, 0, lan, false, 48, 4);
        udp_lan.is_current = true;
        udp_lan.tx_datagrams = 50_000;
        let tcp_hairpin = make_candidate(1, 3, hairpin, true, 10, 5);
        let tcp_lan = make_candidate(2, 8, lan, true, 12, 4);

        for sec in 0..15u64 {
            udp_lan.tx_datagrams += 4_000;
            let d = evaluate_member_fusion(
                &mut mem,
                7,
                0,
                t0 + Duration::from_secs(sec),
                &[udp_lan.clone(), tcp_hairpin.clone(), tcp_lan.clone()],
            );
            assert_eq!(d.switch_to, None, "unexpected flap at sec {sec}");
            // stream_paths keeps LAN UDP and excludes both public hairpin and same-IP TCP.
            assert_eq!(d.stream_indices, vec![0]);
        }
    }

    #[test]
    fn public_udp_qos_throttling_escapes_to_direct_tcp_without_ping_pong() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 20));

        let mut udp = make_candidate(0, 10, pub_ip, false, 20, 20);
        udp.is_current = true;
        let tcp = make_candidate(1, 11, pub_ip, true, 22, 22);

        // Warm initial sample at t0.
        let d0 = evaluate_member_fusion(&mut mem, 9, 0, t0, &[udp.clone(), tcp.clone()]);
        assert_eq!(d0.switch_to, None);

        // 3 consecutive seconds of ISP UDP QoS policing (~10% loss + genuine congestion).
        let mut switched = None;
        for step in 1..=3u64 {
            udp.tx_datagrams += 500;
            udp.lost_packets += 50;
            udp.genuine_congestion_events += 5;
            udp.rtt = Duration::from_millis(85);
            let d = evaluate_member_fusion(
                &mut mem,
                9,
                0,
                t0 + Duration::from_secs(step),
                &[udp.clone(), tcp.clone()],
            );
            if step < 3 {
                assert_eq!(d.switch_to, None);
            } else {
                switched = d.switch_to;
            }
        }
        assert_eq!(switched, Some(1), "must escape throttled UDP to direct TCP");

        // Now traffic runs on TCP (loaded RTT 45ms) while throttled UDP goes idle (RTT 20ms).
        // Per-path backoff prevents flapping back to throttled UDP.
        let mut udp_idle = make_candidate(0, 10, pub_ip, false, 20, 20);
        udp_idle.is_current = false;
        let mut tcp_active = make_candidate(1, 11, pub_ip, true, 45, 22);
        tcp_active.is_current = true;
        tcp_active.tx_datagrams = 10_000;
        let d_hold = evaluate_member_fusion(
            &mut mem,
            9,
            0,
            t0 + Duration::from_secs(10),
            &[udp_idle.clone(), tcp_active.clone()],
        );
        assert_eq!(d_hold.switch_to, None);

        // If TCP itself later becomes suspect -> 0 global cooldown, immediately fails over!
        tcp_active.is_suspect = true;
        let d_failover = evaluate_member_fusion(
            &mut mem,
            9,
            0,
            t0 + Duration::from_secs(11),
            &[udp_idle, tcp_active],
        );
        assert_eq!(d_failover.switch_to, Some(0));
    }

    #[test]
    fn baseline_min_rtt_upgrade_requires_up_delay_and_dual_nic_keeps_stream_paths() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let wifi = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
        let eth = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 20));

        let mut p_wifi = make_candidate(0, 1, wifi, false, 45, 45);
        p_wifi.is_current = true;
        let p_eth = make_candidate(1, 2, eth, false, 1, 1);

        // At t=0 and t=4s: upDelay (5s) not yet reached.
        assert_eq!(
            evaluate_member_fusion(&mut mem, 12, 0, t0, &[p_wifi.clone(), p_eth.clone()]).switch_to,
            None
        );
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                12,
                0,
                t0 + Duration::from_secs(4),
                &[p_wifi.clone(), p_eth.clone()]
            )
            .switch_to,
            None
        );
        // At t=5s: cleanly upgrades to Ethernet.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                12,
                0,
                t0 + Duration::from_secs(5),
                &[p_wifi, p_eth]
            )
            .switch_to,
            Some(1)
        );

        // Two comparable distinct LAN NICs stay both eligible in stream_paths even when one is loaded.
        let mut nic1 = make_candidate(0, 10, wifi, false, 45, 3);
        nic1.is_current = true;
        let nic2 = make_candidate(1, 11, eth, false, 5, 4);
        let d_dual = evaluate_member_fusion(&mut mem, 13, 0, t0, &[nic1, nic2]);
        assert_eq!(d_dual.switch_to, None);
        assert_eq!(d_dual.stream_indices, vec![0, 1]);
    }

    #[test]
    fn degraded_backoff_survives_idle_fresh_ack_absence_and_clears_on_network_change() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 20));

        // UDP has much lower baseline RTT (5ms) than TCP (40ms), so once backoff is
        // cleared it qualifies for baseline upgrade after upDelay; while degraded it must not.
        let mut udp = make_candidate(0, 10, pub_ip, false, 5, 5);
        udp.is_current = true;
        let tcp = make_candidate(1, 11, pub_ip, true, 40, 40);

        assert_eq!(
            evaluate_member_fusion(&mut mem, 21, 0, t0, &[udp.clone(), tcp.clone()]).switch_to,
            None
        );
        // Hard PTO burst immediately marks UDP degraded (30s backoff) and escapes to TCP.
        udp.pto_count = 3;
        let d_escape = evaluate_member_fusion(
            &mut mem,
            21,
            0,
            t0 + Duration::from_secs(1),
            &[udp.clone(), tcp.clone()],
        );
        assert_eq!(d_escape.switch_to, Some(1));

        // 2s later, idle UDP drops out of context.paths() because has_fresh_ack expired.
        let mut tcp_active = make_candidate(0, 11, pub_ip, true, 40, 40);
        tcp_active.is_current = true;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                21,
                0,
                t0 + Duration::from_secs(3),
                &[tcp_active.clone()]
            )
            .switch_to,
            None
        );

        // Keepalive refreshes UDP ACK at t=5s and t=12s: backoff must still hold!
        let mut udp_idle = make_candidate(0, 10, pub_ip, false, 5, 5);
        udp_idle.is_current = false;
        let mut tcp_active_idx1 = make_candidate(1, 11, pub_ip, true, 40, 40);
        tcp_active_idx1.is_current = true;
        for sec in [5u64, 12] {
            let d = evaluate_member_fusion(
                &mut mem,
                21,
                0,
                t0 + Duration::from_secs(sec),
                &[udp_idle.clone(), tcp_active_idx1.clone()],
            );
            assert_eq!(d.switch_to, None, "backoff must survive idle absence at sec {sec}");
            assert_eq!(d.stream_indices, vec![1]);
        }

        // Access network change bumps network_generation -> immediately clears backoff!
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                21,
                1,
                t0 + Duration::from_secs(13),
                &[udp_idle.clone(), tcp_active_idx1.clone()],
            )
            .switch_to,
            None
        );
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                21,
                1,
                t0 + Duration::from_secs(18),
                &[udp_idle, tcp_active_idx1],
            )
            .switch_to,
            Some(0)
        );
    }

    #[test]
    fn udp_stream_paths_never_mix_tcp_carrier_and_exact_tie_prefers_tcp() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let v6 = IpAddr::V6("fe80::1".parse().unwrap());

        // Dual-stack LAN: IPv4 UDP is current; IPv6 TCP has a distinct IP and similar baseline.
        // stream_indices must stay UDP-only so QUIC-over-TCP is never mixed into UDP multi-stream.
        let mut udp_v4 = make_candidate(0, 1, v4, false, 4, 4);
        udp_v4.is_current = true;
        let tcp_v6 = make_candidate(1, 2, v6, true, 6, 6);
        let d = evaluate_member_fusion(&mut mem, 30, 0, t0, &[udp_v4, tcp_v6]);
        assert_eq!(d.switch_to, None);
        assert_eq!(d.stream_indices, vec![0]);

        // Initial selection on an exact tie (same tier, scope, biased baseline) prefers TCP
        // per docs/specs/network/paths.md.
        let udp_tie = make_candidate(0, 1, v4, false, 10, 10);
        let tcp_tie = make_candidate(1, 2, v4, true, 10, 10);
        let d_tie = evaluate_member_fusion(&mut mem, 31, 0, t0, &[udp_tie, tcp_tie]);
        assert_eq!(d_tie.switch_to, Some(1));
    }

    #[test]
    fn overlay_100_64_is_classified_as_overlay_and_loses_tie_to_private_lan_and_public() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let public_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 10));
        let overlay_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));

        let lan = make_candidate(0, 1, lan_ip, false, 5, 5);
        let public = make_candidate(1, 2, public_ip, false, 5, 5);
        let overlay = make_candidate(2, 3, overlay_ip, false, 5, 5);

        assert_eq!(lan.address_scope, Some(iroh::AddressScope::PrivateLan));
        assert_eq!(public.address_scope, Some(iroh::AddressScope::Public));
        assert_eq!(overlay.address_scope, Some(iroh::AddressScope::Overlay));

        // PrivateLan beats Overlay within tie window.
        let d1 = evaluate_member_fusion(&mut mem, 40, 0, t0, &[overlay.clone(), lan.clone()]);
        assert_eq!(d1.switch_to, Some(lan.index));

        // Public beats Overlay within tie window.
        let d2 = evaluate_member_fusion(&mut mem, 41, 0, t0, &[overlay.clone(), public.clone()]);
        assert_eq!(d2.switch_to, Some(public.index));

        // Current on Overlay stably upgrades to PrivateLan once PrivateLan appears.
        let mut overlay_cur = overlay;
        overlay_cur.is_current = true;
        let lan_new = make_candidate(1, 4, lan_ip, false, 6, 6);
        let d3 = evaluate_member_fusion(&mut mem, 42, 0, t0, &[overlay_cur.clone(), lan_new.clone()]);
        assert_eq!(d3.switch_to, None);
        let d4 = evaluate_member_fusion(
            &mut mem,
            42,
            0,
            t0 + BASELINE_UPGRADE_UP_DELAY + Duration::from_millis(1),
            &[overlay_cur, lan_new],
        );
        assert_eq!(d4.switch_to, Some(1));
    }
}

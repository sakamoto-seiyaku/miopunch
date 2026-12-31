//! Connection quality and explicit preference within the already qualified paths.
#[cfg(not(target_arch = "wasm32"))]
pub use miocube_types::links::MemberPathKind;

use iroh::endpoint::transports::{ConnectionPathSelector, PathSelection, PathSelectionContext};
use n0_future::time::Instant;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, hash_map::RandomState},
    hash::BuildHasher,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// The desktop rate controller counts raw events, including later corrections.
/// Compare samples only from the same path of the same connection.
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamCounters {
    pub lost_packets: u64,
    pub raw_congestion_events: u64,
}

impl StreamCounters {
    pub fn delta_since(self, previous: Self) -> u64 {
        let lost = self.lost_packets.saturating_sub(previous.lost_packets);
        let raw = self
            .raw_congestion_events
            .saturating_sub(previous.raw_congestion_events);
        lost.saturating_add(raw)
    }
}

/// Preferences rank permitted paths; resource disables always remain decisive.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum PathPreference {
    #[default]
    Quality,
    PreferDirect,
    PreferRelay,
}

/// Ordered data-relay table entry used to rank permitted relay candidates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelayPriorityEntry {
    /// Explicit member relay peer (`DataRelayRule::PreferredPeer`).
    PreferredPeer(iroh::EndpointId),
    /// Opportunistic ordinary member relay (`DataRelayRule::MemberOpportunistic`).
    MemberOpportunistic,
    /// Explicit external `iroh-relay` URL (`DataRelayRule::ExternalRelay`).
    ExternalRelay(iroh::RelayUrl),
    /// Group of equivalent regional external relays sharing a single rank
    /// (e.g. official n0 regional relays so RTT/geo selection decides among them).
    ExternalRelayGroup(Vec<iroh::RelayUrl>),
}

/// Explicit relay priority ordering derived from the user's `DataRelay` table.
///
/// Lower rank values have higher priority (`Some(0)` is highest). Unranked
/// fallback member relays and unranked external relays receive `None` and sort
/// after all ranked entries.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayPriorityPolicy {
    /// User-ordered preferred member relay peers (index 0 is highest priority).
    pub preferred_peers: Vec<iroh::EndpointId>,
    /// Unified table rank for each preferred member peer when interleaved with
    /// external relays in a single `DataRelay` table.
    pub preferred_peer_ranks: HashMap<iroh::EndpointId, u16>,
    /// Unified table rank for opportunistic ordinary member relays
    /// (`DataRelayRule::MemberOpportunistic`), ensuring P2 beats P3 when ranked above it.
    pub member_opportunistic_rank: Option<u16>,
    /// Unified table rank for each external `iroh-relay` URL.
    pub external_relay_ranks: HashMap<iroh::RelayUrl, u16>,
}

impl RelayPriorityPolicy {
    /// Build a relay priority policy from an ordered list of preferred member relay peers.
    pub fn with_preferred_peers(peers: impl IntoIterator<Item = iroh::EndpointId>) -> Self {
        let mut preferred_peers = Vec::new();
        let mut preferred_peer_ranks = HashMap::new();
        for peer in peers {
            if !preferred_peer_ranks.contains_key(&peer)
                && let Ok(rank) = u16::try_from(preferred_peers.len())
            {
                preferred_peer_ranks.insert(peer, rank);
                preferred_peers.push(peer);
            }
        }
        Self {
            preferred_peers,
            preferred_peer_ranks,
            member_opportunistic_rank: None,
            external_relay_ranks: HashMap::new(),
        }
    }

    /// Build a unified relay priority policy from an ordered `DataRelay` table
    /// containing interleaved `PreferredPeer`, `MemberOpportunistic`, and
    /// `ExternalRelay` / `ExternalRelayGroup` entries.
    pub fn from_ordered_relays(entries: impl IntoIterator<Item = RelayPriorityEntry>) -> Self {
        let mut preferred_peers = Vec::new();
        let mut preferred_peer_ranks = HashMap::new();
        let mut member_opportunistic_rank = None;
        let mut external_relay_ranks = HashMap::new();
        let mut next_rank = 0u16;
        for entry in entries {
            match entry {
                RelayPriorityEntry::PreferredPeer(peer) => {
                    if !preferred_peer_ranks.contains_key(&peer) {
                        preferred_peer_ranks.insert(peer, next_rank);
                        preferred_peers.push(peer);
                        next_rank = next_rank.saturating_add(1);
                    }
                }
                RelayPriorityEntry::MemberOpportunistic => {
                    if member_opportunistic_rank.is_none() {
                        member_opportunistic_rank = Some(next_rank);
                        next_rank = next_rank.saturating_add(1);
                    }
                }
                RelayPriorityEntry::ExternalRelay(url) => {
                    if !external_relay_ranks.contains_key(&url) {
                        external_relay_ranks.insert(url, next_rank);
                        next_rank = next_rank.saturating_add(1);
                    }
                }
                RelayPriorityEntry::ExternalRelayGroup(urls) => {
                    let mut inserted_any = false;
                    for url in urls {
                        if !external_relay_ranks.contains_key(&url) {
                            external_relay_ranks.insert(url, next_rank);
                            inserted_any = true;
                        }
                    }
                    if inserted_any {
                        next_rank = next_rank.saturating_add(1);
                    }
                }
            }
        }
        Self {
            preferred_peers,
            preferred_peer_ranks,
            member_opportunistic_rank,
            external_relay_ranks,
        }
    }

    /// Explicit 0-based rank for a preferred member relay peer, if configured.
    pub fn preferred_peer_rank(&self, peer: &iroh::EndpointId) -> Option<u16> {
        self.preferred_peer_ranks.get(peer).copied().or_else(|| {
            self.preferred_peers
                .iter()
                .position(|candidate| candidate == peer)
                .and_then(|idx| u16::try_from(idx).ok())
        })
    }

    /// Explicit 0-based rank for an external `iroh-relay` URL, if configured.
    pub fn external_relay_rank(&self, url: &iroh::RelayUrl) -> Option<u16> {
        self.external_relay_ranks.get(url).copied()
    }

    /// Explicit 0-based rank for a relay transport address (`MID1` member relay
    /// or external `iroh-relay`), or `None` for unranked / direct paths.
    pub fn relay_rank(&self, address: &iroh::TransportAddr) -> Option<u16> {
        match address {
            iroh::TransportAddr::Custom(custom) => crate::shared_member_relay::relay_via(custom)
                .and_then(|via| {
                    self.preferred_peer_rank(&via)
                        .or(self.member_opportunistic_rank)
                }),
            iroh::TransportAddr::Relay(url) => self.external_relay_rank(url),
            _ => None,
        }
    }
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
    /// Builds the production connection-scoped selector for native transports.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn native_selector(&self) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        self.selector_with_native_rtc(false)
    }

    /// Native builders pass actual RTC installation, rather than feature support.
    pub fn selector_with_native_rtc(
        &self,
        rtc_installed: bool,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        let carriers = CarrierClasses::native(rtc_installed);
        self.selector_with_carriers(carriers)
    }

    /// Build a native selector with explicit ordered `DataRelay` priority rankings.
    pub fn native_selector_with_relay_priority(
        &self,
        rtc_installed: bool,
        relay_priority: RelayPriorityPolicy,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        let carriers = CarrierClasses::native(rtc_installed).with_relay_priority(relay_priority);
        self.selector_with_carriers(carriers)
    }

    /// Build a native selector with an ordered list of preferred member relay peers.
    pub fn selector_with_preferred_peers(
        &self,
        rtc_installed: bool,
        preferred_peers: impl IntoIterator<Item = iroh::EndpointId>,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        self.native_selector_with_relay_priority(
            rtc_installed,
            RelayPriorityPolicy::with_preferred_peers(preferred_peers),
        )
    }

    /// Only browser-installed carriers participate; never inherit native TCP.
    pub fn browser_selector(
        &self,
        direct: impl IntoIterator<Item = u64>,
        relay: impl IntoIterator<Item = u64>,
    ) -> std::io::Result<Arc<dyn ConnectionPathSelector>> {
        self.selector_with_carriers(CarrierClasses::new(direct, relay))
    }

    pub fn selector_with_carriers(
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
            member_memory: Default::default(),
        }))
    }
}

/// Kinds of installed custom carriers, never permission for an address or M.
/// The selector receives only paths already qualified by iroh for that M.
#[derive(Clone, Debug, Default)]
pub struct CarrierClasses {
    direct: Arc<[u64]>,
    relay: Arc<[u64]>,
    relay_priority: RelayPriorityPolicy,
    live_relay_priority: Option<Arc<std::sync::RwLock<RelayPriorityPolicy>>>,
}

impl CarrierClasses {
    pub fn new(
        direct: impl IntoIterator<Item = u64>,
        relay: impl IntoIterator<Item = u64>,
    ) -> Self {
        Self {
            direct: direct.into_iter().collect(),
            relay: relay.into_iter().collect(),
            relay_priority: RelayPriorityPolicy::default(),
            live_relay_priority: None,
        }
    }

    pub fn with_relay_priority(mut self, relay_priority: RelayPriorityPolicy) -> Self {
        self.relay_priority = relay_priority;
        self
    }

    pub fn with_live_relay_priority(
        mut self,
        live_relay_priority: Arc<std::sync::RwLock<RelayPriorityPolicy>>,
    ) -> Self {
        self.live_relay_priority = Some(live_relay_priority);
        self
    }

    pub fn with_preferred_peers(
        mut self,
        preferred_peers: impl IntoIterator<Item = iroh::EndpointId>,
    ) -> Self {
        self.relay_priority = RelayPriorityPolicy::with_preferred_peers(preferred_peers);
        self
    }

    pub fn relay_priority(&self) -> &RelayPriorityPolicy {
        &self.relay_priority
    }

    pub fn relay_rank(&self, address: &iroh::TransportAddr) -> Option<u16> {
        if let Some(live) = &self.live_relay_priority {
            let guard = live.read().unwrap_or_else(|e| e.into_inner());
            return guard.relay_rank(address);
        }
        self.relay_priority.relay_rank(address)
    }

    pub fn native(rtc_installed: bool) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let carriers = Self::new(
            [crate::transport_ids::TCP_DATA_TRANSPORT_ID],
            [crate::transport_ids::MEMBER_DATA_TRANSPORT_ID],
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
    pub fn classify(&self, address: &iroh::TransportAddr) -> Option<MemberPathKind> {
        match Carrier::from(address) {
            Carrier::Ip => Some(MemberPathKind::Direct),
            Carrier::Relay => Some(MemberPathKind::Relay),
            Carrier::Custom(id) if self.direct.contains(&id) => Some(MemberPathKind::Direct),
            Carrier::Custom(id) if self.relay.contains(&id) => Some(MemberPathKind::Relay),
            _ => None,
        }
    }

    fn tier(&self, path: &Carrier, preference: PathPreference) -> u8 {
        match preference {
            PathPreference::Quality => 0,
            PathPreference::PreferDirect => u8::from(
                !matches!(path, Carrier::Ip)
                    && !matches!(path, Carrier::Custom(id) if self.direct.contains(id)),
            ),
            PathPreference::PreferRelay => u8::from(!self.is_relay(path)),
        }
    }

    fn is_relay(&self, path: &Carrier) -> bool {
        matches!(path, Carrier::Relay)
            || matches!(path, Carrier::Custom(id) if self.relay.contains(id))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Carrier {
    Ip,
    Relay,
    Custom(u64),
    Other,
}

impl From<&iroh::TransportAddr> for Carrier {
    fn from(address: &iroh::TransportAddr) -> Self {
        match address {
            iroh::TransportAddr::Ip(_) => Self::Ip,
            iroh::TransportAddr::Relay(_) => Self::Relay,
            iroh::TransportAddr::Custom(addr) => Self::Custom(addr.id()),
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Scope {
    PrivateLan,
    Public,
    Overlay,
}

impl From<iroh::AddressScope> for Scope {
    fn from(scope: iroh::AddressScope) -> Self {
        match scope {
            iroh::AddressScope::PrivateLan => Self::PrivateLan,
            iroh::AddressScope::Public => Self::Public,
            iroh::AddressScope::Overlay => Self::Overlay,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PeerStatus {
    Available,
    Backup,
}

/// The score uses measured RTT after carrier preference, with unchanged jitter
/// hysteresis. Keeping this value separate makes the same rule testable without
/// constructing or authorizing a synthetic connection path.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct PathScore(u8, Duration);
#[cfg(test)]
impl PathScore {
    pub(crate) fn should_replace(self, current: Option<Self>) -> bool {
        current.is_none_or(|old| {
            self.0 < old.0
                || (self.0 == old.0 && self.1.saturating_add(Duration::from_millis(5)) <= old.1)
        })
    }
}

fn member_path_tier(
    carriers: &CarrierClasses,
    carrier: &Carrier,
    scope: Option<Scope>,
    member: bool,
    preference: PathPreference,
) -> u8 {
    if !member {
        return carriers.tier(carrier, preference);
    }
    let is_direct = !carriers.is_relay(carrier);
    let is_overlay = is_direct && scope == Some(Scope::Overlay);
    match preference {
        PathPreference::Quality | PathPreference::PreferDirect => {
            if !is_direct {
                2
            } else if is_overlay {
                1
            } else {
                0
            }
        }
        PathPreference::PreferRelay => {
            if !is_direct {
                0
            } else if is_overlay {
                2
            } else {
                1
            }
        }
    }
}

#[derive(Debug)]
struct QualityPathSelector {
    policy: PathSelectionPolicy,
    carriers: CarrierClasses,
    member_memory: ShardedMemory,
}
impl ConnectionPathSelector for QualityPathSelector {
    fn reevaluation_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(self.policy.reevaluation_interval_ms))
    }

    fn uses_path_health(&self) -> bool {
        true
    }

    fn select(&self, context: &PathSelectionContext<'_>) -> PathSelection {
        let Some(bindings) = context.qualified_round(tcp_socket) else {
            return PathSelection::none();
        };
        let preference = self.policy.preference;
        let candidates: Vec<_> = bindings
            .observations()
            .enumerate()
            .map(|(index, path)| {
                let carrier = Carrier::from(&path.remote);
                let is_direct = !self.carriers.is_relay(&carrier);
                let address_scope = path.scope.map(Scope::from);
                let tier = member_path_tier(
                    &self.carriers,
                    &carrier,
                    address_scope,
                    bindings.member,
                    preference,
                );
                let (remote_status, remote_status_seq) =
                    path.peer_available.map_or((None, 0), |(available, seq)| {
                        let status = if available {
                            PeerStatus::Available
                        } else {
                            PeerStatus::Backup
                        };
                        (Some(status), seq)
                    });
                let sample = path.sample;
                let baseline_rtt = sample.min_rtt.unwrap_or(sample.rtt);
                let preferred_peer_rank = (!is_direct)
                    .then(|| self.carriers.relay_rank(&path.remote))
                    .flatten();
                MemberCandidate {
                    index,
                    path_id: path.path_id,
                    tier,
                    preferred_peer_rank,
                    is_current: path.current,
                    is_suspect: path.suspect,
                    fresh_ack: path.fresh_ack,
                    is_direct,
                    is_tcp: matches!(carrier, Carrier::Custom(_)) && path.remote_ip.is_some(),
                    is_hairpin: path.hairpin,
                    address_scope,
                    local_ip: path.local_ip,
                    remote_ip: path.remote_ip,
                    remote_status,
                    remote_status_seq,
                    rtt: sample.rtt,
                    baseline_rtt,
                    biased_baseline_ns: biased_baseline(baseline_rtt, path.remote_ip),
                    tx_datagrams: sample.tx_datagrams,
                    lost_packets: sample.lost_packets,
                    genuine_congestion_events: sample.effective_congestion_events,
                    pto_count: sample.pto_count,
                }
            })
            .collect();
        let round = QualifiedRound {
            identity: bindings.identity(),
            is_client: bindings.client,
            prefer_relay: preference == PathPreference::PreferRelay,
            now: Instant::now(),
            candidates: &candidates,
        };
        let decision = if bindings.member {
            self.member_memory.sweep_if_due(round.now);
            let mut memory = self
                .member_memory
                .shard(round.identity.0)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            decide(&mut memory, round)
        } else {
            decide_ordinary(round, bindings.current_suspect)
        };
        bindings
            .resolve(
                decision.identity,
                decision.switch_to,
                &decision.stream_indices,
            )
            .with_priority_upgrade(decision.priority_upgrade)
    }
}

/// Address codec shared by the connection selector and native link diagnostics.
pub fn tcp_socket(addr: &iroh_base::CustomAddr) -> Option<SocketAddr> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::transport_ids::socket_addr(addr).ok()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = addr;
        None
    }
}

fn biased_baseline(baseline: Duration, remote_ip: Option<IpAddr>) -> i128 {
    let bias = if remote_ip.is_some_and(|ip| ip.is_ipv6()) {
        IPV6_RTT_ADVANTAGE_NS
    } else {
        0
    };
    (baseline.as_nanos() as i128).saturating_sub(bias)
}

#[derive(Clone, Copy, Debug)]
struct OrdinaryScore {
    tier: u8,
    is_direct: bool,
    relay_rank: Option<u16>,
    rtt: Duration,
}

impl OrdinaryScore {
    fn is_better_than(self, other: Self) -> bool {
        if self.tier != other.tier {
            return self.tier < other.tier;
        }
        if !self.is_direct && !other.is_direct {
            let a = self.relay_rank.unwrap_or(u16::MAX);
            let b = other.relay_rank.unwrap_or(u16::MAX);
            if a != b {
                return a < b;
            }
        }
        self.rtt < other.rtt
    }

    fn should_replace(self, current: Option<Self>) -> bool {
        current.is_none_or(|old| {
            if self.tier != old.tier {
                return self.tier < old.tier;
            }
            if !self.is_direct && !old.is_direct {
                let a = self.relay_rank.unwrap_or(u16::MAX);
                let b = old.relay_rank.unwrap_or(u16::MAX);
                if a != b {
                    return a < b;
                }
            }
            self.rtt.saturating_add(Duration::from_millis(5)) <= old.rtt
        })
    }
}

fn decide_ordinary<'round>(
    round: QualifiedRound<'round, '_>,
    current_suspect: bool,
) -> PathDecision<'round> {
    let mut decision = PathDecision::empty(round.identity);
    let mut best: Option<(usize, OrdinaryScore)> = None;
    let mut current = None;
    for path in round.candidates {
        if path.is_suspect || (current_suspect && !path.fresh_ack) {
            continue;
        }
        let score = OrdinaryScore {
            tier: path.tier,
            is_direct: path.is_direct,
            relay_rank: path.preferred_peer_rank,
            rtt: path.rtt,
        };
        if path.is_current {
            current = Some(score);
        }
        if best.is_none_or(|(_, previous)| score.is_better_than(previous)) {
            best = Some((path.index, score));
        }
    }
    if let Some((index, score)) = best
        && (current_suspect || score.should_replace(current))
    {
        decision.switch_to = Some(index);
    }
    decision
}

const IPV6_RTT_ADVANTAGE_NS: i128 = Duration::from_millis(3).as_nanos() as i128;
const PRIVATE_SCOPE_TIE_NS: i128 = Duration::from_millis(10).as_nanos() as i128;
const SAME_SCOPE_UDP_TOLERANCE_NS: i128 = Duration::from_millis(15).as_nanos() as i128;
const UDP_TAKEOVER_STABLE_DELAY: Duration = Duration::from_secs(2);
const BASELINE_UPGRADE_MIN_DIFF: Duration = Duration::from_millis(20);
const BASELINE_UPGRADE_UP_DELAY: Duration = Duration::from_secs(5);
const STREAM_PATH_MIN_MARGIN: Duration = Duration::from_millis(15);
const PEER_VETO_INFLIGHT_MIN: Duration = Duration::from_millis(100);
const PEER_VETO_INFLIGHT_MAX: Duration = Duration::from_millis(2000);
const DEGRADATION_SAMPLE_MIN_INTERVAL: Duration = Duration::from_millis(800);
const DEGRADATION_SUSTAINED_TICKS: u8 = 3;
const DEGRADATION_MIN_TX_DATAGRAMS: u64 = 20;
const DEGRADATION_MIN_LOST_PACKETS: u64 = 10;
const DEGRADATION_LOSS_NUMERATOR: u64 = 20; // >= 5% loss (delta_lost * 20 >= delta_tx)
const DEGRADATION_BLOAT_FLOOR: Duration = Duration::from_millis(200);
const DEGRADATION_BLOAT_PEER_MARGIN: Duration = Duration::from_millis(100);
const OVERLAY_STALL_RTT_FLOOR: Duration = Duration::from_millis(500);
const DEGRADATION_BASE_BACKOFF: Duration = Duration::from_secs(30);
const DEGRADATION_MAX_BACKOFF: Duration = Duration::from_secs(300);
const DEGRADATION_CLEAN_RESET_AFTER: Duration = Duration::from_secs(300);
const CONNECTION_MEMORY_IDLE_PRUNE: Duration = Duration::from_secs(300);

// Stable IDs can be aligned pointers; don't shard on their low bits.
#[derive(Debug)]
struct ShardedMemory {
    hash: RandomState,
    shards: [Mutex<MemberFusionMemory>; 16],
    started: Instant,
    sweep_tick: AtomicUsize,
}

impl Default for ShardedMemory {
    fn default() -> Self {
        Self {
            hash: RandomState::new(),
            shards: Default::default(),
            started: Instant::now(),
            sweep_tick: AtomicUsize::new(0),
        }
    }
}

impl ShardedMemory {
    // Sweep even the shards that stopped receiving selections. Never wait
    // for a busy scorer and never catch up missed ticks in a burst.
    fn sweep_if_due(&self, now: Instant) {
        let tick = (now.saturating_duration_since(self.started).as_secs() / 5) as usize;
        let previous = self.sweep_tick.load(Ordering::Relaxed);
        if previous >= tick
            || self
                .sweep_tick
                .compare_exchange(previous, tick, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        for shard in &self.shards {
            if let Ok(mut memory) = shard.try_lock() {
                memory.prune(now);
            }
        }
    }

    fn shard(&self, id: usize) -> &Mutex<MemberFusionMemory> {
        &self.shards[self.hash.hash_one(id) as usize % self.shards.len()]
    }
}

#[derive(Debug, Default)]
struct MemberFusionMemory {
    connections: HashMap<usize, ConnectionMemory>,
    by_age: BTreeSet<(Instant, usize)>,
}

impl MemberFusionMemory {
    fn prune(&mut self, now: Instant) {
        for _ in 0..8 {
            let Some(&(seen, oldest)) = self.by_age.first() else {
                break;
            };
            if now.saturating_duration_since(seen) < CONNECTION_MEMORY_IDLE_PRUNE {
                break;
            }
            self.by_age.pop_first();
            self.connections.remove(&oldest);
        }
    }

    fn touch(&mut self, id: usize, generation: u64, now: Instant) -> &mut ConnectionMemory {
        // Exactly one index entry per connection. Never let a burst of missed
        // close notifications turn a selector call into a whole-table sweep.
        if let Some(previous) = self.connections.get(&id) {
            self.by_age.remove(&(previous.last_seen, id));
            if now.saturating_duration_since(previous.last_seen) >= CONNECTION_MEMORY_IDLE_PRUNE {
                self.connections.remove(&id);
            }
        }
        self.by_age.insert((now, id));
        let conn = self
            .connections
            .entry(id)
            .or_insert_with(|| ConnectionMemory::new(now, generation));
        conn.last_seen = now;
        conn
    }
}

#[derive(Debug, Clone, Copy)]
struct UdpTakeoverState {
    path_id: u32,
    since: Instant,
    initial_lost: u64,
    initial_pto: u32,
}

#[derive(Debug)]
struct ConnectionMemory {
    last_seen: Instant,
    network_generation: u64,
    known_direct_ids: BTreeSet<u32>,
    paths: HashMap<u32, PathMemory>,
    upgrade_candidate: Option<(u32, Instant)>,
    udp_takeover: Option<UdpTakeoverState>,
    last_selected_path: Option<u32>,
    selected_since: Option<Instant>,
    prev_selected_path: Option<u32>,
    selected_remote_status_seq: u64,
    peer_confirmed_current_avail: bool,
}

impl ConnectionMemory {
    fn new(now: Instant, network_generation: u64) -> Self {
        Self {
            last_seen: now,
            network_generation,
            known_direct_ids: BTreeSet::new(),
            paths: HashMap::new(),
            upgrade_candidate: None,
            udp_takeover: None,
            last_selected_path: None,
            selected_since: None,
            prev_selected_path: None,
            selected_remote_status_seq: 0,
            peer_confirmed_current_avail: false,
        }
    }

    fn record_selected(
        &mut self,
        path_id: u32,
        now: Instant,
        peer_avail: bool,
        remote_status_seq: u64,
    ) {
        if self.last_selected_path != Some(path_id) {
            self.prev_selected_path = self.last_selected_path;
            self.last_selected_path = Some(path_id);
            self.selected_since = Some(now);
            self.selected_remote_status_seq = remote_status_seq;
            // Require a fresh post-switch Available edge rather than trusting a
            // historical Available status left over from an earlier tenure.
            self.peer_confirmed_current_avail = false;
        } else if peer_avail && remote_status_seq > self.selected_remote_status_seq {
            self.peer_confirmed_current_avail = true;
        }
    }
}

#[derive(Debug, Clone)]
struct PathMemory {
    last_seen: Instant,
    prev_tx: u64,
    prev_lost: u64,
    prev_genuine_congestion: u64,
    last_sample_at: Instant,
    bad_streak: u8,
    degraded_until: Option<Instant>,
    degrade_count: u8,
    clean_since: Option<Instant>,
    last_remote_status_seq: u64,
    pending_peer_veto: Option<(u64, Instant)>,
}

impl PathMemory {
    fn from_candidate(candidate: &MemberCandidate, now: Instant) -> Self {
        Self {
            last_seen: now,
            prev_tx: candidate.tx_datagrams,
            prev_lost: candidate.lost_packets,
            prev_genuine_congestion: candidate.genuine_congestion_events,
            last_sample_at: now,
            bad_streak: 0,
            degraded_until: None,
            degrade_count: 0,
            clean_since: Some(now),
            last_remote_status_seq: candidate.remote_status_seq,
            pending_peer_veto: None,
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
        if let Some((seq, _)) = self.pending_peer_veto.take() {
            self.last_remote_status_seq = self.last_remote_status_seq.max(seq);
        }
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
        self.pending_peer_veto = None;
    }
}

#[derive(Debug, Clone)]
struct MemberCandidate {
    index: usize,
    path_id: u32,
    tier: u8,
    /// Explicit 0-based `DataRelay` priority rank for relay paths (`None` = unranked).
    preferred_peer_rank: Option<u16>,
    is_current: bool,
    is_suspect: bool,
    fresh_ack: bool,
    is_direct: bool,
    is_tcp: bool,
    is_hairpin: bool,
    address_scope: Option<Scope>,
    local_ip: Option<IpAddr>,
    remote_ip: Option<IpAddr>,
    remote_status: Option<PeerStatus>,
    remote_status_seq: u64,
    rtt: Duration,
    baseline_rtt: Duration,
    biased_baseline_ns: i128,
    tx_datagrams: u64,
    lost_packets: u64,
    genuine_congestion_events: u64,
    pto_count: u32,
}

struct QualifiedRound<'round, 'paths> {
    identity: &'round (usize, u64),
    is_client: Option<bool>,
    prefer_relay: bool,
    now: Instant,
    candidates: &'paths [MemberCandidate],
}

#[derive(Debug)]
struct PathDecision<'round> {
    identity: &'round (usize, u64),
    switch_to: Option<usize>,
    stream_indices: Vec<usize>,
    priority_upgrade: bool,
}

impl<'round> PathDecision<'round> {
    fn empty(identity: &'round (usize, u64)) -> Self {
        Self {
            identity,
            switch_to: None,
            stream_indices: Vec::new(),
            priority_upgrade: false,
        }
    }
}

fn baseline_upgrade_margin(current_baseline: Duration) -> Duration {
    let pct_30 = current_baseline.saturating_mul(30) / 100;
    BASELINE_UPGRADE_MIN_DIFF.max(pct_30)
}

struct InitialRanking {
    degraded: BTreeSet<u32>,
    minima: HashMap<(bool, u8, bool, bool, u16), i128>,
}

impl InitialRanking {
    fn relay_rank_key(candidate: &MemberCandidate) -> u16 {
        if candidate.is_direct {
            0
        } else {
            candidate.preferred_peer_rank.unwrap_or(u16::MAX)
        }
    }

    fn is_overlay(candidate: &MemberCandidate) -> bool {
        candidate.is_direct && candidate.address_scope == Some(Scope::Overlay)
    }

    fn new(candidates: &[MemberCandidate], degraded: BTreeSet<u32>) -> Self {
        let mut minima: HashMap<(bool, u8, bool, bool, u16), i128> = HashMap::new();
        for candidate in candidates.iter().filter(|candidate| !candidate.is_suspect) {
            let group = (
                degraded.contains(&candidate.path_id),
                candidate.tier,
                !candidate.is_direct,
                Self::is_overlay(candidate),
                Self::relay_rank_key(candidate),
            );
            minima
                .entry(group)
                .and_modify(|min| *min = (*min).min(candidate.biased_baseline_ns))
                .or_insert(candidate.biased_baseline_ns);
        }
        Self { degraded, minima }
    }

    fn compare(&self, a: &MemberCandidate, b: &MemberCandidate) -> std::cmp::Ordering {
        let group_a = (
            self.degraded.contains(&a.path_id),
            a.tier,
            !a.is_direct,
            Self::is_overlay(a),
            Self::relay_rank_key(a),
        );
        let group_b = (
            self.degraded.contains(&b.path_id),
            b.tier,
            !b.is_direct,
            Self::is_overlay(b),
            Self::relay_rank_key(b),
        );
        let within = |candidate: &MemberCandidate, group| {
            let min = self
                .minima
                .get(&group)
                .copied()
                .unwrap_or(candidate.biased_baseline_ns);
            candidate.biased_baseline_ns <= min.saturating_add(PRIVATE_SCOPE_TIE_NS)
        };
        let in_a = within(a, group_a);
        let in_b = within(b, group_b);
        let scope_a = a.is_direct.then_some(a.address_scope).flatten();
        let scope_b = b.is_direct.then_some(b.address_scope).flatten();
        group_a
            .cmp(&group_b)
            .then_with(|| in_b.cmp(&in_a))
            .then_with(|| {
                if in_a && in_b {
                    std::cmp::Ordering::Equal
                } else {
                    a.biased_baseline_ns.cmp(&b.biased_baseline_ns)
                }
            })
            .then_with(|| scope_a.is_none().cmp(&scope_b.is_none()))
            .then_with(|| scope_a.cmp(&scope_b))
            .then_with(|| a.is_hairpin.cmp(&b.is_hairpin))
            .then_with(|| a.is_tcp.cmp(&b.is_tcp))
            .then_with(|| a.biased_baseline_ns.cmp(&b.biased_baseline_ns))
            .then_with(|| a.path_id.cmp(&b.path_id))
    }
}

// All paths see the same pre-sample set of alternatives, regardless of iteration order.
fn sample_path_load(conn: &mut ConnectionMemory, candidates: &[MemberCandidate], now: Instant) {
    let backed_off: BTreeSet<_> = conn
        .paths
        .iter()
        .filter_map(|(&id, entry)| entry.is_degraded(now).then_some(id))
        .collect();
    for path in candidates
        .iter()
        .filter(|c| (c.is_direct || c.is_current) && !c.is_suspect)
    {
        let entry = conn.paths.get_mut(&path.path_id).expect("observed path");
        if now.saturating_duration_since(entry.last_sample_at) < DEGRADATION_SAMPLE_MIN_INTERVAL {
            continue;
        }

        let delta_tx = path.tx_datagrams.saturating_sub(entry.prev_tx);
        let delta_lost = path.lost_packets.saturating_sub(entry.prev_lost);
        let delta_genuine_cong = path
            .genuine_congestion_events
            .saturating_sub(entry.prev_genuine_congestion);
        // Noq resets `pto_count` to 0 upon ACK, so it is a consecutive PTO level
        // rather than a monotonic counter.
        let pto_level = path.pto_count;

        entry.prev_tx = path.tx_datagrams;
        entry.prev_lost = path.lost_packets;
        entry.prev_genuine_congestion = path.genuine_congestion_events;
        entry.last_sample_at = now;

        let is_overlay = path.is_direct && path.address_scope == Some(Scope::Overlay);
        if !entry.is_degraded(now) {
            if pto_level >= 3 {
                // Hard PTO burst: zero extra wait, immediately demote so traffic escapes.
                entry.mark_degraded(now);
            } else if delta_tx >= DEGRADATION_MIN_TX_DATAGRAMS
                || pto_level >= 2
                || (is_overlay
                    && (path.rtt >= OVERLAY_STALL_RTT_FLOOR || entry.bad_streak > 0))
            {
                // For physical direct paths (PrivateLan/Public), congestion only warrants
                // escape to another healthy direct path of equal or better scope (relay
                // shares the access bottleneck; true PTO stalls still escape).
                // For third-party Overlay VPN tunnels (Scope::Overlay), a healthy DataRelay
                // is an independent escape path when the overlay suffers sustained high
                // loss, bloat, or >500ms RTT stalls.
                let best_escape_peer_rtt = candidates
                    .iter()
                    .filter(|c| {
                        c.path_id != path.path_id
                            && !c.is_suspect
                            && !backed_off.contains(&c.path_id)
                            && if is_overlay {
                                true
                            } else {
                                c.is_direct
                                    && match (c.address_scope, path.address_scope) {
                                        (Some(cand_scope), Some(cur_scope)) => {
                                            cand_scope <= cur_scope
                                        }
                                        _ => true,
                                    }
                            }
                    })
                    .map(|c| c.rtt)
                    .min();
                let has_healthy_escape_alt = best_escape_peer_rtt.is_some();
                let severe_loss = has_healthy_escape_alt
                    && delta_tx >= DEGRADATION_MIN_TX_DATAGRAMS
                    && delta_lost >= DEGRADATION_MIN_LOST_PACKETS
                    && delta_lost.saturating_mul(DEGRADATION_LOSS_NUMERATOR) >= delta_tx
                    && (delta_genuine_cong >= 2 || pto_level >= 1);
                let pto_stall = pto_level >= 2;
                let extreme_bloat = best_escape_peer_rtt.is_some_and(|peer_rtt| {
                    path.rtt >= DEGRADATION_BLOAT_FLOOR
                        && path.rtt >= path.baseline_rtt.saturating_mul(4)
                        && peer_rtt.saturating_add(DEGRADATION_BLOAT_PEER_MARGIN) <= path.rtt
                });
                let overlay_rtt_stall = is_overlay
                    && best_escape_peer_rtt.is_some_and(|peer_rtt| {
                        path.rtt >= OVERLAY_STALL_RTT_FLOOR
                            && peer_rtt.saturating_add(DEGRADATION_BLOAT_PEER_MARGIN) <= path.rtt
                    });

                if severe_loss || pto_stall || extreme_bloat || overlay_rtt_stall {
                    entry.bad_streak = entry.bad_streak.saturating_add(1);
                    entry.clean_since = None;
                    if entry.bad_streak >= DEGRADATION_SUSTAINED_TICKS {
                        entry.mark_degraded(now);
                    }
                } else {
                    entry.bad_streak = 0;
                    let clean_since = *entry.clean_since.get_or_insert(now);
                    if entry.degrade_count > 0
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

fn decide<'round>(
    memory: &mut MemberFusionMemory,
    round: QualifiedRound<'round, '_>,
) -> PathDecision<'round> {
    let QualifiedRound {
        identity,
        is_client,
        prefer_relay,
        now,
        candidates,
    } = round;
    let mut decision = PathDecision::empty(identity);
    if candidates.is_empty() {
        return decision;
    }
    let &(conn_id, network_generation) = identity;
    let conn = memory.touch(conn_id, network_generation, now);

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
        conn.upgrade_candidate = None;
        conn.udp_takeover = None;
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

    // Only the primary participates in peer coordination.
    if let Some(current) = candidates.iter().find(|c| c.is_current && !c.is_suspect) {
        conn.record_selected(
            current.path_id,
            now,
            current.remote_status == Some(PeerStatus::Available),
            current.remote_status_seq,
        );
    }
    sample_path_load(conn, candidates, now);

    let ranking = InitialRanking::new(
        candidates,
        conn.paths
            .iter()
            .filter_map(|(&id, entry)| entry.is_degraded(now).then_some(id))
            .collect(),
    );
    // Pending vetoes retain their sequence until applied or superseded.
    // In particular, a suspect alternative may recover without a new status.
    // Bidirectional health veto via peer PATH_STATUS_BACKUP edge on the active primary path.
    if let Some(current) = candidates.iter().find(|c| c.is_current && !c.is_suspect)
        && current.remote_status == Some(PeerStatus::Backup)
    {
        let prev_seq = conn
            .paths
            .get(&current.path_id)
            .map_or(0, |entry| entry.last_remote_status_seq);
        if current.remote_status_seq > prev_seq {
            let has_healthy_alt = candidates.iter().any(|c| {
                c.path_id != current.path_id
                    && !c.is_suspect
                    && !conn
                        .paths
                        .get(&c.path_id)
                        .is_some_and(|entry| entry.is_degraded(now))
            });
            match is_client {
                Some(true) => {
                    // Shield against stale in-flight Backup(P) emitted by Server right
                    // before Client switched from P_prev -> P (prevents ping-pong).
                    // Use the slower of current and previous paths because Server's
                    // Backup frame may still be traversing a high-RTT relay.
                    let prev_rtt = conn.prev_selected_path.and_then(|prev_id| {
                        candidates
                            .iter()
                            .find(|c| c.path_id == prev_id)
                            .map(|c| c.rtt)
                    });
                    let in_flight_window = current
                        .rtt
                        .max(prev_rtt.unwrap_or(Duration::ZERO))
                        .saturating_mul(2)
                        .clamp(PEER_VETO_INFLIGHT_MIN, PEER_VETO_INFLIGHT_MAX);
                    let recently_switched = conn.last_selected_path == Some(current.path_id)
                        && !conn.peer_confirmed_current_avail
                        && conn.selected_since.is_some_and(|since| {
                            now.saturating_duration_since(since) <= in_flight_window
                        });
                    let server_still_on_prev = conn.prev_selected_path.is_some_and(|prev_id| {
                        candidates.iter().any(|c| {
                            c.path_id == prev_id && c.remote_status == Some(PeerStatus::Available)
                        })
                    });
                    if !(recently_switched && server_still_on_prev)
                        && let Some(entry) = conn.paths.get_mut(&current.path_id)
                    {
                        if has_healthy_alt {
                            entry.mark_degraded(now);
                        } else {
                            entry.pending_peer_veto = Some((current.remote_status_seq, now));
                        }
                    }
                }
                Some(false) => {
                    // Client announced Backup(current): treat as degradation veto unless
                    // Client simultaneously upgraded to a strictly better healthy path
                    // (e.g. relay -> direct or same-scope TCP -> native UDP).
                    let client_adv = candidates
                        .iter()
                        .filter(|c| {
                            c.path_id != current.path_id
                                && !c.is_suspect
                                && c.remote_status == Some(PeerStatus::Available)
                                && !conn
                                    .paths
                                    .get(&c.path_id)
                                    .is_some_and(|entry| entry.is_degraded(now))
                        })
                        .max_by(|a, b| {
                            a.remote_status_seq
                                .cmp(&b.remote_status_seq)
                                .then_with(|| ranking.compare(b, a))
                        });
                    if let Some(adv) = client_adv {
                        let same_scope_udp_replacement = adv.is_direct
                            && current.is_direct
                            && current.is_tcp
                            && !adv.is_tcp
                            && adv.address_scope == current.address_scope;
                        let is_normal_upgrade = adv.tier < current.tier
                            || same_scope_udp_replacement
                            || (adv.tier == current.tier && ranking.compare(adv, current).is_lt());
                        if let Some(entry) = conn.paths.get_mut(&current.path_id) {
                            entry.pending_peer_veto = None;
                            if !is_normal_upgrade {
                                entry.mark_degraded(now);
                            }
                        }
                    } else if let Some(entry) = conn.paths.get_mut(&current.path_id) {
                        // Backup(current) arrived before any Available(new) is visible:
                        // defer degradation for PEER_VETO_INFLIGHT_MIN so a split-packet
                        // normal upgrade does not put the healthy old path into 30s backoff.
                        let pending_since = match entry.pending_peer_veto {
                            Some((seq, since)) if seq == current.remote_status_seq => since,
                            _ => {
                                entry.pending_peer_veto = Some((current.remote_status_seq, now));
                                now
                            }
                        };
                        if has_healthy_alt
                            && now.saturating_duration_since(pending_since)
                                >= PEER_VETO_INFLIGHT_MIN
                        {
                            entry.pending_peer_veto = None;
                            entry.mark_degraded(now);
                        }
                    }
                }
                None => {}
            }
        }
    }

    for c in candidates {
        if let Some(entry) = conn.paths.get_mut(&c.path_id)
            && !(c.is_current
                && c.remote_status == Some(PeerStatus::Backup)
                && entry
                    .pending_peer_veto
                    .is_some_and(|(seq, _)| seq == c.remote_status_seq))
        {
            entry.pending_peer_veto = None;
            entry.last_remote_status_seq = entry.last_remote_status_seq.max(c.remote_status_seq);
        }
    }

    let healthy: Vec<&MemberCandidate> = candidates.iter().filter(|c| !c.is_suspect).collect();
    if healthy.is_empty() {
        conn.upgrade_candidate = None;
        conn.udp_takeover = None;
        return decision;
    }

    let degraded_ids: BTreeSet<u32> = conn
        .paths
        .iter()
        .filter_map(|(&id, entry)| entry.is_degraded(now).then_some(id))
        .collect();
    let is_degraded = |c: &MemberCandidate| degraded_ids.contains(&c.path_id);
    let ranking = InitialRanking::new(candidates, degraded_ids.clone());

    // Non-degraded paths strictly outrank degraded paths even across tiers so a degraded
    // sole direct path escapes with zero cooldown to a healthy data relay.
    let best = healthy
        .iter()
        .copied()
        .min_by(|a, b| {
            is_degraded(a)
                .cmp(&is_degraded(b))
                .then_with(|| a.tier.cmp(&b.tier))
                .then_with(|| ranking.compare(a, b))
        })
        .expect("healthy is non-empty");

    let current_healthy = healthy.iter().copied().find(|c| c.is_current);

    // Server side: mirror the Client's announced Available primary path with zero cooldown
    // whenever that path is locally qualified, healthy, non-degraded, and permitted by policy.
    let mut server_mirrored = false;
    if is_client == Some(false) {
        let client_adv = healthy
            .iter()
            .copied()
            .filter(|c| c.remote_status == Some(PeerStatus::Available) && !is_degraded(c))
            .max_by(|a, b| {
                a.remote_status_seq
                    .cmp(&b.remote_status_seq)
                    .then_with(|| ranking.compare(b, a))
            });
        if let Some(adv) = client_adv {
            let blocked_by_prefer_relay =
                prefer_relay && adv.tier > 0 && best.tier == 0 && !is_degraded(best);
            if !blocked_by_prefer_relay {
                conn.upgrade_candidate = None;
                conn.udp_takeover = None;
                if current_healthy.is_none_or(|cur| cur.path_id != adv.path_id) {
                    decision.switch_to = Some(adv.index);
                }
                server_mirrored = true;
            }
        }
    }

    if !server_mirrored {
        match current_healthy {
            // Case 1: no current path or current is suspect -> 0-cooldown immediate failover.
            None => {
                conn.upgrade_candidate = None;
                conn.udp_takeover = None;
                decision.switch_to = Some(best.index);
            }
            // Case 2: cross-tier upgrade (e.g. relay -> healthy direct) -> 0-cooldown immediate switch.
            Some(current) if !is_degraded(best) && best.tier < current.tier => {
                conn.upgrade_candidate = None;
                conn.udp_takeover = None;
                decision.switch_to = Some(best.index);
            }
            // Case 3: current path is degraded and any non-degraded path exists (direct or relay)
            // -> 0-cooldown immediate escape.
            Some(current)
                if is_degraded(current)
                    && !is_degraded(best)
                    && best.path_id != current.path_id =>
            {
                conn.upgrade_candidate = None;
                conn.udp_takeover = None;
                let peer_target = if is_client == Some(true) {
                    healthy
                        .iter()
                        .copied()
                        .filter(|c| {
                            c.path_id != current.path_id
                                && c.remote_status == Some(PeerStatus::Available)
                                && !is_degraded(c)
                                && c.tier <= best.tier
                        })
                        .max_by(|a, b| {
                            a.remote_status_seq
                                .cmp(&b.remote_status_seq)
                                .then_with(|| ranking.compare(b, a))
                        })
                } else {
                    None
                };
                decision.switch_to = Some(peer_target.unwrap_or(best).index);
            }
            // Case 4: both current and best are healthy, non-degraded, same tier.
            // Never compare loaded sRTT; upgrade only on:
            // - same-scope native UDP smoothly taking over from TCP after a short lossless window, or
            // - scope upgrade / hairpin escape / large unloaded min_rtt advantage across upDelay.
            Some(current)
                if best.tier == current.tier
                    && !is_degraded(current)
                    && !is_degraded(best)
                    && best.path_id != current.path_id =>
            {
                let relay_priority_upgrade = !best.is_direct
                    && !current.is_direct
                    && best.preferred_peer_rank.unwrap_or(u16::MAX)
                        < current.preferred_peer_rank.unwrap_or(u16::MAX);
                let same_scope_udp_over_tcp = best.is_direct
                    && current.is_direct
                    && current.is_tcp
                    && !best.is_tcp
                    && best.address_scope == current.address_scope
                    && best.biased_baseline_ns
                        <= current
                            .biased_baseline_ns
                            .saturating_add(SAME_SCOPE_UDP_TOLERANCE_NS);

                if relay_priority_upgrade {
                    conn.upgrade_candidate = None;
                    conn.udp_takeover = None;
                    decision.switch_to = Some(best.index);
                    decision.priority_upgrade = true;
                } else if same_scope_udp_over_tcp {
                    conn.upgrade_candidate = None;
                    let ready = match conn.udp_takeover {
                        Some(state)
                            if state.path_id == best.path_id
                                && best.lost_packets == state.initial_lost
                                && best.pto_count == state.initial_pto =>
                        {
                            now.saturating_duration_since(state.since) >= UDP_TAKEOVER_STABLE_DELAY
                        }
                        _ => {
                            conn.udp_takeover = Some(UdpTakeoverState {
                                path_id: best.path_id,
                                since: now,
                                initial_lost: best.lost_packets,
                                initial_pto: best.pto_count,
                            });
                            false
                        }
                    };
                    if ready {
                        conn.udp_takeover = None;
                        decision.switch_to = Some(best.index);
                    }
                } else {
                    conn.udp_takeover = None;
                    let margin_ns =
                        baseline_upgrade_margin(current.baseline_rtt).as_nanos() as i128;
                    let scope_upgrade = best.is_direct
                        && current.is_direct
                        && matches!(
                            (best.address_scope, current.address_scope),
                            (Some(best_scope), Some(cur_scope)) if best_scope < cur_scope
                        )
                        && (current.address_scope == Some(Scope::Overlay)
                            || best.biased_baseline_ns
                                <= current
                                    .biased_baseline_ns
                                    .saturating_add(PRIVATE_SCOPE_TIE_NS));
                    let hairpin_escape = best.is_direct
                        && current.is_direct
                        && current.is_hairpin
                        && !best.is_hairpin
                        && best.address_scope == current.address_scope
                        && best.biased_baseline_ns
                            <= current
                                .biased_baseline_ns
                                .saturating_add(PRIVATE_SCOPE_TIE_NS);
                    let major_baseline_win = best.biased_baseline_ns.saturating_add(margin_ns)
                        <= current.biased_baseline_ns;

                    if scope_upgrade || hairpin_escape || major_baseline_win {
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
            }
            Some(_) => {
                conn.upgrade_candidate = None;
                conn.udp_takeover = None;
            }
        }
    }

    if let Some(idx) = decision.switch_to {
        let target = &candidates[idx];
        conn.record_selected(
            target.path_id,
            now,
            target.remote_status == Some(PeerStatus::Available),
            target.remote_status_seq,
        );
    }

    // Build the stream pool from qualified paths using baseline rather than loaded RTT.
    let effective = decision
        .switch_to
        .map(|idx| &candidates[idx])
        .or(current_healthy)
        .unwrap_or(best);
    if effective.is_direct && !is_degraded(effective) && effective.tier == best.tier {
        if effective.address_scope == Some(Scope::Overlay) {
            // Overlay virtual tunnels never join the high-priority direct split pool.
            decision.stream_indices.push(effective.index);
        } else {
            let is_public = effective.address_scope == Some(Scope::Public);
            let mut eligible: Vec<&MemberCandidate> = healthy
                .iter()
                .copied()
                .filter(|c| {
                    c.is_direct
                        && c.tier == effective.tier
                        && !is_degraded(c)
                        && c.address_scope == effective.address_scope
                })
                .collect();

            // Exclude NAT hairpin duplicate paths whenever any non-hairpin direct path exists;
            // if all paths are hairpin, keep only the effective single path.
            let has_non_hairpin = eligible.iter().any(|c| !c.is_hairpin);
            if has_non_hairpin {
                eligible.retain(|c| !c.is_hairpin);
            } else if !eligible.is_empty() {
                decision.stream_indices.push(effective.index);
                eligible.clear();
            }

            eligible.sort_unstable_by(|a, b| ranking.compare(a, b));
            if let Some(anchor) = eligible.first().copied() {
                let best_baseline_ns = anchor.biased_baseline_ns;
                let margin_ns =
                    (STREAM_PATH_MIN_MARGIN.as_nanos() as i128).max(best_baseline_ns.max(0) / 2);
                // The selected path gets first claim on its address pair.
                if let Some(pos) = eligible.iter().position(|c| c.path_id == effective.path_id) {
                    eligible[..=pos].rotate_right(1);
                }
                let mut seen_locals = HashMap::<_, BTreeSet<Option<IpAddr>>>::new();
                for c in eligible {
                    if c.path_id != effective.path_id
                        && c.biased_baseline_ns > best_baseline_ns.saturating_add(margin_ns)
                    {
                        continue;
                    }
                    if let Some(remote) = c.remote_ip {
                        let key = (remote.to_canonical(), is_public && c.is_tcp);
                        let locals = seen_locals.entry(key).or_default();
                        // Outside Public, an unknown source could be any NIC on this route.
                        if !is_public
                            && (locals.contains(&None)
                                || (c.local_ip.is_none() && !locals.is_empty()))
                        {
                            continue;
                        }
                        if !locals.insert(c.local_ip) {
                            continue;
                        }
                    }
                    decision.stream_indices.push(c.index);
                }
            }
        }
    }

    decision
}

#[cfg(test)]
mod member_fusion_selector_tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn idle_pruning_is_bounded_and_refreshes_do_not_accumulate() {
        let shards = ShardedMemory::default();
        let mut memory = shards.shard(42).lock().unwrap();
        let now = shards.started;
        for id in 0..32 {
            memory.touch(id, 1, now);
        }
        for _ in 0..100 {
            memory.touch(0, 1, now + Duration::from_secs(1));
        }
        assert_eq!(memory.by_age.len(), 32);
        let later = now + CONNECTION_MEMORY_IDLE_PRUNE;
        memory.touch(31, 2, later);
        assert_eq!(memory.connections[&31].network_generation, 2);
        drop(memory);
        for _ in 0..100 {
            shards.sweep_if_due(later);
        }
        let mut memory = shards.shard(42).lock().unwrap();
        assert_eq!(memory.connections.len(), 24);
        for _ in 0..3 {
            memory.prune(later);
        }
        assert_eq!(memory.connections.len(), 2);
        assert_eq!(memory.by_age.len(), 2);
        assert!(memory.connections.contains_key(&0));
    }

    #[test]
    fn initial_ranking_is_transitive_for_overlapping_tolerance_windows() {
        let ips = ["8.8.8.8", "192.168.1.1", "192.168.1.2"];
        let candidates: Vec<_> = ips
            .into_iter()
            .enumerate()
            .map(|(index, ip)| {
                make_candidate(
                    index,
                    index as u32,
                    ip.parse().unwrap(),
                    index == 1,
                    5 + 7 * index as u64,
                    5 + 7 * index as u64,
                )
            })
            .collect();
        let ranking = InitialRanking::new(&candidates, BTreeSet::new());
        for a in &candidates {
            for b in &candidates {
                for c in &candidates {
                    if !ranking.compare(a, b).is_gt() && !ranking.compare(b, c).is_gt() {
                        assert!(!ranking.compare(a, c).is_gt());
                    }
                    assert_eq!(ranking.compare(a, b), ranking.compare(b, a).reverse());
                }
            }
        }
        assert!(ranking.compare(&candidates[1], &candidates[0]).is_lt());
        assert!(ranking.compare(&candidates[0], &candidates[2]).is_lt());
    }

    fn evaluate_member_fusion<'round>(
        memory: &mut MemberFusionMemory,
        identity: &'round (usize, u64),
        is_client: Option<bool>,
        prefer_relay: bool,
        now: Instant,
        candidates: &[MemberCandidate],
    ) -> PathDecision<'round> {
        decide(
            memory,
            QualifiedRound {
                identity,
                is_client,
                prefer_relay,
                now,
                candidates,
            },
        )
    }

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
            preferred_peer_rank: None,
            is_current: false,
            is_suspect: false,
            fresh_ack: false,
            is_direct: true,
            is_tcp,
            is_hairpin: false,
            address_scope: iroh::address_scope::classify_ip_scope(ip).map(Scope::from),
            local_ip: None,
            remote_ip: Some(ip),
            remote_status: None,
            remote_status_seq: 0,
            rtt: Duration::from_millis(rtt_ms),
            baseline_rtt: baseline,
            biased_baseline_ns: biased_baseline(baseline, Some(ip)),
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
            preferred_peer_rank: None,
            is_current: false,
            is_suspect: false,
            fresh_ack: false,
            is_direct: false,
            is_tcp: false,
            is_hairpin: false,
            address_scope: None,
            local_ip: None,
            remote_ip: None,
            remote_status: None,
            remote_status_seq: 0,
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
        let d1 = evaluate_member_fusion(
            &mut mem,
            &(1, 0),
            Some(true),
            false,
            t0,
            &[relay.clone(), direct.clone()],
        );
        assert_eq!(d1.switch_to, Some(1));

        // Direct becomes suspect 100ms later -> 0 cooldown immediate failover to relay.
        let mut relay2 = make_relay(0, 1, 20);
        relay2.is_current = false;
        let mut direct2 = direct;
        direct2.is_current = true;
        direct2.is_suspect = true;
        let d2 = evaluate_member_fusion(
            &mut mem,
            &(1, 0),
            Some(true),
            false,
            t0 + Duration::from_millis(100),
            &[relay2, direct2],
        );
        assert_eq!(d2.switch_to, Some(0));
    }

    #[test]
    fn member_decide_promotes_higher_ranked_preferred_peer_and_fails_over_when_degraded() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();

        let mut fallback = make_relay(0, 10, 15);
        fallback.is_current = true;
        fallback.preferred_peer_rank = None;

        let mut preferred_1 = make_relay(1, 11, 50);
        preferred_1.preferred_peer_rank = Some(1);

        let mut preferred_0 = make_relay(2, 12, 80);
        preferred_0.preferred_peer_rank = Some(0);

        // Immediately promotes from unranked fallback to preferred_0 (rank 0) with 0 cooldown.
        let d1 = evaluate_member_fusion(
            &mut mem,
            &(77, 1),
            Some(true),
            false,
            t0,
            &[fallback.clone(), preferred_1.clone(), preferred_0.clone()],
        );
        assert_eq!(d1.switch_to, Some(2));

        // If rank 0 becomes degraded (PTO burst >= 3), fail over to rank 1 (preferred_1),
        // not unranked fallback despite fallback's lower RTT.
        let mut degraded_0 = preferred_0;
        degraded_0.is_current = true;
        degraded_0.pto_count = 3;
        fallback.is_current = false;

        let d2 = evaluate_member_fusion(
            &mut mem,
            &(77, 1),
            Some(true),
            false,
            t0 + Duration::from_secs(2),
            &[fallback, preferred_1, degraded_0],
        );
        assert_eq!(d2.switch_to, Some(1));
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
                &(7, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(sec),
                &[udp_lan.clone(), tcp_hairpin.clone(), tcp_lan.clone()],
            );
            assert_eq!(d.switch_to, None, "unexpected flap at sec {sec}");
            // stream_paths keeps LAN UDP and excludes both public hairpin and same-IP TCP.
            assert_eq!(d.stream_indices, vec![0]);
        }
    }

    #[test]
    fn spurious_events_count_for_streaming_but_not_for_selection() {
        use iroh::endpoint::Path;

        let mut memory = MemberFusionMemory::default();
        let start = Instant::now();
        let public = "8.8.8.8".parse().unwrap();
        let mut udp = make_candidate(0, 10, public, false, 20, 20);
        udp.is_current = true;
        let tcp = make_candidate(1, 11, public, true, 22, 22);
        let mut previous = StreamCounters::default();
        // The same 10% loss and three raw events per tick. Only the last
        // three ticks have enough non-spurious congestion to warrant escape.
        for tick in 0..=6u64 {
            let sample =
                Path::test_transport_sample(tick * 200, tick * 20, tick * 3, tick.min(3) * 3);
            let stream = StreamCounters {
                lost_packets: sample.lost_packets,
                raw_congestion_events: sample.raw_congestion_events,
            };
            assert_eq!(stream.delta_since(previous), if tick == 0 { 0 } else { 23 });
            previous = stream;
            udp.tx_datagrams = sample.tx_datagrams;
            udp.lost_packets = sample.lost_packets;
            udp.genuine_congestion_events = sample.effective_congestion_events;
            let decision = evaluate_member_fusion(
                &mut memory,
                &(96, 0),
                Some(true),
                false,
                start + Duration::from_secs(tick),
                &[udp.clone(), tcp.clone()],
            );
            assert_eq!(decision.switch_to, (tick == 6).then_some(1));
        }
        // Identical path IDs on a replacement connection start without backoff.
        let next = evaluate_member_fusion(
            &mut memory,
            &(97, 0),
            Some(true),
            false,
            start + Duration::from_secs(7),
            &[udp, tcp],
        );
        assert_eq!(next.switch_to, None);
        assert_eq!(next.stream_indices.first(), Some(&0));
        let corrected = Path::test_transport_sample(0, 0, 1, 2);
        assert_eq!(corrected.effective_congestion_events, 0);
        assert_eq!(corrected.raw_congestion_events, 1);
    }

    #[test]
    fn loaded_secondary_loses_split_eligibility_without_moving_primary() {
        let mut mem = MemberFusionMemory::default();
        let now = Instant::now();
        let mut a = make_candidate(0, 10, "8.8.8.8".parse().unwrap(), false, 20, 20);
        a.is_current = true;
        a.fresh_ack = true;
        let mut b = make_candidate(1, 11, "1.1.1.1".parse().unwrap(), false, 22, 22);
        b.fresh_ack = true;
        for tick in 0..=3 {
            b.tx_datagrams = tick * 500;
            b.lost_packets = tick * 50;
            b.genuine_congestion_events = tick * 5;
            let decision = evaluate_member_fusion(
                &mut mem,
                &(9, 0),
                Some(true),
                false,
                now + Duration::from_secs(tick),
                &[a.clone(), b.clone()],
            );
            assert_eq!(decision.switch_to, None);
            assert_eq!(
                decision.stream_indices,
                if tick < 3 { vec![0, 1] } else { vec![0] }
            );
        }
    }

    #[test]
    fn pending_backup_survives_suspect_alternative_but_not_new_status_or_topology() {
        let now = Instant::now();
        let ip = "8.8.8.8".parse().unwrap();
        for (superseded, generation, expected) in
            [(false, 0, Some(1)), (true, 0, None), (false, 1, None)]
        {
            let mut mem = MemberFusionMemory::default();
            let mut a = make_candidate(0, 10, ip, false, 20, 20);
            let mut b = make_candidate(1, 11, ip, true, 24, 24);
            a.is_current = true;
            a.remote_status = Some(PeerStatus::Available);
            a.remote_status_seq = 1;
            let mut select = |tick, generation, a, b| {
                let identity = (60, generation);
                let result = evaluate_member_fusion(
                    &mut mem,
                    &identity,
                    Some(true),
                    false,
                    now + Duration::from_secs(tick),
                    &[a, b],
                );
                if result.switch_to == Some(1) {
                    assert_eq!(result.stream_indices, vec![1]);
                }
                result.switch_to
            };
            assert_eq!(select(0, 0, a.clone(), b.clone()), None);
            a.remote_status = Some(PeerStatus::Backup);
            a.remote_status_seq = 2;
            b.remote_status = Some(PeerStatus::Available);
            b.remote_status_seq = 3;
            b.is_suspect = true;
            assert_eq!(select(1, 0, a.clone(), b.clone()), None);
            if superseded {
                a.remote_status = Some(PeerStatus::Available);
                a.remote_status_seq = 4;
            }
            b.is_suspect = false;
            assert_eq!(select(2, generation, a, b), expected);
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
        let d0 = evaluate_member_fusion(
            &mut mem,
            &(9, 0),
            Some(true),
            false,
            t0,
            &[udp.clone(), tcp.clone()],
        );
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
                &(9, 0),
                Some(true),
                false,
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
            &(9, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(10),
            &[udp_idle.clone(), tcp_active.clone()],
        );
        assert_eq!(d_hold.switch_to, None);

        // If TCP itself later becomes suspect -> 0 global cooldown, immediately fails over!
        tcp_active.is_suspect = true;
        let d_failover = evaluate_member_fusion(
            &mut mem,
            &(9, 0),
            Some(true),
            false,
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
            evaluate_member_fusion(
                &mut mem,
                &(12, 0),
                Some(true),
                false,
                t0,
                &[p_wifi.clone(), p_eth.clone()],
            )
            .switch_to,
            None
        );
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(12, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(4),
                &[p_wifi.clone(), p_eth.clone()],
            )
            .switch_to,
            None
        );
        // At t=5s: cleanly upgrades to Ethernet.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(12, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(5),
                &[p_wifi, p_eth],
            )
            .switch_to,
            Some(1)
        );

        // Two comparable distinct LAN NICs stay both eligible in stream_paths even when one is loaded.
        let mut nic1 = make_candidate(0, 10, wifi, false, 45, 3);
        nic1.is_current = true;
        let nic2 = make_candidate(1, 11, eth, false, 5, 4);
        let d_dual =
            evaluate_member_fusion(&mut mem, &(13, 0), Some(true), false, t0, &[nic1, nic2]);
        assert_eq!(d_dual.switch_to, None);
        assert_eq!(d_dual.stream_indices, vec![0, 1]);
    }

    #[test]
    fn degraded_backoff_survives_idle_fresh_ack_absence_and_clears_on_network_change() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 20));

        let mut udp = make_candidate(0, 10, pub_ip, false, 5, 5);
        udp.is_current = true;
        let tcp = make_candidate(1, 11, pub_ip, true, 40, 40);

        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(21, 0),
                Some(true),
                false,
                t0,
                &[udp.clone(), tcp.clone()],
            )
            .switch_to,
            None
        );
        // Hard PTO burst immediately marks UDP degraded (30s backoff) and escapes to TCP.
        udp.pto_count = 3;
        let d_escape = evaluate_member_fusion(
            &mut mem,
            &(21, 0),
            Some(true),
            false,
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
                &(21, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(3),
                &[tcp_active.clone()],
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
                &(21, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(sec),
                &[udp_idle.clone(), tcp_active_idx1.clone()],
            );
            assert_eq!(
                d.switch_to, None,
                "backoff must survive idle absence at sec {sec}"
            );
            assert_eq!(d.stream_indices, vec![1]);
        }

        // Access network change bumps network_generation -> immediately clears backoff!
        // Same-scope native UDP smoothly takes over after UDP_TAKEOVER_STABLE_DELAY (2s).
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(21, 1),
                Some(true),
                false,
                t0 + Duration::from_secs(13),
                &[udp_idle.clone(), tcp_active_idx1.clone()],
            )
            .switch_to,
            None
        );
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(21, 1),
                Some(true),
                false,
                t0 + Duration::from_secs(15),
                &[udp_idle, tcp_active_idx1],
            )
            .switch_to,
            Some(0)
        );
    }

    #[test]
    fn lan_stream_paths_distinguish_local_interfaces_to_the_same_peer_ip() {
        let remote = "192.168.1.20".parse().unwrap();
        let nic1 = Some("192.168.1.10".parse().unwrap());
        let nic2 = Some("192.168.2.10".parse().unwrap());
        for (udp_local, other_local, other_is_tcp, expected) in [
            (nic1, nic2, true, vec![0, 1]),
            (nic1, nic2, false, vec![0, 1]),
            (nic1, nic1, true, vec![0]),
            (None, nic2, true, vec![0]),
            (nic1, None, true, vec![0]),
        ] {
            let mut udp = make_candidate(0, 1, remote, false, 4, 4);
            udp.local_ip = udp_local;
            udp.is_current = true;
            let mut other = make_candidate(1, 2, remote, other_is_tcp, 4, 4);
            other.local_ip = other_local;
            let decision = evaluate_member_fusion(
                &mut MemberFusionMemory::default(),
                &(1, 0),
                Some(true),
                false,
                Instant::now(),
                &[udp, other],
            );
            assert_eq!(
                decision.stream_indices, expected,
                "local sources {udp_local:?} and {other_local:?}, second path TCP: {other_is_tcp}"
            );
        }
    }

    #[test]
    fn same_scope_exact_tie_prefers_native_udp_and_private_lan_vs_public_split_boundaries() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let v6 = IpAddr::V6("fe80::1".parse().unwrap());
        let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 20));

        // PrivateLan: native UDP never mixes same-IP TCP or link-local TCP into stream_paths.
        let mut udp_v4 = make_candidate(0, 1, v4, false, 4, 4);
        udp_v4.is_current = true;
        let tcp_v4 = make_candidate(1, 2, v4, true, 4, 4);
        let tcp_v6 = make_candidate(2, 3, v6, true, 6, 6);
        let d = evaluate_member_fusion(
            &mut mem,
            &(30, 0),
            Some(true),
            false,
            t0,
            &[udp_v4, tcp_v4, tcp_v6],
        );
        assert_eq!(d.switch_to, None);
        assert_eq!(d.stream_indices, vec![0]);

        // Exact tie in the same address scope prefers native UDP over TCP (ADR 0026).
        let udp_tie = make_candidate(0, 1, v4, false, 10, 10);
        let tcp_tie = make_candidate(1, 2, v4, true, 10, 10);
        let d_tie = evaluate_member_fusion(
            &mut mem,
            &(31, 0),
            Some(true),
            false,
            t0,
            &[udp_tie, tcp_tie],
        );
        assert_eq!(d_tie.switch_to, Some(0));

        // Public scope: same-IP healthy native UDP and healthy direct TCP ARE allowed to split
        // concurrently across streams!
        let mut pub_udp = make_candidate(0, 10, pub_ip, false, 20, 20);
        assert_eq!(pub_udp.address_scope, Some(Scope::Public));
        pub_udp.is_current = true;
        let pub_tcp = make_candidate(1, 11, pub_ip, true, 24, 24);
        assert_eq!(pub_tcp.address_scope, Some(Scope::Public));
        let d_pub = evaluate_member_fusion(
            &mut mem,
            &(32, 0),
            Some(true),
            false,
            t0,
            &[pub_udp, pub_tcp],
        );
        assert_eq!(d_pub.switch_to, None);
        assert_eq!(d_pub.stream_indices, vec![0, 1]);
    }

    #[test]
    fn overlay_100_64_is_classified_as_overlay_and_loses_tie_to_private_lan_and_public() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let public_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 10));
        let overlay_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));
        let overlay_ip2 = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 11));

        let lan = make_candidate(0, 1, lan_ip, false, 5, 5);
        let public = make_candidate(1, 2, public_ip, false, 5, 5);
        let overlay = make_candidate(2, 3, overlay_ip, false, 5, 5);

        assert_eq!(lan.address_scope, Some(Scope::PrivateLan));
        assert_eq!(public.address_scope, Some(Scope::Public));
        assert_eq!(overlay.address_scope, Some(Scope::Overlay));

        // PrivateLan beats Overlay within tie window.
        let d1 = evaluate_member_fusion(
            &mut mem,
            &(40, 0),
            Some(true),
            false,
            t0,
            &[overlay.clone(), lan.clone()],
        );
        assert_eq!(d1.switch_to, Some(lan.index));

        // Public beats Overlay within tie window.
        let d2 = evaluate_member_fusion(
            &mut mem,
            &(41, 0),
            Some(true),
            false,
            t0,
            &[overlay.clone(), public.clone()],
        );
        assert_eq!(d2.switch_to, Some(public.index));

        // Overlay paths never enter the high-priority multi-path direct split pool.
        let mut overlay_cur = overlay;
        overlay_cur.is_current = true;
        let overlay_peer = make_candidate(1, 5, overlay_ip2, false, 5, 5);
        let d_ov_split = evaluate_member_fusion(
            &mut mem,
            &(43, 0),
            Some(true),
            false,
            t0,
            &[overlay_cur.clone(), overlay_peer],
        );
        assert_eq!(d_ov_split.stream_indices, vec![overlay_cur.index]);

        // Current on Overlay stably upgrades to PrivateLan once PrivateLan appears.
        let lan_new = make_candidate(1, 4, lan_ip, false, 6, 6);
        let d3 = evaluate_member_fusion(
            &mut mem,
            &(42, 0),
            Some(true),
            false,
            t0,
            &[overlay_cur.clone(), lan_new.clone()],
        );
        assert_eq!(d3.switch_to, None);
        let d4 = evaluate_member_fusion(
            &mut mem,
            &(42, 0),
            Some(true),
            false,
            t0 + BASELINE_UPGRADE_UP_DELAY + Duration::from_millis(1),
            &[overlay_cur, lan_new],
        );
        assert_eq!(d4.switch_to, Some(1));
    }

    #[test]
    fn server_mirrors_client_announced_primary_path_and_eliminates_split() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let overlay = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));

        // Server currently prefers an overlay UDP path with slightly lower RTT (2ms),
        // while Client announced direct LAN TCP (PathId 7) as Available.
        let mut srv_overlay = make_candidate(0, 3, overlay, false, 2, 2);
        srv_overlay.is_current = true;
        srv_overlay.remote_status = Some(PeerStatus::Backup);
        srv_overlay.remote_status_seq = 1;
        let mut cli_tcp = make_candidate(1, 7, lan, true, 5, 5);
        cli_tcp.remote_status = Some(PeerStatus::Available);
        cli_tcp.remote_status_seq = 2;

        // Server mirrors Client's PathId 7 with zero cooldown!
        let d = evaluate_member_fusion(
            &mut mem,
            &(50, 0),
            Some(false),
            false,
            t0,
            &[srv_overlay.clone(), cli_tcp.clone()],
        );
        assert_eq!(d.switch_to, Some(1));

        // With PreferRelay policy, Server does NOT mirror a lower-priority direct path over a healthy relay.
        let mut relay = make_relay(0, 1, 15);
        relay.tier = 0;
        relay.is_current = true;
        let mut direct_adv = cli_tcp;
        direct_adv.tier = 1;
        let d_relay = evaluate_member_fusion(
            &mut mem,
            &(51, 0),
            Some(false),
            true,
            t0,
            &[relay, direct_adv],
        );
        assert_eq!(d_relay.switch_to, None);
    }

    #[test]
    fn reswitch_to_direct_shields_stale_backup_across_high_rtt_relay_and_ignores_historical_avail() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let overlay_ip = IpAddr::V4(Ipv4Addr::new(172, 29, 195, 110));

        // 1. Client and Server initially converged on Direct TCP (path 13, 55ms),
        //    with Relay (path 0, 780ms) as backup.
        let mut c_tcp = make_candidate(0, 13, overlay_ip, true, 55, 55);
        c_tcp.is_current = true;
        c_tcp.remote_status = Some(PeerStatus::Available);
        c_tcp.remote_status_seq = 1;
        let mut c_relay = make_relay(1, 0, 780);
        c_relay.remote_status = Some(PeerStatus::Backup);
        c_relay.remote_status_seq = 1;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(91, 0),
                Some(true),
                false,
                t0,
                &[c_tcp.clone(), c_relay.clone()],
            )
            .switch_to,
            None
        );

        // 2. Client briefly bounces to Relay (path 0), Server follows onto Relay (Available(0)),
        //    while path 13 still carries its historical Available(seq=1) until Server's Backup(13) arrives.
        c_tcp.is_current = false;
        c_relay.is_current = true;
        c_relay.remote_status = Some(PeerStatus::Available);
        c_relay.remote_status_seq = 2;
        let t1 = t0 + Duration::from_secs(1);
        let d_back = evaluate_member_fusion(
            &mut mem,
            &(91, 0),
            Some(true),
            false,
            t1,
            &[c_tcp.clone(), c_relay.clone()],
        );
        assert_eq!(
            d_back.switch_to,
            Some(0),
            "Client immediately re-selects healthy direct TCP over 780ms relay"
        );

        // 3. 700ms later (well over old 500ms cap, inside 2 * 780ms = 1560ms window),
        //    Server's delayed in-flight Backup(13, seq=3) arrives over the slow relay while
        //    Server is still reporting Available(0). Client must shield path 13 from 30s backoff.
        c_tcp.is_current = true;
        c_tcp.remote_status = Some(PeerStatus::Backup);
        c_tcp.remote_status_seq = 3;
        c_relay.is_current = false;
        let t2 = t1 + Duration::from_millis(700);
        let d_shielded = evaluate_member_fusion(
            &mut mem,
            &(91, 0),
            Some(true),
            false,
            t2,
            &[c_tcp, c_relay],
        );
        assert_eq!(
            d_shielded.switch_to, None,
            "stale in-flight Backup arriving over 780ms relay must not demote direct TCP"
        );
        assert!(
            !mem.connections[&91].paths[&13].is_degraded(t2 + Duration::from_secs(1)),
            "shielded direct TCP must not enter 30s..300s degradation backoff"
        );
    }

    #[test]
    fn bidirectional_health_veto_syncs_backoff_and_shields_inflight_race() {
        let mut mem_client = MemberFusionMemory::default();
        let mut mem_server = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 20));

        // Both Client and Server are converged on Public UDP (PathId 10); TCP (PathId 11) is backup.
        let mut c_udp = make_candidate(0, 10, pub_ip, false, 20, 20);
        c_udp.is_current = true;
        c_udp.remote_status = Some(PeerStatus::Available);
        c_udp.remote_status_seq = 1;
        let mut c_tcp = make_candidate(1, 11, pub_ip, true, 24, 24);
        c_tcp.remote_status = Some(PeerStatus::Backup);
        c_tcp.remote_status_seq = 1;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_client,
                &(60, 0),
                Some(true),
                false,
                t0,
                &[c_udp.clone(), c_tcp.clone()],
            )
            .switch_to,
            None
        );

        // Server detects one-way blackhole on UDP -> announces Backup(10) and Available(11).
        c_udp.remote_status = Some(PeerStatus::Backup);
        c_udp.remote_status_seq = 2;
        c_tcp.remote_status = Some(PeerStatus::Available);
        c_tcp.remote_status_seq = 3;
        let d_client_escape = evaluate_member_fusion(
            &mut mem_client,
            &(60, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(1),
            &[c_udp.clone(), c_tcp.clone()],
        );
        assert_eq!(d_client_escape.switch_to, Some(1));

        // UDP stays backed off on Client even after moving to TCP (no ping-pong back to blackhole).
        c_udp.is_current = false;
        c_tcp.is_current = true;
        let d_client_hold = evaluate_member_fusion(
            &mut mem_client,
            &(60, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(5),
            &[c_udp, c_tcp],
        );
        assert_eq!(d_client_hold.switch_to, None);
        assert_eq!(d_client_hold.stream_indices, vec![1]);

        // In-flight shield: Client switches from TCP(11) -> UDP(10) at t0; 50ms later a stale
        // Backup(10) arrives while Server still shows Available(11). Client must NOT demote UDP(10).
        let mut mem_shield = MemberFusionMemory::default();
        let mut sh_tcp = make_candidate(0, 11, pub_ip, true, 24, 24);
        sh_tcp.is_current = true;
        sh_tcp.remote_status = Some(PeerStatus::Available);
        sh_tcp.remote_status_seq = 1;
        let mut sh_udp = make_candidate(1, 10, pub_ip, false, 20, 20);
        // Trigger 2s lossless UDP takeover on Client.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_shield,
                &(61, 0),
                Some(true),
                false,
                t0,
                &[sh_tcp.clone(), sh_udp.clone()],
            )
            .switch_to,
            None
        );
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_shield,
                &(61, 0),
                Some(true),
                false,
                t0 + UDP_TAKEOVER_STABLE_DELAY,
                &[sh_tcp.clone(), sh_udp.clone()],
            )
            .switch_to,
            Some(1)
        );
        // 50ms later, stale Backup(10) arrives while Server still reports Available(11).
        sh_tcp.is_current = false;
        sh_udp.is_current = true;
        sh_udp.remote_status = Some(PeerStatus::Backup);
        sh_udp.remote_status_seq = 2;
        let d_shield = evaluate_member_fusion(
            &mut mem_shield,
            &(61, 0),
            Some(true),
            false,
            t0 + UDP_TAKEOVER_STABLE_DELAY + Duration::from_millis(50),
            &[sh_tcp, sh_udp],
        );
        assert_eq!(
            d_shield.switch_to, None,
            "stale in-flight Backup must not trigger ping-pong"
        );

        // Server side: Client escapes degraded direct UDP(10) to Relay(1) via Backup(10) + Available(1).
        // Server must BOTH mirror Relay(1) AND back off degraded UDP(10).
        let mut s_udp = make_candidate(0, 10, pub_ip, false, 20, 20);
        s_udp.is_current = true;
        s_udp.remote_status = Some(PeerStatus::Available);
        s_udp.remote_status_seq = 1;
        let mut s_relay = make_relay(1, 1, 30);
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_server,
                &(62, 0),
                Some(false),
                false,
                t0,
                &[s_udp.clone(), s_relay.clone()],
            )
            .switch_to,
            None
        );
        s_udp.remote_status = Some(PeerStatus::Backup);
        s_udp.remote_status_seq = 2;
        s_relay.remote_status = Some(PeerStatus::Available);
        s_relay.remote_status_seq = 3;
        let d_srv_escape = evaluate_member_fusion(
            &mut mem_server,
            &(62, 0),
            Some(false),
            false,
            t0 + Duration::from_secs(1),
            &[s_udp.clone(), s_relay.clone()],
        );
        assert_eq!(d_srv_escape.switch_to, Some(1));
        assert!(mem_server.connections[&62].paths[&10].is_degraded(t0 + Duration::from_secs(2)));

        // R2 edge 1: newly observed path already carrying a pre-existing Backup(seq=1)
        // must initialize last_remote_status_seq from the candidate and NOT trigger a false veto.
        let mut mem_init = MemberFusionMemory::default();
        let mut init_udp = make_candidate(0, 20, pub_ip, false, 15, 15);
        init_udp.is_current = true;
        init_udp.remote_status = Some(PeerStatus::Backup);
        init_udp.remote_status_seq = 1;
        let init_tcp = make_candidate(1, 21, pub_ip, true, 16, 16);
        let d_init = evaluate_member_fusion(
            &mut mem_init,
            &(63, 0),
            Some(false),
            false,
            t0,
            &[init_udp, init_tcp],
        );
        assert_eq!(d_init.switch_to, None);
        assert!(
            !mem_init.connections[&63].paths[&20].is_degraded(t0 + Duration::from_secs(1)),
            "pre-existing Backup on first observation must not trigger a false degradation veto"
        );

        // R2 edge 2: Client normal upgrade from healthy Public TCP -> same-scope native UDP
        // (even if UDP RTT is slightly higher than TCP) sends Backup(TCP) + Available(UDP).
        // Server must mirror UDP WITHOUT marking the healthy TCP as degraded, keeping TCP in
        // Public split pool.
        let mut mem_norm = MemberFusionMemory::default();
        let mut n_tcp = make_candidate(0, 30, pub_ip, true, 12, 12);
        n_tcp.is_current = true;
        n_tcp.remote_status = Some(PeerStatus::Available);
        n_tcp.remote_status_seq = 1;
        let mut n_udp = make_candidate(1, 31, pub_ip, false, 30, 30);
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_norm,
                &(64, 0),
                Some(false),
                false,
                t0,
                &[n_tcp.clone(), n_udp.clone()],
            )
            .switch_to,
            None
        );
        n_tcp.remote_status = Some(PeerStatus::Backup);
        n_tcp.remote_status_seq = 2;
        n_udp.remote_status = Some(PeerStatus::Available);
        n_udp.remote_status_seq = 3;
        let d_norm = evaluate_member_fusion(
            &mut mem_norm,
            &(64, 0),
            Some(false),
            false,
            t0 + Duration::from_secs(1),
            &[n_tcp, n_udp],
        );
        assert_eq!(
            d_norm.switch_to,
            Some(1),
            "Server must mirror Client's UDP upgrade"
        );
        assert!(
            !mem_norm.connections[&64].paths[&30].is_degraded(t0 + Duration::from_secs(2)),
            "healthy TCP demoted by normal same-scope UDP upgrade must NOT be marked degraded"
        );
        assert_eq!(
            d_norm.stream_indices,
            vec![1, 0],
            "healthy Public TCP must remain eligible in Public split pool"
        );
    }

    #[test]
    fn same_scope_native_udp_smoothly_takes_over_from_direct_tcp_after_2s_lossless_window() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));

        let mut tcp = make_candidate(0, 2, lan, true, 4, 4);
        tcp.is_current = true;
        let mut udp = make_candidate(1, 3, lan, false, 6, 6);

        // Start 2s lossless window at t0.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(70, 0),
                Some(true),
                false,
                t0,
                &[tcp.clone(), udp.clone()],
            )
            .switch_to,
            None
        );
        // At 1.5s: not yet 2s -> stays on TCP.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(70, 0),
                Some(true),
                false,
                t0 + Duration::from_millis(1500),
                &[tcp.clone(), udp.clone()],
            )
            .switch_to,
            None
        );
        // Packet loss on UDP at 1.8s resets the 2s lossless timer.
        udp.lost_packets = 1;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(70, 0),
                Some(true),
                false,
                t0 + Duration::from_millis(1800),
                &[tcp.clone(), udp.clone()],
            )
            .switch_to,
            None
        );
        // 1.9s after reset (t=3.7s): still waiting.
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(70, 0),
                Some(true),
                false,
                t0 + Duration::from_millis(3700),
                &[tcp.clone(), udp.clone()],
            )
            .switch_to,
            None
        );
        // 2.0s lossless after reset (t=3.8s): UDP smoothly takes over!
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(70, 0),
                Some(true),
                false,
                t0 + Duration::from_millis(3800),
                &[tcp, udp],
            )
            .switch_to,
            Some(1)
        );
    }

    #[test]
    fn nat_hairpin_excluded_and_sole_direct_bloat_escapes_to_healthy_relay() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_a = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 10));
        let pub_b = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 11));
        let pub_c = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 12));
        let pub_d = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 13));

        // All five comparable public paths qualify; the NAT hairpin duplicate does not.
        let mut p1 = make_candidate(0, 1, pub_b, false, 15, 15);
        assert_eq!(p1.address_scope, Some(Scope::Public));
        p1.is_current = true;
        let p2 = make_candidate(1, 2, pub_b, true, 16, 16);
        let mut hairpin = make_candidate(2, 3, pub_a, false, 14, 14);
        hairpin.is_hairpin = true;
        let p3 = make_candidate(3, 4, pub_c, false, 17, 17);
        let p4 = make_candidate(4, 5, pub_c, true, 18, 18);
        let p5 = make_candidate(5, 6, pub_d, false, 19, 19);

        let d = evaluate_member_fusion(
            &mut mem,
            &(80, 0),
            Some(true),
            false,
            t0,
            &[p1, p2, hairpin, p3, p4, p5],
        );
        // Within tolerance, the three native UDP paths rank ahead of both TCP paths.
        assert_eq!(d.stream_indices, vec![0, 3, 5, 1, 4]);

        // Bloated direct UDP escapes with 0 cooldown to a healthy direct alternative (e.g. Direct TCP),
        // while a stalled (sustained PTO) sole direct path escapes to a healthy relay.
        let mut bloated = make_candidate(0, 10, pub_b, false, 10, 10);
        bloated.is_current = true;
        let direct_tcp = make_candidate(1, 11, pub_b, true, 25, 25);
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(81, 0),
                Some(true),
                false,
                t0,
                &[bloated.clone(), direct_tcp.clone()],
            )
            .switch_to,
            None
        );
        let mut escaped = None;
        for step in 1..=3u64 {
            bloated.tx_datagrams += 100;
            bloated.rtt = Duration::from_millis(260);
            let res = evaluate_member_fusion(
                &mut mem,
                &(81, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(step),
                &[bloated.clone(), direct_tcp.clone()],
            );
            if step == 3 {
                escaped = res.switch_to;
            }
        }
        assert_eq!(
            escaped,
            Some(1),
            "bloated direct UDP must escape to healthy direct TCP alternative"
        );

        let mut stalled = make_candidate(0, 20, pub_b, false, 10, 10);
        stalled.is_current = true;
        let relay = make_relay(1, 1, 25);
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(82, 0),
                Some(true),
                false,
                t0,
                &[stalled.clone(), relay.clone()],
            )
            .switch_to,
            None
        );
        let mut relay_escaped = None;
        for step in 1..=3u64 {
            stalled.pto_count = 2;
            let res = evaluate_member_fusion(
                &mut mem,
                &(82, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(step),
                &[stalled.clone(), relay.clone()],
            );
            if step == 3 {
                relay_escaped = res.switch_to;
            }
        }
        assert_eq!(
            relay_escaped,
            Some(1),
            "stalled sole direct path (sustained PTO) must escape to healthy relay"
        );
    }

    #[test]
    fn server_defers_split_packet_backup_before_available_without_false_backoff() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 20));

        // Server starts converged on healthy Public TCP (30); same-scope native UDP (31) is open.
        let mut tcp = make_candidate(0, 30, pub_ip, true, 12, 12);
        tcp.is_current = true;
        tcp.remote_status = Some(PeerStatus::Available);
        tcp.remote_status_seq = 1;
        let mut udp = make_candidate(1, 31, pub_ip, false, 20, 20);
        udp.remote_status = Some(PeerStatus::Backup);
        udp.remote_status_seq = 1;

        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(90, 0),
                Some(false),
                false,
                t0,
                &[tcp.clone(), udp.clone()],
            )
            .switch_to,
            None
        );

        // Tick 1 (t1): PATH_STATUS_BACKUP(TCP) arrives BEFORE PATH_STATUS_AVAILABLE(UDP).
        // Server must defer the veto without putting healthy TCP into 30s backoff.
        let t1 = t0 + Duration::from_secs(1);
        tcp.remote_status = Some(PeerStatus::Backup);
        tcp.remote_status_seq = 2;
        let d_tick1 = evaluate_member_fusion(
            &mut mem,
            &(90, 0),
            Some(false),
            false,
            t1,
            &[tcp.clone(), udp.clone()],
        );
        assert!(
            !mem.connections[&90].paths[&30].is_degraded(t1 + Duration::from_secs(1)),
            "split-packet Backup(TCP) arriving before Available(UDP) must not immediately degrade TCP"
        );
        assert_eq!(
            mem.connections[&90].paths[&30].last_remote_status_seq, 1,
            "deferred veto must not advance last_remote_status_seq"
        );
        let _ = d_tick1;

        // Tick 2 (t1 + 30ms): PATH_STATUS_AVAILABLE(UDP) arrives.
        // Server mirrors UDP and recognizes normal same-scope upgrade, keeping TCP healthy!
        let t2 = t1 + Duration::from_millis(30);
        udp.remote_status = Some(PeerStatus::Available);
        udp.remote_status_seq = 3;
        let d_tick2 = evaluate_member_fusion(
            &mut mem,
            &(90, 0),
            Some(false),
            false,
            t2,
            &[tcp.clone(), udp.clone()],
        );
        assert_eq!(d_tick2.switch_to, Some(1));
        assert!(
            !mem.connections[&90].paths[&30].is_degraded(t2 + Duration::from_secs(1)),
            "TCP must NOT be in 30s backoff once Available(UDP) completes the normal upgrade"
        );
        assert_eq!(
            d_tick2.stream_indices,
            vec![1, 0],
            "healthy TCP must stay eligible in split pool"
        );

        // Contrast: solo Backup(current) with NO Available alternative arriving within
        // PEER_VETO_INFLIGHT_MIN DOES mark current degraded once the grace window expires.
        let mut mem_solo = MemberFusionMemory::default();
        let mut s_udp = make_candidate(0, 40, pub_ip, false, 15, 15);
        s_udp.is_current = true;
        s_udp.remote_status = Some(PeerStatus::Available);
        s_udp.remote_status_seq = 1;
        let s_relay = make_relay(1, 41, 30);
        assert_eq!(
            evaluate_member_fusion(
                &mut mem_solo,
                &(91, 0),
                Some(false),
                false,
                t0,
                &[s_udp.clone(), s_relay.clone()],
            )
            .switch_to,
            None
        );

        s_udp.remote_status = Some(PeerStatus::Backup);
        s_udp.remote_status_seq = 2;
        evaluate_member_fusion(
            &mut mem_solo,
            &(91, 0),
            Some(false),
            false,
            t1,
            &[s_udp.clone(), s_relay.clone()],
        );
        assert!(!mem_solo.connections[&91].paths[&40].is_degraded(t1 + Duration::from_millis(1)));

        let d_expired = evaluate_member_fusion(
            &mut mem_solo,
            &(91, 0),
            Some(false),
            false,
            t1 + PEER_VETO_INFLIGHT_MIN,
            &[s_udp, s_relay],
        );
        assert_eq!(d_expired.switch_to, Some(1));
        assert!(
            mem_solo.connections[&91].paths[&40]
                .is_degraded(t1 + PEER_VETO_INFLIGHT_MIN + Duration::from_secs(1)),
            "unpaired Backup(current) must mark degraded after PEER_VETO_INFLIGHT_MIN"
        );
    }

    #[test]
    fn pto_count_level_escalates_stepwise_and_does_not_re_escalate_while_degraded() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 44));

        let mut udp = make_candidate(0, 50, pub_ip, false, 10, 10);
        udp.is_current = true;
        let tcp = make_candidate(1, 51, pub_ip, true, 30, 30);

        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(92, 0),
                Some(true),
                false,
                t0,
                &[udp.clone(), tcp.clone()]
            )
            .switch_to,
            None
        );

        // Step-wise PTO escalation: 0 -> 1 -> 2 -> 3 across consecutive 1s samples.
        udp.pto_count = 1;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(92, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(1),
                &[udp.clone(), tcp.clone()],
            )
            .switch_to,
            None
        );
        assert!(!mem.connections[&92].paths[&50].is_degraded(t0 + Duration::from_secs(1)));

        udp.pto_count = 2;
        assert_eq!(
            evaluate_member_fusion(
                &mut mem,
                &(92, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(2),
                &[udp.clone(), tcp.clone()],
            )
            .switch_to,
            None
        );
        assert_eq!(
            mem.connections[&92].paths[&50].bad_streak, 1,
            "pto_count == 2 must count as a stall tick even when delta from prev_pto is 1"
        );
        assert!(!mem.connections[&92].paths[&50].is_degraded(t0 + Duration::from_secs(2)));

        udp.pto_count = 3;
        let d_hard = evaluate_member_fusion(
            &mut mem,
            &(92, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(3),
            &[udp.clone(), tcp.clone()],
        );
        assert_eq!(
            d_hard.switch_to,
            Some(1),
            "pto_count reaching 3 step-wise (1 -> 2 -> 3) must immediately trigger hard PTO escape"
        );
        assert!(mem.connections[&92].paths[&50].is_degraded(t0 + Duration::from_secs(4)));
        assert_eq!(mem.connections[&92].paths[&50].degrade_count, 1);

        // If the degraded path remains current on the next tick with pto_count still >= 3,
        // it must NOT re-escalate degrade_count every tick.
        let _ = evaluate_member_fusion(
            &mut mem,
            &(92, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(4),
            &[udp],
        );
        assert_eq!(
            mem.connections[&92].paths[&50].degrade_count, 1,
            "already-degraded path must not re-escalate degrade_count on every tick"
        );
    }

    #[test]
    fn sole_public_udp_does_not_fall_back_to_relay_on_congestion_or_bloat() {
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let pub_ip = IpAddr::V4(Ipv4Addr::new(112, 97, 81, 20));

        // Path 1 is the sole live direct physical public UDP path; Path 7 is a worse-scope
        // Overlay tunnel (e.g. OpenConnect/Tailscale) and Path 0 is a 350ms relay.
        let mut udp = make_candidate(0, 1, pub_ip, false, 20, 20);
        udp.is_current = true;
        udp.tx_datagrams = 100;
        let overlay = make_candidate(
            1,
            7,
            IpAddr::V4(Ipv4Addr::new(100, 64, 10, 8)),
            false,
            35,
            35,
        );
        let mut relay = make_candidate(2, 0, pub_ip, false, 350, 350);
        relay.is_direct = false;

        let d0 = evaluate_member_fusion(
            &mut mem,
            &(95, 0),
            Some(true),
            false,
            t0,
            &[udp.clone(), overlay.clone(), relay.clone()],
        );
        assert_eq!(d0.switch_to, None);

        // Mobile cellular uplink saturation: sustained 10% loss + genuine congestion events + 250ms bloat,
        // while pto_count stays 0 (path is alive and transferring bulk traffic).
        // With only worse-scope Overlay + Relay as fallback, severe_loss / extreme_bloat must NOT demote.
        for tick in 1..=5 {
            udp.tx_datagrams += 200;
            udp.lost_packets += 20;
            udp.genuine_congestion_events += 3;
            udp.rtt = Duration::from_millis(550);
            udp.pto_count = 0;
            let d = evaluate_member_fusion(
                &mut mem,
                &(95, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(tick),
                &[udp.clone(), overlay.clone(), relay.clone()],
            );
            assert_eq!(
                d.switch_to, None,
                "tick {tick}: sole live physical public UDP must NOT fall back to Overlay/Relay on congestion/bloat"
            );
        }

        // Hard dead-path blackhole (pto_count >= 3) MUST still escape immediately.
        udp.pto_count = 3;
        let d_dead = evaluate_member_fusion(
            &mut mem,
            &(95, 0),
            Some(true),
            false,
            t0 + Duration::from_secs(6),
            &[udp, overlay, relay],
        );
        assert_eq!(
            d_dead.switch_to,
            Some(1),
            "hard PTO blackhole on sole physical direct path must still escape immediately"
        );
    }

    #[test]
    fn degraded_overlay_yields_to_healthy_data_relay_while_healthy_overlay_beats_relay() {
        let carriers = CarrierClasses::native(false);
        let ip_carrier = Carrier::Ip;
        let relay_carrier = Carrier::Relay;
        // Tier hierarchy: P0 Direct (0) < Overlay (1) < DataRelay (2).
        assert_eq!(
            member_path_tier(
                &carriers,
                &ip_carrier,
                Some(Scope::PrivateLan),
                true,
                PathPreference::Quality
            ),
            0
        );
        assert_eq!(
            member_path_tier(
                &carriers,
                &ip_carrier,
                Some(Scope::Public),
                true,
                PathPreference::Quality
            ),
            0
        );
        assert_eq!(
            member_path_tier(
                &carriers,
                &ip_carrier,
                Some(Scope::Overlay),
                true,
                PathPreference::Quality
            ),
            1
        );
        assert_eq!(
            member_path_tier(
                &carriers,
                &relay_carrier,
                None,
                true,
                PathPreference::Quality
            ),
            2
        );

        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let overlay_ip = IpAddr::V4(Ipv4Addr::new(172, 29, 10, 5));
        let public_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

        // 1. Healthy physical Public (tier 0) strictly outranks Overlay (tier 1)
        // even when Overlay reports much lower RTT.
        let mut overlay_fast = make_candidate(0, 10, overlay_ip, false, 8, 8);
        overlay_fast.tier = 1;
        overlay_fast.is_current = true;
        let mut public_slower = make_candidate(1, 11, public_ip, false, 45, 45);
        public_slower.tier = 0;
        let d_pub = evaluate_member_fusion(
            &mut mem,
            &(210, 0),
            Some(true),
            false,
            t0,
            &[overlay_fast, public_slower],
        );
        assert_eq!(d_pub.switch_to, Some(1));

        // 2. Healthy low-latency Overlay (tier 1) still beats DataRelay (tier 2)
        // when no physical Public/PrivateLan direct path exists.
        let mut overlay_ok = make_candidate(0, 20, overlay_ip, false, 35, 35);
        overlay_ok.tier = 1;
        overlay_ok.is_current = true;
        let mut relay_ok = make_relay(1, 21, 25);
        relay_ok.tier = 2;
        for tick in 0..4u64 {
            overlay_ok.tx_datagrams = tick * 100;
            let d = evaluate_member_fusion(
                &mut mem,
                &(211, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(tick),
                &[overlay_ok.clone(), relay_ok.clone()],
            );
            assert_eq!(
                d.switch_to, None,
                "healthy overlay must beat relay at tick {tick}"
            );
        }

        // 3. Degraded Overlay (>500ms RTT stall while DataRelay is healthy 40ms)
        // yields to DataRelay after sustained bad ticks.
        let overlay_stall = {
            let mut c = make_candidate(0, 30, overlay_ip, false, 620, 600);
            c.address_scope = Some(Scope::Overlay);
            c.tier = 1;
            c.is_current = true;
            c
        };
        let mut relay_fast = make_relay(1, 31, 40);
        relay_fast.tier = 2;
        let mut switched = false;
        for tick in 0..=4u64 {
            let d = evaluate_member_fusion(
                &mut mem,
                &(212, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(tick),
                &[overlay_stall.clone(), relay_fast.clone()],
            );
            if d.switch_to == Some(1) {
                switched = true;
                break;
            }
        }
        assert!(
            switched,
            "overlay stuck at >500ms RTT must yield to healthy DataRelay"
        );

        // 4. Degraded Overlay (sustained high loss + congestion) yields to healthy DataRelay.
        let mut overlay_lossy = make_candidate(0, 40, overlay_ip, false, 45, 40);
        overlay_lossy.address_scope = Some(Scope::Overlay);
        overlay_lossy.tier = 1;
        overlay_lossy.is_current = true;
        let mut switched_loss = false;
        for tick in 0..=4u64 {
            overlay_lossy.tx_datagrams = tick * 200;
            overlay_lossy.lost_packets = tick * 30;
            overlay_lossy.genuine_congestion_events = tick * 3;
            let d = evaluate_member_fusion(
                &mut mem,
                &(213, 0),
                Some(true),
                false,
                t0 + Duration::from_secs(tick),
                &[overlay_lossy.clone(), relay_fast.clone()],
            );
            if d.switch_to == Some(1) {
                switched_loss = true;
                break;
            }
        }
        assert!(
            switched_loss,
            "lossy congested overlay must yield to healthy DataRelay"
        );
    }

    #[test]
    fn cross_kind_relay_priority_inversions_enforce_table_order() {
        let peer_pref = iroh::SecretKey::generate().public();
        let peer_opp = iroh::SecretKey::generate().public();
        let ext_a: iroh::RelayUrl = "https://relay-a.example.test/".parse().unwrap();
        let ext_b: iroh::RelayUrl = "https://relay-b.example.test/".parse().unwrap();

        let addr_pref = iroh::TransportAddr::Custom(crate::shared_member_relay::relay_address(
            peer_pref, [1; 16],
        ));
        let addr_opp = iroh::TransportAddr::Custom(crate::shared_member_relay::relay_address(
            peer_opp, [2; 16],
        ));
        let addr_ext_a = iroh::TransportAddr::Relay(ext_a.clone());
        let addr_ext_b = iroh::TransportAddr::Relay(ext_b.clone());

        // Inversion 1: ExternalRelay(0) > MemberOpportunistic(1) > PreferredPeer(2) > ExternalRelayGroup(3)
        let policy1 = RelayPriorityPolicy::from_ordered_relays([
            RelayPriorityEntry::ExternalRelay(ext_a.clone()),
            RelayPriorityEntry::MemberOpportunistic,
            RelayPriorityEntry::PreferredPeer(peer_pref),
            RelayPriorityEntry::ExternalRelayGroup(vec![ext_b.clone()]),
        ]);
        assert_eq!(policy1.relay_rank(&addr_ext_a), Some(0));
        assert_eq!(policy1.relay_rank(&addr_opp), Some(1));
        assert_eq!(policy1.relay_rank(&addr_pref), Some(2));
        assert_eq!(policy1.relay_rank(&addr_ext_b), Some(3));

        // Verify decide() promotes ExternalRelay(0) over MemberOpportunistic(1) and PreferredPeer(2).
        let mut mem = MemberFusionMemory::default();
        let t0 = Instant::now();
        let mut pref = make_relay(0, 50, 12);
        pref.is_current = true;
        pref.preferred_peer_rank = policy1.relay_rank(&addr_pref);
        let mut opp = make_relay(1, 51, 20);
        opp.preferred_peer_rank = policy1.relay_rank(&addr_opp);
        let mut ext = make_relay(2, 52, 85);
        ext.preferred_peer_rank = policy1.relay_rank(&addr_ext_a);

        let d1 = evaluate_member_fusion(
            &mut mem,
            &(220, 0),
            Some(true),
            false,
            t0,
            &[pref, opp, ext],
        );
        assert_eq!(d1.switch_to, Some(2));

        // Inversion 2: MemberOpportunistic(0) > ExternalRelay(1) > PreferredPeer(2)
        let policy2 = RelayPriorityPolicy::from_ordered_relays([
            RelayPriorityEntry::MemberOpportunistic,
            RelayPriorityEntry::ExternalRelay(ext_a),
            RelayPriorityEntry::PreferredPeer(peer_pref),
        ]);
        assert_eq!(policy2.relay_rank(&addr_opp), Some(0));
        assert_eq!(policy2.relay_rank(&addr_ext_a), Some(1));
        assert_eq!(policy2.relay_rank(&addr_pref), Some(2));

        let mut ext_cur = make_relay(0, 60, 15);
        ext_cur.is_current = true;
        ext_cur.preferred_peer_rank = policy2.relay_rank(&addr_ext_a);
        let mut opp_higher = make_relay(1, 61, 60);
        opp_higher.preferred_peer_rank = policy2.relay_rank(&addr_opp);
        let d2 = evaluate_member_fusion(
            &mut mem,
            &(221, 0),
            Some(true),
            false,
            t0,
            &[ext_cur, opp_higher],
        );
        assert_eq!(d2.switch_to, Some(1));
    }
}

#[cfg(test)]
mod unified_path_selection_tests {
    //! Domain scoring and selector round trips, without granting path admission.

    use super::{Carrier, CarrierClasses, PathPreference, PathScore, PathSelectionPolicy};
    #[cfg(feature = "rtc-probe")]
    use crate::rtc_transport;
    use crate::transport_ids::{
        MEMBER_DATA_TRANSPORT_ID, MEMBER_SIGNALING_TRANSPORT_ID, TCP_DATA_TRANSPORT_ID, tcp_address,
    };

    use std::time::Duration;

    const RTC: u64 = 0x6d696f727463;
    const UNKNOWN: u64 = 0x756e6b6e6f776e;

    fn custom(id: u64) -> Carrier {
        Carrier::Custom(id)
    }

    fn ip() -> Carrier {
        Carrier::Ip
    }

    fn relay() -> Carrier {
        Carrier::Relay
    }

    fn classes() -> CarrierClasses {
        CarrierClasses::new([TCP_DATA_TRANSPORT_ID, RTC], [MEMBER_DATA_TRANSPORT_ID])
    }

    impl PathScore {
        fn new(
            path: &Carrier,
            rtt: Duration,
            preference: PathPreference,
            carriers: &CarrierClasses,
        ) -> Self {
            Self(carriers.tier(path, preference), rtt)
        }
    }

    fn score(path: &Carrier, millis: u64, preference: PathPreference) -> PathScore {
        PathScore::new(path, Duration::from_millis(millis), preference, &classes())
    }

    #[test]
    fn quality_keeps_all_carriers_equal_and_requires_five_milliseconds() {
        let current = score(&relay(), 20, PathPreference::Quality);
        for path in [ip(), custom(RTC), custom(TCP_DATA_TRANSPORT_ID)] {
            assert!(!score(&path, 16, PathPreference::Quality).should_replace(Some(current)));
            assert!(score(&path, 15, PathPreference::Quality).should_replace(Some(current)));
            assert!(!score(&path, 20, PathPreference::Quality).should_replace(Some(current)));
            assert!(!score(&path, 21, PathPreference::Quality).should_replace(Some(current)));
            assert!(score(&path, 90, PathPreference::Quality).should_replace(None));
        }
        assert_eq!(
            score(&custom(RTC), 20, PathPreference::Quality),
            score(&relay(), 20, PathPreference::Quality)
        );
        assert!(
            score(&relay(), 15, PathPreference::Quality).should_replace(Some(score(
                &custom(RTC),
                20,
                PathPreference::Quality
            )))
        );
    }

    #[test]
    fn direct_preference_includes_installed_rtc_ip_and_legacy_tcp() {
        let current_relay = score(&relay(), 1, PathPreference::PreferDirect);
        for path in [ip(), custom(RTC), custom(TCP_DATA_TRANSPORT_ID)] {
            assert!(
                score(&path, 90, PathPreference::PreferDirect).should_replace(Some(current_relay))
            );
            assert!(
                !score(&relay(), 1, PathPreference::PreferDirect).should_replace(Some(score(
                    &path,
                    90,
                    PathPreference::PreferDirect
                )))
            );
        }
        let current_ip = score(&ip(), 20, PathPreference::PreferDirect);
        assert!(
            !score(&custom(RTC), 16, PathPreference::PreferDirect).should_replace(Some(current_ip))
        );
        assert!(
            score(&custom(RTC), 15, PathPreference::PreferDirect).should_replace(Some(current_ip))
        );
    }

    #[test]
    fn relay_preference_preserves_ordinary_and_explicit_member_data_classes() {
        let current_direct = score(&custom(RTC), 1, PathPreference::PreferRelay);
        for path in [relay(), custom(MEMBER_DATA_TRANSPORT_ID)] {
            assert!(
                score(&path, 90, PathPreference::PreferRelay).should_replace(Some(current_direct))
            );
            assert!(
                !score(&custom(RTC), 1, PathPreference::PreferRelay).should_replace(Some(score(
                    &path,
                    90,
                    PathPreference::PreferRelay
                )))
            );
        }
        let current_relay = score(&relay(), 20, PathPreference::PreferRelay);
        let member = custom(MEMBER_DATA_TRANSPORT_ID);
        assert!(
            !score(&member, 16, PathPreference::PreferRelay).should_replace(Some(current_relay))
        );
        assert!(
            score(&member, 15, PathPreference::PreferRelay).should_replace(Some(current_relay))
        );
    }

    #[test]
    fn signaling_unknown_and_uninstalled_rtc_receive_no_carrier_bias() {
        // The member signaling carrier remains absent from the installed DATA classes.
        for signal in [MEMBER_SIGNALING_TRANSPORT_ID, UNKNOWN] {
            let path = custom(signal);
            assert!(
                !score(&path, 1, PathPreference::PreferDirect).should_replace(Some(score(
                    &ip(),
                    90,
                    PathPreference::PreferDirect
                )))
            );
            assert!(
                !score(&path, 1, PathPreference::PreferRelay).should_replace(Some(score(
                    &relay(),
                    90,
                    PathPreference::PreferRelay
                )))
            );
        }
        let uninstalled = CarrierClasses::default();
        let rtc = PathScore::new(
            &custom(RTC),
            Duration::from_millis(1),
            PathPreference::PreferDirect,
            &uninstalled,
        );
        let current = PathScore::new(
            &ip(),
            Duration::from_millis(90),
            PathPreference::PreferDirect,
            &uninstalled,
        );
        assert!(!rtc.should_replace(Some(current)));
    }

    #[test]
    fn current_and_explicit_selector_apis_keep_interval_defaults_and_bounds() {
        let policy = PathSelectionPolicy::default();
        assert_eq!(policy.preference, PathPreference::Quality);
        assert_eq!(
            policy
                .selector_with_native_rtc(false)
                .unwrap()
                .reevaluation_interval(),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            policy
                .selector_with_carriers(classes())
                .unwrap()
                .reevaluation_interval(),
            Some(Duration::from_secs(1))
        );
        for interval in [249, 30_001] {
            let policy = PathSelectionPolicy {
                reevaluation_interval_ms: interval,
                ..policy.clone()
            };
            assert!(policy.selector_with_native_rtc(false).is_err());
            assert!(policy.selector_with_carriers(classes()).is_err());
        }
        for interval in [250, 30_000] {
            let policy = PathSelectionPolicy {
                reevaluation_interval_ms: interval,
                ..policy.clone()
            };
            assert_eq!(
                policy
                    .selector_with_carriers(classes())
                    .unwrap()
                    .reevaluation_interval(),
                Some(Duration::from_millis(interval))
            );
        }
    }

    #[cfg(feature = "rtc-probe")]
    #[test]
    fn native_installed_carrier_classes_rank_rtc_without_biasing_uninstalled_or_signaling() {
        let score = |classes: &CarrierClasses, path: &Carrier, ms, preference| {
            PathScore::new(path, Duration::from_millis(ms), preference, classes)
        };
        let installed = CarrierClasses::native(true);
        let uninstalled = CarrierClasses::native(false);
        let rtc = custom(rtc_transport::TRANSPORT_ID);
        let member = custom(MEMBER_DATA_TRANSPORT_ID);
        let current = score(&installed, &relay(), 1, PathPreference::PreferDirect);
        assert!(
            score(&installed, &rtc, 90, PathPreference::PreferDirect).should_replace(Some(current))
        );
        assert!(
            !score(&uninstalled, &rtc, 90, PathPreference::PreferDirect)
                .should_replace(Some(current))
        );
        assert!(
            !score(&installed, &member, 90, PathPreference::PreferDirect)
                .should_replace(Some(current))
        );
        assert!(
            score(&installed, &member, 90, PathPreference::PreferRelay).should_replace(Some(
                score(&installed, &rtc, 1, PathPreference::PreferRelay)
            ))
        );
        assert!(
            !score(
                &installed,
                &custom(MEMBER_SIGNALING_TRANSPORT_ID),
                90,
                PathPreference::PreferDirect
            )
            .should_replace(Some(current))
        );
        let quality = score(&installed, &relay(), 20, PathPreference::Quality);
        assert!(
            !score(&installed, &rtc, 16, PathPreference::Quality).should_replace(Some(quality))
        );
        assert!(score(&installed, &rtc, 15, PathPreference::Quality).should_replace(Some(quality)));
    }

    #[test]
    fn native_selector_maps_tcp_and_udp_observations_with_hysteresis() {
        use iroh::{TransportAddr, endpoint::transports::PathSelectionContext};

        for address in ["127.0.0.1:5000", "[::1]:5000"] {
            let remote = address.parse().unwrap();
            let udp = TransportAddr::Ip(remote);
            let tcp = TransportAddr::Custom(tcp_address(remote));
            let select = |current, udp_ms, tcp_ms: Option<u64>, prefer_udp| {
                let policy = PathSelectionPolicy {
                    preference: if prefer_udp {
                        PathPreference::PreferDirect
                    } else {
                        PathPreference::Quality
                    },
                    ..PathSelectionPolicy::default()
                };
                let selector = if prefer_udp {
                    policy.selector_with_carriers(CarrierClasses::default())
                } else {
                    policy.selector_with_native_rtc(false)
                }
                .unwrap();
                PathSelectionContext::test_observed_selection(
                    selector.as_ref(),
                    current,
                    &[
                        (udp.clone(), Some(Duration::from_millis(udp_ms))),
                        (tcp.clone(), tcp_ms.map(Duration::from_millis)),
                    ],
                )
            };
            assert_eq!(select(None, 20, Some(20), false), Some(0));
            assert_eq!(select(None, 19, Some(20), false), Some(0));
            assert_eq!(select(None, 20, Some(19), false), Some(1));
            assert_eq!(select(None, 20, Some(1), true), Some(0));
            assert_eq!(select(None, 20, None, false), Some(0));
            assert_eq!(select(Some(0), 20, Some(20), false), None);
            assert_eq!(select(Some(0), 20, Some(16), false), None);
            assert_eq!(select(Some(0), 20, Some(15), false), Some(1));
            assert_eq!(select(Some(1), 15, Some(20), false), Some(0));
        }
    }

    #[test]
    fn ordered_preferred_peer_relay_priority_outranks_fallback_and_lower_external_relay() {
        use super::{RelayPriorityEntry, RelayPriorityPolicy};
        use crate::shared_member_relay::relay_address;
        use iroh::{TransportAddr, endpoint::transports::PathSelectionContext};

        let p0 = iroh::SecretKey::generate().public();
        let p1 = iroh::SecretKey::generate().public();
        let fallback = iroh::SecretKey::generate().public();
        let ext_low: iroh::RelayUrl = "https://low.relay.example/".parse().unwrap();
        let ext_high: iroh::RelayUrl = "https://high.relay.example/".parse().unwrap();

        let addr_p0 = TransportAddr::Custom(relay_address(p0, [1; 16]));
        let addr_p1 = TransportAddr::Custom(relay_address(p1, [2; 16]));
        let addr_fallback = TransportAddr::Custom(relay_address(fallback, [3; 16]));
        let addr_ext_low = TransportAddr::Relay(ext_low.clone());
        let addr_ext_high = TransportAddr::Relay(ext_high.clone());

        // Table order: p0 (rank 0) > p1 (rank 1) > ext_low (rank 2) > unranked fallback (None).
        let priority = RelayPriorityPolicy::from_ordered_relays([
            RelayPriorityEntry::PreferredPeer(p0),
            RelayPriorityEntry::PreferredPeer(p1),
            RelayPriorityEntry::ExternalRelay(ext_low.clone()),
        ]);
        assert_eq!(priority.relay_rank(&addr_p0), Some(0));
        assert_eq!(priority.relay_rank(&addr_p1), Some(1));
        assert_eq!(priority.relay_rank(&addr_ext_low), Some(2));
        assert_eq!(priority.relay_rank(&addr_fallback), None);

        let selector = PathSelectionPolicy::default()
            .native_selector_with_relay_priority(false, priority)
            .unwrap();

        // Even when fallback and ext_low have much lower RTT, rank 0 (p0) wins.
        assert_eq!(
            PathSelectionContext::test_observed_selection(
                selector.as_ref(),
                None,
                &[
                    (addr_fallback.clone(), Some(Duration::from_millis(5))),
                    (addr_ext_low.clone(), Some(Duration::from_millis(10))),
                    (addr_p1.clone(), Some(Duration::from_millis(40))),
                    (addr_p0.clone(), Some(Duration::from_millis(90))),
                ],
            ),
            Some(3),
        );

        // When currently on unranked fallback (idx 0) and p1 (idx 2) is open, switch to p1.
        assert_eq!(
            PathSelectionContext::test_observed_selection(
                selector.as_ref(),
                Some(0),
                &[
                    (addr_fallback.clone(), Some(Duration::from_millis(5))),
                    (addr_ext_low.clone(), Some(Duration::from_millis(10))),
                    (addr_p1.clone(), Some(Duration::from_millis(80))),
                ],
            ),
            Some(2),
        );

        // When an external relay is explicitly ranked above a preferred peer, honor table order.
        let ext_first = RelayPriorityPolicy::from_ordered_relays([
            RelayPriorityEntry::ExternalRelay(ext_high),
            RelayPriorityEntry::PreferredPeer(p0),
        ]);
        let ext_first_selector = PathSelectionPolicy::default()
            .native_selector_with_relay_priority(false, ext_first)
            .unwrap();
        assert_eq!(
            PathSelectionContext::test_observed_selection(
                ext_first_selector.as_ref(),
                None,
                &[
                    (addr_p0.clone(), Some(Duration::from_millis(10))),
                    (addr_ext_high.clone(), Some(Duration::from_millis(75))),
                ],
            ),
            Some(1),
        );
    }
}

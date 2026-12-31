//! The MID1 consumer on a selected native or browser member session.
use crate::member_data_wire::{self as wire, Route};
use futures_util::{Stream, StreamExt, stream};
use iroh::{
    EndpointId,
    endpoint::{
        MemberConnection, MemberStream, WeakConnectionHandle,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use n0_future::time::{Instant, sleep, timeout};
use n0_watcher::{Direct, Watchable};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_util::sync::{CancellationToken, PollSender};

pub const FIND: u8 = 0;
pub const ATTACH: u8 = 1;
pub const OFFER: u8 = 2;
/// Provider pressure request on a separate relay stream, scoped to one ATTACH.
pub const RELEASE_IDLE: u8 = 3;
pub const STREAM_SETUP: Duration = Duration::from_secs(5);

/// Plan both sides of FIND under the provider's registration lock. Include
/// reserved peers, and never choose either requested peer for displacement.
pub fn registration_shortfall(
    registered: &BTreeSet<EndpointId>,
    limit: usize,
    source: EndpointId,
    destination: EndpointId,
) -> io::Result<usize> {
    if source == destination || limit < 2 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let missing = usize::from(!registered.contains(&source))
        + usize::from(!registered.contains(&destination));
    Ok((registered.len() + missing).saturating_sub(limit))
}

/// Ask the registration owner for explicit last-user evidence. A positive
/// reply retires only this route. Recheck capacity before admitting the pair.
pub async fn request_idle_release(outer: &MemberConnection, route: Route) -> io::Result<bool> {
    if !eligible_outer(outer) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    timeout(STREAM_SETUP, async {
        let mut stream = outer.open_relay_bi().await?;
        let (send, recv) = stream.streams();
        send.write_all(&[RELEASE_IDLE]).await?;
        send.write_all(&route).await?;
        send.finish().map_err(io::Error::other)?;
        let mut answer = [0];
        recv.read_exact(&mut answer)
            .await
            .map_err(io::Error::other)?;
        match answer[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

/// A buffered outer stream must give its ready egress/inner QUIC driver a turn
/// before filling the datagram queue in one poll. This is a work batch bound,
/// independent of time or traffic rate; genuinely full targets still drop.
#[derive(Default)]
pub struct ReceiveBatch(usize);

impl ReceiveBatch {
    pub async fn next(&mut self) {
        if self.0 < wire::QUEUE_DEPTH / 2 {
            self.0 += 1;
            return;
        }
        self.0 = 1;
        // Tokio defers this wake until ready tasks and its driver have run.
        // A direct self-wake can otherwise reclaim the native LIFO slot before
        // the egress task whose queue the previous batch just filled.
        #[cfg(not(target_arch = "wasm32"))]
        tokio::task::yield_now().await;
        // The browser executor schedules self-wakes at the back of its FIFO
        // microtask queue; it has no Tokio runtime/LIFO slot to defer through.
        #[cfg(target_arch = "wasm32")]
        {
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if std::mem::replace(&mut yielded, true) {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
    }
}

pub fn relay_address(via: EndpointId, route: Route) -> CustomAddr {
    CustomAddr::from_parts(
        wire::DATA_TRANSPORT_ID,
        &wire::address_data(via.as_bytes(), route),
    )
}

fn relay_via_bytes(address: &CustomAddr) -> Option<&[u8; 32]> {
    if address.id() != wire::DATA_TRANSPORT_ID || address.data().len() != 48 {
        return None;
    }
    address.data()[..32].try_into().ok()
}

pub fn relay_via(address: &CustomAddr) -> Option<EndpointId> {
    EndpointId::from_bytes(relay_via_bytes(address)?).ok()
}

/// Deduplicate preferred member relay peers while preserving their exact table order.
fn normalize_preferred_peers(peers: Vec<EndpointId>) -> Vec<EndpointId> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::with_capacity(peers.len());
    for peer in peers {
        if seen.insert(peer) {
            normalized.push(peer);
        }
    }
    normalized
}

/// Compute the explicit 0-based priority rank for a preferred member relay peer.
pub fn preferred_peer_rank(peer: EndpointId, preferred_peers: &[EndpointId]) -> Option<u16> {
    preferred_peers
        .iter()
        .position(|&candidate| candidate == peer)
        .and_then(|index| u16::try_from(index).ok())
}

/// Stably order member relay candidates so user-ordered `PreferredPeer` entries
/// appear first in exact table order, followed by unranked fallback member relays.
pub fn sort_member_relay_peers(peers: &mut [EndpointId], preferred_peers: &[EndpointId]) {
    if preferred_peers.is_empty() {
        return;
    }
    peers.sort_by_key(|peer| preferred_peer_rank(*peer, preferred_peers).unwrap_or(u16::MAX));
}

fn has_member_relay(connection: &MemberConnection) -> bool {
    connection
        .connection()
        .has_open_custom_path(wire::DATA_TRANSPORT_ID)
}

/// Returns `true` only for `P0 Direct` transport addresses (direct UDP IP,
/// direct TCP, or direct WebRTC when `rtc-probe` is enabled). Strictly rejects
/// external `iroh-relay`, nested `MID1` member-relay, and signaling carriers.
pub(crate) fn is_p0_direct_addr(address: &iroh::TransportAddr) -> bool {
    match address {
        iroh::TransportAddr::Ip(_) => true,
        iroh::TransportAddr::Custom(custom) => {
            if custom.id() == crate::transport_ids::TCP_DATA_TRANSPORT_ID {
                return true;
            }
            #[cfg(all(not(target_arch = "wasm32"), feature = "rtc-probe"))]
            if custom.id() == crate::rtc_transport::TRANSPORT_ID {
                return true;
            }
            false
        }
        _ => false,
    }
}

fn outer_paths_are_p0_direct<A: std::borrow::Borrow<iroh::TransportAddr>>(
    paths: impl IntoIterator<Item = (A, bool, bool)>,
) -> bool {
    let mut has_selected = false;
    let mut selected_p0_direct = false;
    let mut acked_p0_direct = false;
    for (address, is_selected, has_ack) in paths {
        let p0_direct = is_p0_direct_addr(address.borrow());
        if is_selected {
            has_selected = true;
            if p0_direct {
                selected_p0_direct = true;
            }
        }
        if has_ack && p0_direct {
            acked_p0_direct = true;
        }
    }
    if has_selected {
        selected_p0_direct
    } else {
        acked_p0_direct
    }
}

/// An outer member session is eligible to carry/forward `MID1` circuits only
/// while it is open, does not itself carry a `MID1` path, and currently runs on
/// a healthy `P0 Direct` transport (never nested over `iroh-relay` or `MID1`).
pub fn eligible_outer(connection: &MemberConnection) -> bool {
    if connection.close_reason().is_some() || has_member_relay(connection) {
        return false;
    }
    let paths = connection.paths();
    outer_paths_are_p0_direct(paths.iter().map(|path| {
        (
            path.remote_addr().clone(),
            path.is_selected(),
            path.stats().acknowledgment.is_some(),
        )
    }))
}

pub async fn read_operation(stream: &mut MemberStream) -> io::Result<u8> {
    let mut operation = [0];
    timeout(STREAM_SETUP, stream.streams().1.read_exact(&mut operation))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(io::Error::other)?;
    Ok(operation[0])
}

#[derive(Clone, Debug)]
pub struct Outer {
    pub connection: MemberConnection,
    #[cfg(not(target_arch = "wasm32"))]
    pub register: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug)]
struct Packet {
    route: Route,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct Received {
    via: EndpointId,
    link: Arc<Link>,
    packet: Packet,
}

type Retire = Box<dyn FnOnce() + Send + Sync>;

#[derive(Default)]
struct Mapping {
    owners: usize,
    callbacks: Vec<Retire>,
}

#[derive(Default)]
struct MappingBook(Mutex<BTreeMap<CustomAddr, Mapping>>);

impl std::fmt::Debug for MappingBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappingBook").finish_non_exhaustive()
    }
}

// Claim addresses before exposing them to iroh. Another installed MID1
// carrier can use the same transport ID, so ID alone is not ownership.
// A remote route may span several successive local attachments.
#[derive(Debug)]
struct LinkMappings {
    book: Arc<MappingBook>,
    via: EndpointId,
    routes: Mutex<BTreeSet<Route>>,
}

impl LinkMappings {
    fn new(book: &Arc<MappingBook>, via: EndpointId, local: Route) -> Self {
        let mappings = Self {
            book: book.clone(),
            via,
            routes: Mutex::default(),
        };
        mappings.claim(local);
        mappings
    }

    fn owns(&self, route: Route) -> bool {
        self.routes.lock().unwrap().contains(&route)
    }

    fn claim(&self, route: Route) {
        let mut routes = self.routes.lock().unwrap();
        if routes.insert(route) {
            let address = relay_address(self.via, route);
            self.book
                .0
                .lock()
                .unwrap()
                .entry(address)
                .or_default()
                .owners += 1;
        }
    }
}

impl Drop for LinkMappings {
    fn drop(&mut self) {
        let mut retired = Vec::new();
        {
            let mut book = self.book.0.lock().unwrap();
            for &route in self.routes.get_mut().unwrap().iter() {
                let address = relay_address(self.via, route);
                let mapping = book.get_mut(&address).expect("claimed MID1 route");
                mapping.owners -= 1;
                if mapping.owners == 0 {
                    retired.extend(book.remove(&address).unwrap().callbacks);
                }
            }
        }
        for retire in retired {
            retire();
        }
    }
}

#[derive(Debug)]
struct Link {
    mappings: LinkMappings,
    route: Route,
    original: WeakConnectionHandle,
    stopped: CancellationToken,
    outbound: mpsc::Sender<Packet>,
}

impl Link {
    fn live(&self) -> bool {
        !self.stopped.is_cancelled() && self.original.is_open()
    }
}

const FIND_CONCURRENCY: usize = 16;
const MISS_LIMIT: usize = 128;
const RECHECK: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
struct Searches {
    pending: BTreeMap<EndpointId, watch::Receiver<Option<CustomAddr>>>,
    misses: VecDeque<(EndpointId, Instant)>,
}

impl Searches {
    fn missed(&mut self, peer: EndpointId, now: Instant) -> bool {
        while self.misses.front().is_some_and(|(_, until)| *until <= now) {
            self.misses.pop_front();
        }
        self.misses.iter().any(|(target, _)| *target == peer)
    }

    fn finish(&mut self, peer: EndpointId, found: bool, now: Instant) {
        self.misses.retain(|(target, _)| *target != peer);
        if !found {
            if self.misses.len() == MISS_LIMIT {
                self.misses.pop_front();
            }
            self.misses.push_back((peer, now + RECHECK));
        }
    }
}

#[derive(Debug)]
struct Generation {
    revision: u64,
    retired: CancellationToken,
    searches: Mutex<Searches>,
}

impl Generation {
    fn new(revision: u64) -> Self {
        Self {
            revision,
            retired: CancellationToken::new(),
            searches: Mutex::default(),
        }
    }
}

// Cancellation (including a dropped candidate stream) must release the pair.
// A follower can then take over within its own deadline.
struct Lookup<'a> {
    generation: &'a Generation,
    peer: EndpointId,
    result: watch::Sender<Option<CustomAddr>>,
}

impl Drop for Lookup<'_> {
    fn drop(&mut self) {
        self.generation
            .searches
            .lock()
            .unwrap()
            .pending
            .remove(&self.peer);
    }
}

#[derive(Debug)]
struct Tracked {
    outer: Outer,
    generation: Arc<Generation>,
}

#[derive(Debug)]
struct State {
    enabled: Option<CancellationToken>,
    /// User-ordered `DataRelayRule::PreferredPeer` peers (index 0 is highest priority).
    preferred_peers: Vec<EndpointId>,
    outers: BTreeMap<EndpointId, Tracked>,
    // Live revisions only. Coalesced watch notifications cannot lose an
    // addition; a removed generation cannot be rediscovered by a late wake.
    additions: BTreeMap<u64, EndpointId>,
    revision: u64,
    enabled_at: u64,
    links: BTreeMap<EndpointId, Arc<Link>>,
    // path_abandoned is the last-user notification, not a per-path count.
    associated: BTreeMap<CustomAddr, LinkMappings>,
    // Set only by a matching last-user callback, never by a quiet timer.
    idle: BTreeMap<EndpointId, Route>,
    incoming: Option<mpsc::Sender<Received>>,
}

impl State {
    fn preferred_peer_rank(&self, peer: EndpointId) -> Option<u16> {
        preferred_peer_rank(peer, &self.preferred_peers)
    }

    fn remove_outer(&mut self, peer: EndpointId) {
        if let Some(old) = self.outers.remove(&peer) {
            old.generation.retired.cancel();
            self.additions.remove(&old.generation.revision);
        }
        MemberRelay::retire_link(self, peer);
    }

    fn changed_since(&self, cursor: &mut u64, peer: EndpointId) -> Vec<EndpointId> {
        use std::ops::Bound::{Excluded, Unbounded};
        let after = if *cursor < self.enabled_at {
            0
        } else {
            *cursor
        };
        *cursor = self.revision;
        let mut changed: Vec<EndpointId> = self
            .additions
            .range((Excluded(after), Unbounded))
            .filter_map(|(_, &via)| (via != peer).then_some(via))
            .collect();
        sort_member_relay_peers(&mut changed, &self.preferred_peers);
        changed
    }
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    addresses: Watchable<Vec<CustomAddr>>,
    topology: watch::Sender<()>,
    budget: Semaphore,
    mappings: Arc<MappingBook>,
    preserve_consumer_depth: AtomicUsize,
}

/// One endpoint transport whose registrations come and go with its outer sessions.
#[derive(Clone, Debug)]
pub struct MemberRelay(Arc<Shared>);

impl MemberRelay {
    pub fn new(enabled: bool) -> Self {
        Self::new_with_preferred_peers(enabled, Vec::new())
    }

    /// Construct a member relay transport with an explicit user-ordered list of
    /// `PreferredPeer` relay candidates.
    pub fn new_with_preferred_peers(enabled: bool, preferred_peers: Vec<EndpointId>) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                enabled: enabled.then(CancellationToken::new),
                preferred_peers: normalize_preferred_peers(preferred_peers),
                outers: BTreeMap::new(),
                additions: BTreeMap::new(),
                revision: 0,
                enabled_at: 0,
                links: BTreeMap::new(),
                associated: BTreeMap::new(),
                idle: BTreeMap::new(),
                incoming: None,
            }),
            addresses: Watchable::new(Vec::new()),
            topology: watch::Sender::new(()),
            budget: Semaphore::new(FIND_CONCURRENCY),
            mappings: Arc::default(),
            preserve_consumer_depth: AtomicUsize::new(0),
        }))
    }

    /// Update the user-ordered `PreferredPeer` list live. Re-publishes active
    /// relay links in priority order and wakes candidate discovery.
    pub fn set_preferred_peers(&self, preferred_peers: Vec<EndpointId>) {
        let normalized = normalize_preferred_peers(preferred_peers);
        let changed = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.preferred_peers == normalized {
                false
            } else {
                state.preferred_peers = normalized;
                state.revision += 1;
                state.enabled_at = state.revision;
                self.publish(&state);
                true
            }
        };
        if changed {
            self.wake_topology();
        }
    }

    /// Current user-ordered `PreferredPeer` list.
    pub fn preferred_peers(&self) -> Vec<EndpointId> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .preferred_peers
            .clone()
    }

    /// Explicit 0-based priority rank for `peer`, or `None` for unranked fallback relays.
    pub fn preferred_peer_rank(&self, peer: EndpointId) -> Option<u16> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .preferred_peer_rank(peer)
    }

    pub fn enabled(&self) -> bool {
        self.0.state.lock().unwrap().enabled.is_some()
    }

    /// Execute `f` while preserving consumer `MID1` transport state against
    /// `set_enabled(false)` calls (e.g. when pausing third-party forwarding on
    /// a metered network under ADR-0023/ADR-0040 without tearing down live
    /// outbound consumer circuits).
    pub fn with_consumer_preserved<R>(&self, preserve: bool, f: impl FnOnce() -> R) -> R {
        struct Guard<'a>(&'a AtomicUsize);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _guard = preserve.then(|| {
            self.0.preserve_consumer_depth.fetch_add(1, Ordering::AcqRel);
            Guard(&self.0.preserve_consumer_depth)
        });
        f()
    }

    pub fn set_enabled(&self, enabled: bool) {
        if !enabled && self.0.preserve_consumer_depth.load(Ordering::Acquire) > 0 {
            return;
        }
        {
            let mut state = self.0.state.lock().unwrap();
            if enabled == state.enabled.is_some() {
                return;
            }
            if let Some(epoch) = state.enabled.take() {
                epoch.cancel();
            }
            state.revision += 1;
            state.enabled_at = state.revision;
            for tracked in state.outers.values_mut() {
                tracked.generation.retired.cancel();
                tracked.generation = Arc::new(Generation::new(tracked.generation.revision));
            }
            state.links.clear();
            state.idle.clear();
            self.publish(&state);
            state.enabled = enabled.then(CancellationToken::new);
        }
        self.wake_topology();
    }

    fn wake_topology(&self) {
        self.0.topology.send_modify(|_| {});
    }

    pub fn track(&self, connection: &MemberConnection) -> OuterRegistration {
        let peer = connection.remote_id();
        let mut state = self.0.state.lock().unwrap();
        state.remove_outer(peer);
        state.revision += 1;
        let revision = state.revision;
        state.additions.insert(revision, peer);
        state.outers.insert(
            peer,
            Tracked {
                generation: Arc::new(Generation::new(revision)),
                outer: Outer {
                    connection: connection.clone(),
                    #[cfg(not(target_arch = "wasm32"))]
                    register: Default::default(),
                },
            },
        );
        self.publish(&state);
        drop(state);
        self.wake_topology();
        OuterRegistration {
            relay: self.clone(),
            peer,
            revision,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn outer(&self, peer: EndpointId) -> Option<Outer> {
        self.0
            .state
            .lock()
            .unwrap()
            .outers
            .get(&peer)
            .map(|tracked| tracked.outer.clone())
    }

    fn retire_link(state: &mut State, via: EndpointId) {
        state.idle.remove(&via);
        if let Some(link) = state.links.remove(&via) {
            link.stopped.cancel();
        }
    }

    fn publish(&self, state: &State) {
        let mut live_links: Vec<(Option<u16>, EndpointId, Route)> = state
            .links
            .iter()
            .filter(|(_, link)| link.live())
            .map(|(via, link)| (state.preferred_peer_rank(*via), *via, link.route))
            .collect();
        live_links.sort_by_key(|(rank, via, _)| (rank.unwrap_or(u16::MAX), *via));
        let _ = self.0.addresses.set(
            live_links
                .into_iter()
                .map(|(_, via, route)| relay_address(via, route))
                .collect(),
        );
    }

    fn link(&self, via: &[u8; 32]) -> Option<(EndpointId, Arc<Link>)> {
        // The current map only contains typed identities from admitted outer
        // sessions. Borrow the wire bytes to find that already validated key.
        self.0
            .state
            .lock()
            .unwrap()
            .links
            .get_key_value(via)
            .filter(|(_, link)| link.live())
            .map(|(&id, link)| (id, link.clone()))
    }

    fn send_link(&self, address: &CustomAddr) -> Option<(EndpointId, Arc<Link>)> {
        let via = relay_via_bytes(address)?;
        let state = self.0.state.lock().unwrap();
        let (&id, link) = state.links.get_key_value(via)?;
        if !link.live() {
            return None;
        }
        if state.associated.contains_key(address) {
            let route = address.data()[32..].try_into().expect("MID1 route");
            if !link.mappings.owns(route) {
                // A retired path still pins the old mappings, not permission
                // to send through an unrelated replacement registration.
                return None;
            }
        }
        Some((id, link.clone()))
    }

    pub fn permits_address(&self, address: &CustomAddr) -> bool {
        self.send_link(address).is_some()
    }

    fn claim_remote(&self, address: &CustomAddr, expected: Option<&Generation>) -> bool {
        let Some(via) = relay_via_bytes(address) else {
            return false;
        };
        let mut state = self.0.state.lock().unwrap();
        let Some(tracked) = state.outers.get(via) else {
            return false;
        };
        if let Some(generation) = expected
            && !std::ptr::eq(tracked.generation.as_ref(), generation)
        {
            return false;
        }
        if !eligible_outer(&tracked.outer.connection) {
            return false;
        }
        let Some(link) = state.links.get(via).filter(|link| link.live()).cloned() else {
            return false;
        };
        state.idle.remove(via);
        link.mappings
            .claim(address.data()[32..].try_into().expect("MID1 route"));
        link.live()
    }

    /// Find a route through each current outer session within the caller's
    /// existing budget. Slow or full providers do not stall the other lanes.
    pub fn candidates(&self, peer: EndpointId) -> Option<impl Stream<Item = CustomAddr> + use<>> {
        self.search(peer, &mut 0, None, false)
    }

    fn search(
        &self,
        peer: EndpointId,
        cursor: &mut u64,
        retry: Option<&mut u64>,
        maintenance: bool,
    ) -> Option<impl Stream<Item = CustomAddr> + use<>> {
        let (mut ranked_outers, mut fallback_outers) = {
            let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.enabled.as_ref()?;
            let changed = if let Some(last) = retry {
                // Recheck one outer at a time even when its remote topology
                // changes without any local session transition.
                use std::ops::Bound::{Excluded, Unbounded};
                let (&revision, &next) = state
                    .additions
                    .range((Excluded(*last), Unbounded))
                    .chain(state.additions.iter())
                    .find(|(_, via)| **via != peer)?;
                *last = revision;
                vec![next]
            } else {
                state.changed_since(cursor, peer)
            };
            let mut ranked = Vec::new();
            let mut fallback = Vec::new();
            for via in changed {
                let Some(item) = state.outers.get(&via) else {
                    continue;
                };
                let entry = (item.outer.connection.clone(), item.generation.clone());
                if state.preferred_peer_rank(via).is_some() {
                    ranked.push(entry);
                } else {
                    fallback.push(entry);
                }
            }
            (ranked, fallback)
        };
        ranked_outers.retain(|(outer, _)| eligible_outer(outer));
        fallback_outers.retain(|(outer, _)| eligible_outer(outer));
        if ranked_outers.is_empty() && fallback_outers.is_empty() {
            return None;
        }
        let relay = self.clone();
        let make_find = move |(outer, generation): (MemberConnection, Arc<Generation>)| {
            let relay = relay.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = generation.retired.cancelled() => None,
                    result = timeout(STREAM_SETUP, relay.find(&outer, &generation, peer, maintenance)) => result.ok().flatten(),
                }
            }
        };
        // Probe preferred peers concurrently while yielding in exact table order,
        // then fall back to unranked opportunistic member relays (fastest-first).
        let ranked_stream = stream::iter(ranked_outers)
            .map(make_find.clone())
            .buffered(FIND_CONCURRENCY);
        let fallback_stream = stream::iter(fallback_outers)
            .map(make_find)
            .buffer_unordered(FIND_CONCURRENCY);
        Some(
            ranked_stream
                .chain(fallback_stream)
                .filter_map(std::future::ready),
        )
    }

    async fn find(
        &self,
        outer: &MemberConnection,
        generation: &Generation,
        peer: EndpointId,
        maintenance: bool,
    ) -> Option<CustomAddr> {
        let lookup = loop {
            let mut follower = {
                let mut searches = generation.searches.lock().unwrap();
                if maintenance && searches.missed(peer, Instant::now()) {
                    return None;
                }
                if let Some(result) = searches.pending.get(&peer) {
                    result.clone()
                } else {
                    let (result, receiver) = watch::channel(None);
                    searches.pending.insert(peer, receiver);
                    break Lookup {
                        generation,
                        peer,
                        result,
                    };
                }
            };
            if follower.changed().await.is_ok() {
                let address = follower.borrow().clone()?;
                return (eligible_outer(outer)
                    && !generation.retired.is_cancelled()
                    && self.permits_address(&address))
                .then_some(address);
            }
        };
        let _permit = self.0.budget.acquire().await.ok()?;
        if generation.retired.is_cancelled() || !eligible_outer(outer) {
            return None;
        }
        let request = async {
            let mut stream = outer.open_relay_bi().await?;
            let (send, recv) = stream.streams();
            send.write_all(&[FIND]).await?;
            send.write_all(peer.as_bytes()).await?;
            send.finish().map_err(io::Error::other)?;
            let mut route = [0; 16];
            recv.read_exact(&mut route)
                .await
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>(relay_address(outer.remote_id(), route))
        };
        let address = request.await.ok().filter(|addr| {
            !generation.retired.is_cancelled()
                && eligible_outer(outer)
                && self.claim_remote(addr, Some(generation))
        });
        generation
            .searches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(peer, address.is_some(), Instant::now());
        lookup.result.send_replace(address.clone());
        address
    }

    /// Offer a setup result to the original QUIC dialer, which alone can
    /// open a path. The fallback stream itself carries no application bytes.
    async fn offer(&self, connection: &MemberConnection, address: &CustomAddr) -> io::Result<()> {
        let via = relay_via(address).ok_or(io::ErrorKind::InvalidData)?;
        let outer_eligible = {
            let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .outers
                .get(&via)
                .is_some_and(|tracked| eligible_outer(&tracked.outer.connection))
        };
        if !outer_eligible {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let (_, link) = self
            .link(via.as_bytes())
            .ok_or(io::ErrorKind::NotConnected)?;
        let mut stream = connection.open_relay_bi().await?;
        let send = stream.streams().0;
        send.write_all(&[OFFER]).await?;
        send.write_all(relay_address(via, link.route).data())
            .await?;
        send.finish().map_err(io::Error::other)
    }

    pub async fn receive_offer(
        &self,
        connection: &MemberConnection,
        mut stream: MemberStream,
    ) -> io::Result<CustomAddr> {
        if !connection.side().is_client() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = [0; 48];
        timeout(STREAM_SETUP, stream.streams().1.read_exact(&mut bytes))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(io::Error::other)?;
        let address = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID, &bytes);
        if !self.claim_remote(&address, None) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(address)
    }

    /// Follow original path and topology changes. One attempt is bounded by
    /// the existing setup budget and carries no lease across attempts.
    pub async fn maintain<F: Future<Output = ()> + Send>(
        &self,
        connection: &MemberConnection,
        budget: Duration,
        needs_relay: impl Fn() -> bool,
        mut candidate: impl FnMut(CustomAddr) -> F,
    ) {
        let mut topology = self.0.topology.subscribe();
        let mut paths = connection.connection().path_events();
        let mut cursor = 0;
        let mut last_retry = 0;
        let mut retry = false;
        let mut next_retry = Instant::now() + RECHECK;
        loop {
            let peer = connection.remote_id();
            let search_possible = {
                let state = self.0.state.lock().unwrap();
                state.enabled.is_some()
                    && state.outers.len() > usize::from(state.outers.contains_key(&peer))
                    && !state.links.get(&peer).is_some_and(|link| link.live())
            };
            let unresolved = search_possible && !has_member_relay(connection) && needs_relay();
            if unresolved
                && let Some(addresses) = self.search(
                    connection.remote_id(),
                    &mut cursor,
                    retry.then_some(&mut last_retry),
                    true,
                )
            {
                let attempt = async {
                    futures_util::pin_mut!(addresses);
                    while let Some(address) = addresses.next().await {
                        if !needs_relay() || has_member_relay(connection) {
                            break;
                        }
                        if connection.side().is_client() {
                            candidate(address).await;
                        } else if self.offer(connection, &address).await.is_ok() {
                            break;
                        }
                    }
                };
                tokio::select! {
                    _ = connection.closed() => return,
                    _ = timeout(budget, attempt) => {}
                }
            }
            tokio::select! {
                result = topology.changed() => {
                    if result.is_err() { return; }
                    retry = false;
                }
                event = paths.next() => {
                    if event.is_none() { return; }
                    cursor = 0;
                    retry = false;
                }
                _ = sleep(next_retry.saturating_duration_since(Instant::now())), if unresolved => {
                    next_retry = Instant::now() + RECHECK;
                    retry = true;
                }
                _ = connection.closed() => return,
            }
        }
    }

    /// Handle RELEASE_IDLE after read_operation. Recheck generation, current
    /// path pins and in-progress searches atomically with removing the link.
    pub async fn release_idle(
        &self,
        outer: &MemberConnection,
        mut stream: MemberStream,
    ) -> io::Result<()> {
        timeout(STREAM_SETUP, async {
            let (send, recv) = stream.streams();
            let mut route = [0; 16];
            recv.read_exact(&mut route)
                .await
                .map_err(io::Error::other)?;
            let released = self.retire_idle(outer, route);
            send.write_all(&[u8::from(released)]).await?;
            send.finish().map_err(io::Error::other)
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    fn retire_idle(&self, outer: &MemberConnection, route: Route) -> bool {
        if !eligible_outer(outer) {
            return false;
        }
        let via = outer.remote_id();
        let mut state = self.0.state.lock().unwrap();
        if state.idle.get(&via) != Some(&route)
            || state
                .associated
                .values()
                .any(|pins| pins.via == via && pins.owns(route))
            || !state.outers.get(&via).is_some_and(|tracked| {
                tracked.outer.connection.stable_id() == outer.stable_id()
                    && tracked
                        .generation
                        .searches
                        .lock()
                        .unwrap()
                        .pending
                        .is_empty()
            })
            || !state.links.get(&via).is_some_and(|link| {
                link.route == route
                    && link.live()
                    && link.outbound.capacity() == link.outbound.max_capacity()
            })
        {
            return false;
        }
        Self::retire_link(&mut state, via);
        self.publish(&state);
        drop(state);
        self.wake_topology();
        true
    }

    /// Attach on the same selected outer session. The provider may use the
    /// new token after it receives our ready byte.
    pub async fn attach(&self, outer: &MemberConnection, stream: MemberStream) -> io::Result<()> {
        let via = outer.remote_id();
        if !eligible_outer(outer) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (epoch, incoming, generation) = {
            let state = self.0.state.lock().unwrap();
            (
                state
                    .enabled
                    .clone()
                    .ok_or(io::ErrorKind::PermissionDenied)?,
                state.incoming.clone().ok_or(io::ErrorKind::NotConnected)?,
                state
                    .outers
                    .get(&via)
                    .filter(|tracked| tracked.outer.connection.stable_id() == outer.stable_id())
                    .ok_or(io::ErrorKind::NotConnected)?
                    .generation
                    .clone(),
            )
        };
        let route = rand::random();
        let (mut send, mut recv, _) = stream.into_parts();
        let handshake = async {
            send.write_all(&wire::hello(route)).await?;
            let mut ack = [0; 4];
            recv.read_exact(&mut ack).await.map_err(io::Error::other)?;
            if &ack != wire::MAGIC {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok::<_, io::Error>(())
        };
        tokio::select! {
            biased;
            _ = generation.retired.cancelled() => return Err(io::ErrorKind::NotConnected.into()),
            _ = epoch.cancelled() => return Err(io::ErrorKind::PermissionDenied.into()),
            result = timeout(STREAM_SETUP, handshake) => result.map_err(|_| io::ErrorKind::TimedOut)??,
        }
        if !eligible_outer(outer) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (outbound, mut sending) = mpsc::channel::<Packet>(wire::QUEUE_DEPTH);
        let link = Arc::new(Link {
            mappings: LinkMappings::new(&self.0.mappings, via, route),
            route,
            original: outer.connection().weak_handle(),
            stopped: epoch.child_token(),
            outbound,
        });
        {
            let mut state = self.0.state.lock().unwrap();
            if !link.live()
                || !state
                    .outers
                    .get(&via)
                    .is_some_and(|current| Arc::ptr_eq(&current.generation, &generation))
            {
                return Err(io::ErrorKind::NotConnected.into());
            }
            Self::retire_link(&mut state, via);
            state.links.insert(via, link.clone());
            self.publish(&state);
        }
        let registration = LinkRegistration {
            relay: self.clone(),
            via,
            link: link.clone(),
        };
        let outer = outer.clone();
        n0_future::task::spawn(async move {
            let _registration = registration;
            let invalid = async {
                let mut events = outer.connection().path_events();
                while eligible_outer(&outer) && events.next().await.is_some() {}
            };
            let transmit = async {
                timeout(STREAM_SETUP, send.write_all(&[1]))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)??;
                while let Some(packet) = sending.recv().await {
                    if !link.live() {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                    wire::write_packet(&mut send, packet.route, packet.bytes).await?;
                }
                Ok::<_, io::Error>(())
            };
            let receive = async {
                let mut batch = ReceiveBatch::default();
                loop {
                    batch.next().await;
                    let mut header = [0; 18];
                    recv.read_exact(&mut header)
                        .await
                        .map_err(io::Error::other)?;
                    let (route, length) = wire::parse_header(&header)?;
                    let mut bytes = vec![0; length];
                    recv.read_exact(&mut bytes)
                        .await
                        .map_err(io::Error::other)?;
                    match incoming.try_send(Received {
                        via,
                        link: link.clone(),
                        packet: Packet { route, bytes },
                    }) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => return Ok::<_, io::Error>(()),
                    }
                }
            };
            tokio::select! {
                biased;
                _ = link.stopped.cancelled() => {},
                _ = outer.closed() => {},
                _ = invalid => {},
                _ = transmit => {},
                _ = receive => {},
            }
        });
        Ok(())
    }
}

pub struct OuterRegistration {
    relay: MemberRelay,
    peer: EndpointId,
    revision: u64,
}

impl Drop for OuterRegistration {
    fn drop(&mut self) {
        let mut state = self.relay.0.state.lock().unwrap();
        if state
            .outers
            .get(&self.peer)
            .is_some_and(|tracked| tracked.generation.revision == self.revision)
        {
            state.remove_outer(self.peer);
            self.relay.publish(&state);
            drop(state);
            self.relay.wake_topology();
        }
    }
}

struct LinkRegistration {
    relay: MemberRelay,
    via: EndpointId,
    link: Arc<Link>,
}

impl Drop for LinkRegistration {
    fn drop(&mut self) {
        self.link.stopped.cancel();
        let mut state = self.relay.0.state.lock().unwrap();
        if state
            .links
            .get(&self.via)
            .is_some_and(|other| Arc::ptr_eq(other, &self.link))
        {
            state.idle.remove(&self.via);
            state.links.remove(&self.via);
            self.relay.publish(&state);
            drop(state);
            self.relay.wake_topology();
        }
    }
}

#[derive(Debug)]
struct RelayEndpoint {
    relay: MemberRelay,
    incoming: mpsc::Receiver<Received>,
    // RecvInfo is interned just after poll_recv returns. Bridge the handoff
    // even if ATTACH replaces this generation during the same poll.
    delivered: Option<Arc<Link>>,
}

impl CustomTransport for MemberRelay {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let mut state = self.0.state.lock().unwrap();
        if state
            .incoming
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let (send, incoming) = mpsc::channel(wire::QUEUE_DEPTH);
        state.incoming = Some(send);
        Ok(Box::new(RelayEndpoint {
            relay: self.clone(),
            incoming,
            delivered: None,
        }))
    }
}

impl CustomEndpoint for RelayEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.relay.0.addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(MemberSender::new(self.relay.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.delivered = None;
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            let Some(frame) = std::task::ready!(self.incoming.poll_recv(cx)) else {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            };
            if frame.link.live() && frame.packet.bytes.len() <= bufs[0].len() {
                let length = frame.packet.bytes.len();
                bufs[0][..length].copy_from_slice(&frame.packet.bytes);
                metas[0].len = length;
                metas[0].stride = length;
                frame.link.mappings.claim(frame.packet.route);
                infos[0] = RecvInfo::new(
                    relay_address(frame.via, frame.packet.route),
                    Some(relay_address(frame.via, frame.link.route)),
                );
                self.delivered = Some(frame.link);
                return Poll::Ready(Ok(1));
            }
        }
    }
}

#[derive(Debug)]
struct MemberSender {
    relay: MemberRelay,
    // Only pending bindings retain reservations. Retiring one remote/local
    // tuple cannot remove another tuple's wake, even on the same relay queue.
    sending: Mutex<BTreeMap<(CustomAddr, Option<CustomAddr>), (Arc<Link>, PollSender<Packet>)>>,
}

impl MemberSender {
    fn new(relay: MemberRelay) -> Self {
        Self {
            relay,
            sending: Mutex::new(BTreeMap::new()),
        }
    }

    fn poll_packet(
        &self,
        cx: &mut Context<'_>,
        destination: &CustomAddr,
        source: Option<&CustomAddr>,
        contents: &[u8],
    ) -> Poll<io::Result<()>> {
        let Some((via, link)) = self.relay.send_link(destination) else {
            self.cancel_pending(destination, source);
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        };
        if source.is_some_and(|source| source != &relay_address(via, link.route)) {
            self.cancel_pending(destination, source);
            return Poll::Ready(Err(io::ErrorKind::AddrNotAvailable.into()));
        }
        if !wire::valid_payload_len(contents.len()) {
            self.cancel_pending(destination, source);
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        }
        let route = destination.data()[32..]
            .try_into()
            .expect("validated MID1 address");
        let mut sending = self.sending.lock().unwrap();
        let binding = (destination.clone(), source.cloned());
        // A pending source-less send is also pinned to its original link.
        // Never retry it on the next attachment to the same outer.
        if sending
            .get(&binding)
            .is_some_and(|(waiting, _)| !Arc::ptr_eq(waiting, &link))
        {
            sending.remove(&binding);
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        }
        let (waiting_link, mut sender) = sending
            .remove(&binding)
            .unwrap_or_else(|| (link.clone(), PollSender::new(link.outbound.clone())));
        match sender.poll_reserve(cx) {
            Poll::Pending => {
                sending.insert(binding, (waiting_link, sender));
                Poll::Pending
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
            Poll::Ready(Ok(())) => {
                if !waiting_link.live() {
                    return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
                }
                Poll::Ready(
                    sender
                        .send_item(Packet {
                            route,
                            bytes: contents.to_vec(),
                        })
                        .map_err(|_| io::ErrorKind::NotConnected.into()),
                )
            }
        }
    }
}

impl CustomSender for MemberSender {
    fn mapping_created(&self, addr: &CustomAddr, retire: Retire) {
        if let Some(mapping) = self.relay.0.mappings.0.lock().unwrap().get_mut(addr) {
            mapping.callbacks.push(retire);
        }
    }

    fn path_associated(&self, addr: &CustomAddr) {
        let Some(via) = relay_via_bytes(addr) else {
            return;
        };
        let route: Route = addr.data()[32..].try_into().expect("MID1 route");
        let mut state = self.relay.0.state.lock().unwrap();
        if let Some(link) = state.links.get(via).cloned()
            && link.live()
            && link.mappings.owns(route)
        {
            state.idle.remove(via);
            // Pin just this pair, not all addresses or queues of the link.
            let pins = state.associated.entry(addr.clone()).or_insert_with(|| {
                LinkMappings::new(&self.relay.0.mappings, link.mappings.via, route)
            });
            pins.claim(link.route);
        }
    }

    fn path_abandoned(&self, addr: &CustomAddr) {
        let mut state = self.relay.0.state.lock().unwrap();
        let released = state.associated.remove(addr);
        if let Some(pins) = &released
            && let Some(link) = state.links.get(&pins.via)
            && pins.owns(link.route)
            && !state.associated.values().any(|other| other.via == pins.via)
        {
            let route = link.route;
            state.idle.insert(pins.via, route);
        }
        drop(state);
        drop(released);
    }

    fn cancel_pending(&self, remote: &CustomAddr, local: Option<&CustomAddr>) {
        self.sending
            .lock()
            .unwrap()
            .remove(&(remote.clone(), local.cloned()));
    }

    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        Some(Arc::new(Self::new(self.relay.clone())))
    }

    fn is_valid_send_addr(&self, address: &CustomAddr) -> bool {
        self.relay.permits_address(address)
    }

    fn can_bootstrap_connection(&self, address: &CustomAddr) -> bool {
        self.relay.permits_address(address)
    }

    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        destination: &CustomAddr,
        source: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_packet(cx, destination, source, transmit.contents)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod receive_queue_tests {
    use super::*;
    use iroh::{Endpoint, endpoint::presets};
    use std::net::Ipv4Addr;

    #[test]
    fn relay_can_bind_again_after_the_previous_endpoint_is_dropped() {
        let relay = MemberRelay::new(true);
        let endpoint = relay.bind().unwrap();
        assert_eq!(
            relay.bind().err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(endpoint);
        let replacement = relay.bind().unwrap();
        assert_eq!(
            relay.bind().err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(replacement);
        assert!(relay.bind().is_ok());
    }

    async fn attach_packet_reader(
        relay: &MemberRelay,
        client: &MemberConnection,
        server: &MemberConnection,
    ) -> (CustomAddr, MemberStream) {
        let local = client.open_relay_bi().await.unwrap();
        let mut peer = server.accept_bi().await.unwrap();
        let accept = async {
            let (send, recv) = peer.streams();
            let mut hello = [0; 20];
            recv.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello[..4], wire::MAGIC);
            send.write_all(wire::MAGIC).await.unwrap();
            let mut ready = [0];
            recv.read_exact(&mut ready).await.unwrap();
            assert_eq!(ready, [1]);
            hello[4..].try_into().unwrap()
        };
        let (attached, route) = timeout(STREAM_SETUP, async {
            tokio::join!(relay.attach(client, local), accept)
        })
        .await
        .unwrap();
        attached.unwrap();
        (relay_address(client.remote_id(), route), peer)
    }

    #[tokio::test]
    async fn pressure_releases_only_an_abandoned_registration_not_the_outer() {
        let (a, b, client, server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        let relay = MemberRelay::new(true);
        let _endpoint = relay.bind().unwrap();
        let _registration = relay.track(&client);
        let (local, _stream) = attach_packet_reader(&relay, &client, &server).await;
        let route = local.data()[32..].try_into().unwrap();
        let remote = relay_address(b.id(), [5; 16]);
        let sender = MemberSender::new(relay.clone());
        assert!(relay.claim_remote(&remote, None));
        assert!(!relay.retire_idle(&client, route));
        sender.path_associated(&remote);
        assert!(!relay.retire_idle(&client, route));
        sender.path_abandoned(&remote);
        assert!(!relay.retire_idle(&client, [6; 16]));
        let respond = async {
            let mut stream = client.accept_bi().await.unwrap();
            assert_eq!(read_operation(&mut stream).await.unwrap(), RELEASE_IDLE);
            relay.release_idle(&client, stream).await.unwrap();
        };
        let (released, ()) = tokio::join!(request_idle_release(&server, route), respond);
        assert!(released.unwrap());
        assert!(!relay.permits_address(&remote));
        assert!(eligible_outer(&client));
        let (replacement, _stream) = attach_packet_reader(&relay, &client, &server).await;
        assert_ne!(replacement, local);
        assert!(!relay.retire_idle(&client, route));
        tokio::join!(a.close(), b.close());
    }

    #[test]
    fn find_requires_capacity_for_both_missing_registrations() {
        let ids: Vec<_> = (0..18)
            .map(|_| iroh::SecretKey::generate().public())
            .collect();
        let full = ids[..16].iter().copied().collect();
        for (src, dst, needed) in [(0, 1, 0), (16, 0, 1), (16, 17, 2)] {
            assert_eq!(
                registration_shortfall(&full, 16, ids[src], ids[dst]).unwrap(),
                needed
            );
        }
    }

    #[tokio::test]
    async fn mapped_addresses_drain_after_paths_and_pending_sends_not_before() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (a, b, client, _server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        let relay = MemberRelay::new(true);
        let sender = MemberSender::new(relay.clone());
        let via = b.id();
        let retired = Arc::new(AtomicUsize::new(0));
        let register = |address: &CustomAddr| {
            let count = retired.clone();
            sender.mapping_created(
                address,
                Box::new(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                }),
            );
        };
        register(&relay_address(a.id(), [0; 16])); // Another carrier.
        for i in 0..10_000u128 {
            let local = (i * 2).to_be_bytes();
            let remote = (i * 2 + 1).to_be_bytes();
            let mappings = LinkMappings::new(&relay.0.mappings, via, local);
            mappings.claim(remote);
            mappings.claim(remote);
            register(&relay_address(via, local));
            register(&relay_address(via, remote));
            drop(mappings);
            assert!(relay.0.mappings.0.lock().unwrap().is_empty());
        }
        assert_eq!(retired.load(Ordering::Relaxed), 20_000);

        let (outbound, _rx) = mpsc::channel(1);
        let link = Arc::new(Link {
            mappings: LinkMappings::new(&relay.0.mappings, via, [1; 16]),
            route: [1; 16],
            original: client.connection().weak_handle(),
            stopped: CancellationToken::new(),
            outbound,
        });
        let dest = relay_address(via, [2; 16]);
        link.mappings.claim([2; 16]);
        register(&relay_address(via, link.route));
        register(&dest);
        relay
            .0
            .state
            .lock()
            .unwrap()
            .links
            .insert(via, link.clone());
        sender.path_associated(&dest);
        sender.sending.lock().unwrap().insert(
            (dest.clone(), None),
            (link.clone(), PollSender::new(link.outbound.clone())),
        );
        MemberRelay::retire_link(&mut relay.0.state.lock().unwrap(), via);
        drop(link);
        assert_eq!(retired.load(Ordering::Relaxed), 20_000);
        let replacement = LinkMappings::new(&relay.0.mappings, via, [3; 16]);
        replacement.claim([2; 16]);
        sender.cancel_pending(&dest, None);
        assert_eq!(retired.load(Ordering::Relaxed), 20_000);
        sender.path_abandoned(&dest);
        assert_eq!(retired.load(Ordering::Relaxed), 20_001);
        drop(replacement);
        assert_eq!(retired.load(Ordering::Relaxed), 20_002);
        tokio::join!(a.close(), b.close());
    }

    #[tokio::test]
    async fn changes_and_misses_are_generation_scoped_and_finds_share_capacity() {
        let (a, b, client, _server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        let relay = MemberRelay::new(true);
        let first = relay.track(&client);
        let mut cursor = 0;
        let changes =
            |cursor: &mut u64| relay.0.state.lock().unwrap().changed_since(cursor, a.id());
        assert_eq!(changes(&mut cursor), [b.id()]);
        assert!(changes(&mut cursor).is_empty());
        let generation = relay.0.state.lock().unwrap().outers[&b.id()]
            .generation
            .clone();
        let now = Instant::now();
        {
            let mut searches = generation.searches.lock().unwrap();
            searches.finish(a.id(), false, now);
            assert!(searches.missed(a.id(), now));
            assert!(!searches.missed(a.id(), now + RECHECK));
        }
        let permits = relay
            .0
            .budget
            .try_acquire_many(FIND_CONCURRENCY as u32)
            .unwrap();
        {
            let mut one = std::pin::pin!(relay.find(&client, &generation, a.id(), true));
            let mut two = std::pin::pin!(relay.find(&client, &generation, a.id(), true));
            assert!(futures_util::poll!(&mut one).is_pending());
            assert!(futures_util::poll!(&mut two).is_pending());
            assert_eq!(generation.searches.lock().unwrap().pending.len(), 1);
        }
        assert!(generation.searches.lock().unwrap().pending.is_empty());
        drop(permits);
        let second = relay.track(&client);
        drop(first);
        assert!(generation.retired.is_cancelled());
        assert_eq!(changes(&mut cursor), [b.id()]);
        drop(second);
        assert!(changes(&mut cursor).is_empty());
        tokio::join!(a.close(), b.close());
    }

    #[tokio::test]
    async fn shared_sender_requires_a_live_member_and_current_source_route() {
        let (a, b, client, server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        let relay = MemberRelay::new(true);
        let _endpoint = relay.bind().unwrap();
        let sender = MemberSender::new(relay.clone());
        let _outer = relay.track(&client);
        let (original, mut peer) = attach_packet_reader(&relay, &client, &server).await;
        let route = [0x73; 16];
        let destination = relay_address(client.remote_id(), route);
        let payload = b"owned test packet";
        let send = async |destination: &CustomAddr, source: &CustomAddr| {
            timeout(
                STREAM_SETUP,
                std::future::poll_fn(|cx| {
                    sender.poll_packet(cx, destination, Some(source), payload)
                }),
            )
            .await
            .unwrap()
        };
        let expect_packet = async |peer: &mut MemberStream| {
            let recv = peer.streams().1;
            timeout(STREAM_SETUP, async {
                let mut header = [0; 18];
                recv.read_exact(&mut header).await.unwrap();
                assert_eq!(wire::parse_header(&header).unwrap(), (route, payload.len()));
                let mut received = vec![0; payload.len()];
                recv.read_exact(&mut received).await.unwrap();
                assert_eq!(received, payload);
            })
            .await
            .unwrap();
        };

        let unknown = relay_address(a.id(), route);
        let malformed = (0..=u8::MAX)
            .map(|byte| [byte; 32])
            .find(|key| EndpointId::from_bytes(key).is_err())
            .unwrap();
        let malformed = CustomAddr::from_parts(
            wire::DATA_TRANSPORT_ID,
            &wire::address_data(&malformed, route),
        );
        let wrong_type = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID ^ 1, destination.data());
        let short = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID, &destination.data()[..47]);
        for address in [&unknown, &malformed, &wrong_type, &short] {
            assert!(!sender.is_valid_send_addr(address));
            assert_eq!(
                send(address, &original).await.unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        }
        assert_eq!(
            relay.offer(&client, &malformed).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            relay.offer(&client, &unknown).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(sender.is_valid_send_addr(&destination));
        send(&destination, &original).await.unwrap();
        expect_packet(&mut peer).await;

        let (_, old_link) = relay.link(client.remote_id().as_bytes()).unwrap();
        sender.sending.lock().unwrap().insert(
            (destination.clone(), None),
            (old_link.clone(), PollSender::new(old_link.outbound.clone())),
        );
        relay.set_enabled(false);
        assert!(!sender.is_valid_send_addr(&destination));
        assert_eq!(
            send(&destination, &original).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        relay.set_enabled(true);
        let (replacement, mut peer) = attach_packet_reader(&relay, &client, &server).await;
        assert_ne!(replacement, original);
        let pending =
            std::future::poll_fn(|cx| sender.poll_packet(cx, &destination, None, payload)).await;
        assert_eq!(pending.unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert!(sender.sending.lock().unwrap().is_empty());
        assert!(sender.is_valid_send_addr(&destination));
        assert_eq!(
            send(&destination, &original).await.unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
        send(&destination, &replacement).await.unwrap();
        expect_packet(&mut peer).await;
        relay.set_enabled(false);
        tokio::join!(a.close(), b.close());
    }

    #[tokio::test]
    async fn retired_link_generations_share_one_bounded_receive_queue() {
        const ALPN: &[u8] = b"miocube/mid1-receive-bound/1";
        let builder = || {
            Endpoint::builder(presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .relay_mode(iroh::RelayMode::Disabled)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .alpns(vec![ALPN.to_vec()])
        };
        let a = builder().bind().await.unwrap();
        let b = builder().bind().await.unwrap();
        let (original, remote) = timeout(Duration::from_secs(3), async {
            tokio::join!(a.connect(b.addr(), ALPN), async {
                b.accept().await.unwrap().await
            })
        })
        .await
        .unwrap();
        let original = original.unwrap();
        let remote = remote.unwrap();
        let relay = MemberRelay::new(true);
        let mut endpoint = relay.bind().unwrap();
        let incoming = relay.0.state.lock().unwrap().incoming.clone().unwrap();
        let mut generations = Vec::new();
        for generation in 0u8..128 {
            let (outbound, _) = mpsc::channel(1);
            let link = Arc::new(Link {
                mappings: LinkMappings::new(&relay.0.mappings, b.id(), [generation; 16]),
                route: [generation; 16],
                original: original.weak_handle(),
                stopped: CancellationToken::new(),
                outbound,
            });
            for _ in 0..wire::QUEUE_DEPTH {
                let _ = incoming.try_send(Received {
                    via: b.id(),
                    link: link.clone(),
                    packet: Packet {
                        route: [1; 16],
                        bytes: vec![generation; 64],
                    },
                });
            }
            link.stopped.cancel();
            generations.push(Arc::downgrade(&link));
            drop(link);
            assert!(
                generations
                    .iter()
                    .filter(|link| link.upgrade().is_some())
                    .count()
                    <= 1,
                "retired registrations must not each retain another receive queue's worth of packets"
            );
        }
        let mut control = original.open_uni().await.unwrap();
        control
            .write_all(b"outer control still progresses")
            .await
            .unwrap();
        control.finish().unwrap();
        let mut received = remote.accept_uni().await.unwrap();
        assert_eq!(
            received.read_to_end(128).await.unwrap(),
            b"outer control still progresses"
        );
        let mut storage = [0; wire::MAX_DATAGRAM];
        let mut bufs = [io::IoSliceMut::new(&mut storage)];
        let mut metas = [noq_udp::RecvMeta::default()];
        let mut infos = [RecvInfo::new(relay_address(b.id(), [1; 16]), None)];
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            endpoint
                .poll_recv(&mut cx, &mut bufs, &mut metas, &mut infos)
                .is_pending()
        );
        assert!(generations.iter().all(|link| link.upgrade().is_none()));
        let (outbound, _) = mpsc::channel(1);
        let current = Arc::new(Link {
            mappings: LinkMappings::new(&relay.0.mappings, b.id(), [0xff; 16]),
            route: [0xff; 16],
            original: original.weak_handle(),
            stopped: CancellationToken::new(),
            outbound,
        });
        incoming
            .try_send(Received {
                via: b.id(),
                link: current.clone(),
                packet: Packet {
                    route: [1; 16],
                    bytes: b"current".to_vec(),
                },
            })
            .unwrap();
        assert!(matches!(
            endpoint.poll_recv(&mut cx, &mut bufs, &mut metas, &mut infos),
            Poll::Ready(Ok(1))
        ));
        assert_eq!(&bufs[0][..metas[0].len], b"current");
        drop(endpoint);
        assert!(
            incoming
                .try_send(Received {
                    via: b.id(),
                    link: current,
                    packet: Packet {
                        route: [1; 16],
                        bytes: vec![1]
                    },
                })
                .is_err()
        );
        original.close(0u32.into(), b"owned test ended");
        remote.close(0u32.into(), b"owned test ended");
        tokio::join!(a.close(), b.close());
    }

    #[test]
    fn preferred_peers_rank_and_sort_preserve_exact_table_order() {
        let p0 = iroh::SecretKey::generate().public();
        let p1 = iroh::SecretKey::generate().public();
        let p2 = iroh::SecretKey::generate().public();
        let fallback_a = iroh::SecretKey::generate().public();
        let fallback_b = iroh::SecretKey::generate().public();

        let relay = MemberRelay::new_with_preferred_peers(true, vec![p1, p0, p1, p2]);
        assert_eq!(relay.preferred_peers(), vec![p1, p0, p2]);
        assert_eq!(relay.preferred_peer_rank(p1), Some(0));
        assert_eq!(relay.preferred_peer_rank(p0), Some(1));
        assert_eq!(relay.preferred_peer_rank(p2), Some(2));
        assert_eq!(relay.preferred_peer_rank(fallback_a), None);

        let mut candidates = vec![fallback_a, p2, fallback_b, p0, p1];
        sort_member_relay_peers(&mut candidates, &relay.preferred_peers());
        assert_eq!(candidates, vec![p1, p0, p2, fallback_a, fallback_b]);

        // Live update reorders preferred peers and deduplicates.
        relay.set_preferred_peers(vec![p2, p1, p2]);
        assert_eq!(relay.preferred_peers(), vec![p2, p1]);
        assert_eq!(relay.preferred_peer_rank(p2), Some(0));
        assert_eq!(relay.preferred_peer_rank(p1), Some(1));
        assert_eq!(relay.preferred_peer_rank(p0), None);

        let mut reordered = vec![fallback_a, p0, p1, p2];
        sort_member_relay_peers(&mut reordered, &relay.preferred_peers());
        assert_eq!(reordered, vec![p2, p1, fallback_a, p0]);
    }

    #[test]
    fn p0_direct_outer_invariant_rejects_iroh_relay_and_nested_member_relay() {
        let ip_addr = iroh::TransportAddr::Ip("192.168.1.20:41000".parse().unwrap());
        let tcp_addr = iroh::TransportAddr::Custom(crate::transport_ids::tcp_address(
            "192.168.1.20:41000".parse().unwrap(),
        ));
        let relay_url: iroh::RelayUrl = "https://relay.example.test/".parse().unwrap();
        let iroh_relay_addr = iroh::TransportAddr::Relay(relay_url);
        let via = iroh::SecretKey::generate().public();
        let nested_mid1 = iroh::TransportAddr::Custom(relay_address(via, [7; 16]));
        let signaling = iroh::TransportAddr::Custom(CustomAddr::from_parts(
            crate::transport_ids::MEMBER_SIGNALING_TRANSPORT_ID,
            &[1; 16],
        ));

        assert!(is_p0_direct_addr(&ip_addr));
        assert!(is_p0_direct_addr(&tcp_addr));
        assert!(!is_p0_direct_addr(&iroh_relay_addr));
        assert!(!is_p0_direct_addr(&nested_mid1));
        assert!(!is_p0_direct_addr(&signaling));

        // Healthy P0 Direct UDP or TCP selected outer path is eligible.
        assert!(outer_paths_are_p0_direct([(&ip_addr, true, true)]));
        assert!(outer_paths_are_p0_direct([(&tcp_addr, true, true)]));

        // Relay-only outer path (iroh-relay) MUST be rejected to prevent nested relay.
        assert!(!outer_paths_are_p0_direct([(&iroh_relay_addr, true, true)]));
        assert!(!outer_paths_are_p0_direct([(&iroh_relay_addr, false, true)]));

        // Outer degraded from P0 Direct to iroh-relay (old unselected IP still has
        // historical ack, while selected path is now iroh-relay) MUST be rejected.
        assert!(!outer_paths_are_p0_direct([
            (&ip_addr, false, true),
            (&iroh_relay_addr, true, true),
        ]));

        // Nested MID1 selected outer path MUST be rejected.
        assert!(!outer_paths_are_p0_direct([(&nested_mid1, true, true)]));

        // Before initial selection settles, only an acknowledged P0 Direct path qualifies.
        assert!(outer_paths_are_p0_direct([(&ip_addr, false, true)]));
        assert!(!outer_paths_are_p0_direct([(&ip_addr, false, false)]));
    }

    #[tokio::test]
    async fn metered_forwarder_pause_preserves_consumer_mid1_over_p0_direct_outer() {
        let (a, b, client, server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        assert!(eligible_outer(&client));
        let relay = MemberRelay::new(true);
        let _endpoint = relay.bind().unwrap();
        let _registration = relay.track(&client);
        let (local, _stream) = attach_packet_reader(&relay, &client, &server).await;
        let remote = relay_address(b.id(), [9; 16]);
        assert!(relay.claim_remote(&remote, None));
        assert!(relay.permits_address(&remote));

        // Simulates pausing third-party forwarding on a metered network: consumer
        // transport MUST stay enabled and retain its active MID1 link & mapping.
        relay.with_consumer_preserved(true, || {
            relay.set_enabled(false);
        });
        assert!(relay.enabled());
        assert!(relay.permits_address(&remote));
        assert!(relay.permits_address(&local));

        // Explicit consumer disable (preserve = false) still retires links cleanly.
        relay.with_consumer_preserved(false, || {
            relay.set_enabled(false);
        });
        assert!(!relay.enabled());
        assert!(!relay.permits_address(&remote));
        tokio::join!(a.close(), b.close());
    }
}

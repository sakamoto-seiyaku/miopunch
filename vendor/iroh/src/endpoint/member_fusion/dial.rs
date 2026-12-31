use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::Future,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use futures_util::{
    Stream, StreamExt,
    stream::{BoxStream, FuturesUnordered},
};
use n0_watcher::Watcher;
use tokio::sync::{oneshot, watch};
use tokio::time::{self, Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    EndpointId, RelayUrl, address_lookup::AddressLookupServices, socket::transports::RelayBootstrap,
};

use super::{
    super::ConnectWithOptsError, ConnectError, ConnectOptions, ConnectingError, ConnectionError,
    EndpointAddr, MEMBER_ADMISSION_DENIED, MEMBER_DATA_UNAVAILABLE, RelayResourceUse,
    RestrictedEndpoint, TransportAddr,
};

type RouteFinished = Box<dyn FnOnce(Result<usize, io::ErrorKind>) + Send>;
type RouteStarted =
    dyn Fn(&TransportAddr, Instant) -> ((usize, usize), RouteFinished) + Send + Sync;
type IdentityConfirmed = dyn Fn((usize, usize), EndpointId, usize) + Send + Sync;
type ContactFinished = Box<dyn FnOnce(&io::Result<()>) + Send>;
type ContactBudget =
    dyn Fn(crate::EndpointId, Instant) -> io::Result<ContactFinished> + Send + Sync;
type ContactLookupFuture =
    std::pin::Pin<Box<dyn Future<Output = io::Result<Vec<TransportAddr>>> + Send>>;
type ContactLookup = dyn FnOnce(EndpointId, Instant) -> ContactLookupFuture + Send;
type RelayRouteRank = dyn Fn(&TransportAddr) -> u16 + Send + Sync;
type SignalingRouteRank = dyn Fn(&TransportAddr) -> usize + Send + Sync;

/// Why this address is available to the member's first dial.
#[derive(Debug, Clone, Copy)]
pub enum MemberDialSource {
    /// Advertised, discovered or older cached address.
    Hint,
    /// Recent cached route, in preference order.
    Recent,
    /// IP path currently in use by the endpoint.
    Active,
}

/// Current contact inputs for a native member dial, evaluated by the owner.
#[derive(Default)]
pub struct MemberDialOptions {
    priority: BTreeMap<TransportAddr, (MemberDialSource, usize)>,
    relay_fallbacks: Vec<RelayUrl>,
    relay_candidates: Option<BoxStream<'static, iroh_base::CustomAddr>>,
    discover_ip: bool,
    route_started: Option<Box<RouteStarted>>,
    identity_confirmed: Option<Box<IdentityConfirmed>>,
    restricted: Vec<iroh_base::CustomAddr>,
    contact_budget: Option<Box<ContactBudget>>,
    contact_lookup: Option<Box<ContactLookup>>,
    contact_lookup_immediate: bool,
    restricted_immediate: bool,
    relay_route_rank: Option<Arc<RelayRouteRank>>,
    signaling_route_rank: Option<Box<SignalingRouteRank>>,
    pub(super) local_attempt_id: Option<usize>,
}

impl MemberDialOptions {
    /// Supply permitted active IP paths, recent contacts in observation order,
    /// and permitted local rendezvous relays in their preferred order.
    pub fn new(
        active: Vec<TransportAddr>,
        recent: Vec<TransportAddr>,
        relay_fallbacks: Vec<RelayUrl>,
    ) -> Self {
        let mut options = Self {
            relay_fallbacks,
            ..Self::default()
        };
        for (rank, address) in recent.into_iter().enumerate() {
            options.prioritize(address, MemberDialSource::Recent, rank);
        }
        for (rank, address) in active.into_iter().enumerate() {
            options.prioritize(address, MemberDialSource::Active, rank);
        }
        options
    }

    fn prioritize(&mut self, address: TransportAddr, source: MemberDialSource, rank: usize) {
        match source {
            MemberDialSource::Active if address.is_ip() => {
                self.priority
                    .entry(address)
                    .and_modify(|priority| {
                        if matches!(priority.0, MemberDialSource::Recent) {
                            *priority = (source, rank);
                        }
                    })
                    .or_insert((source, rank));
            }
            MemberDialSource::Recent => {
                self.priority.entry(address).or_insert((source, rank));
            }
            _ => {}
        }
    }

    /// Build the target and its priorities together from permitted contact facts.
    /// A route with several sources is dialed in its highest eligible class.
    pub fn from_candidates(
        peer: EndpointId,
        candidates: impl IntoIterator<Item = (TransportAddr, MemberDialSource)>,
        relay_fallbacks: Vec<RelayUrl>,
    ) -> (EndpointAddr, Self) {
        let mut target = EndpointAddr::new(peer);
        let mut options = Self {
            relay_fallbacks,
            ..Self::default()
        };
        for (rank, (address, source)) in candidates.into_iter().enumerate() {
            target.addrs.insert(address.clone());
            options.prioritize(address, source, rank);
        }
        (target, options)
    }

    /// Current restricted contact candidates, in application preference order.
    pub fn with_restricted_contacts(mut self, contacts: Vec<iroh_base::CustomAddr>) -> Self {
        self.restricted = contacts;
        self
    }

    /// Discover additional permitted relay routes inside this shared dial.
    /// Discovery races ordinary fallback. Its results enter the same two
    /// staggered data-relay lanes and never extend the dial deadline.
    pub fn with_relay_candidates(
        mut self,
        candidates: BoxStream<'static, iroh_base::CustomAddr>,
    ) -> Self {
        self.relay_candidates = Some(candidates);
        self
    }

    /// Acquire an application contact allowance once, when the shared dial
    /// actually starts restricted contact. Cancellation drops the allowance.
    pub fn with_contact_budget<F, C>(mut self, acquire: F) -> Self
    where
        F: Fn(crate::EndpointId, Instant) -> io::Result<C> + Send + Sync + 'static,
        C: FnOnce(&io::Result<()>) + Send + 'static,
    {
        self.contact_budget = Some(Box::new(move |peer, deadline| {
            acquire(peer, deadline).map(|finished| Box::new(finished) as ContactFinished)
        }));
        self
    }

    /// Look up additional IP contacts alongside initial routes when direct
    /// UDP is currently allowed. Discovered routes are cold hints.
    pub fn with_ip_discovery(mut self) -> Self {
        self.discover_ip = true;
        self
    }

    /// Report each explicit route start and attach a local attempt and phase ID
    /// to its handshake. The completion observer is dropped on cancellation.
    pub fn with_route_diagnostics<F, C>(mut self, started: F) -> Self
    where
        F: Fn(&TransportAddr, Instant) -> ((usize, usize), C) + Send + Sync + 'static,
        C: FnOnce(Result<usize, io::ErrorKind>) + Send + 'static,
    {
        self.route_started = Some(Box::new(move |route, deadline| {
            let (ids, finished) = started(route, deadline);
            (ids, Box::new(finished))
        }));
        self
    }

    /// Attach the application's diagnostic attempt ID to this shared dial.
    pub fn with_diagnostic_attempt(mut self, id: usize) -> Self {
        self.local_attempt_id = Some(id);
        self
    }

    /// Observe a route's authenticated QUIC identity before member admission.
    pub fn with_identity_diagnostics(
        mut self,
        authenticated: impl Fn((usize, usize), EndpointId, usize) + Send + Sync + 'static,
    ) -> Self {
        self.identity_confirmed = Some(Box::new(authenticated));
        self
    }

    /// Supply an out-of-band backup signaling contact lookup (such as ordered
    /// MQTT/IRC) that activates under the same [`RelayPacing`] contact window
    /// and shares this dial's single absolute deadline.
    pub fn with_contact_lookup<F, Fut>(mut self, lookup: F) -> Self
    where
        F: FnOnce(EndpointId, Instant) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<Vec<TransportAddr>>> + Send + 'static,
    {
        self.contact_lookup = Some(Box::new(move |peer, deadline| {
            Box::pin(lookup(peer, deadline))
        }));
        self
    }

    /// Launch the configured out-of-band contact lookup immediately rather than
    /// waiting behind Iroh relay pacing (used when MQTT/IRC precedes Iroh in
    /// `policy.signaling` or no Iroh signaling relay is configured).
    pub fn with_contact_lookup_immediate(mut self, immediate: bool) -> Self {
        self.contact_lookup_immediate = immediate;
        self
    }

    /// Launch restricted signaling routes immediately at `t = 0` without waiting
    /// behind `DataRelay` pacing (used when `MemberRelay` or a signaling-only
    /// `IrohRelay` holds rank 0 in `policy.signaling`).
    pub fn with_restricted_immediate(mut self, immediate: bool) -> Self {
        self.restricted_immediate = immediate;
        self
    }

    /// Supply a unified 0-based `policy.data_relays` rank scorer across both
    /// external `RelayUrl` and `MID1` custom member-relay routes.
    pub fn with_relay_route_rank(
        mut self,
        scorer: impl Fn(&TransportAddr) -> u16 + Send + Sync + 'static,
    ) -> Self {
        self.relay_route_rank = Some(Arc::new(scorer));
        self
    }

    /// Supply a unified 0-based `policy.signaling` rank scorer across restricted
    /// signaling routes (`MemberRelay` custom routes and signaling-only `IrohRelay`).
    pub fn with_signaling_route_rank(
        mut self,
        scorer: impl Fn(&TransportAddr) -> usize + Send + Sync + 'static,
    ) -> Self {
        self.signaling_route_rank = Some(Box::new(scorer));
        self
    }

    pub(super) fn relay_fallbacks(&self) -> &[RelayUrl] {
        &self.relay_fallbacks
    }
}

pub(super) struct Dial<'a> {
    pub(super) endpoint: &'a RestrictedEndpoint,
    pub(super) alpn: &'a [u8],
    pub(super) deadline: Instant,
    pub(super) cancel: &'a CancellationToken,
    pub(super) extra_routes: Option<tokio::sync::mpsc::Receiver<TransportAddr>>,
}

struct RouteProgress<'a> {
    started: Option<&'a RouteStarted>,
    identity_confirmed: Option<&'a IdentityConfirmed>,
    authenticated: AtomicBool,
}

#[derive(Clone, Copy)]
struct RelayStart {
    at: Instant,
    stagger: Duration,
    candidates: usize,
}

#[derive(Default)]
struct RelayPacing {
    first: watch::Sender<Option<RelayStart>>,
    candidates: AtomicUsize,
    // Let cold routes and restricted contact advance even if more FINDs are pending.
    static_drained: CancellationToken,
    idle: CancellationToken,
}

impl RelayPacing {
    fn started(&self, at: Instant, deadline: Instant) {
        self.first.send_if_modified(|first| {
            if first.is_some() {
                return false;
            }
            *first = Some(RelayStart {
                at,
                stagger: (deadline.saturating_duration_since(at) / 4)
                    .min(Duration::from_millis(250)),
                candidates: self.candidates.load(Ordering::Relaxed),
            });
            true
        });
    }

    async fn contact_ready(&self) {
        let mut clock = self.first.subscribe();
        tokio::select! {
            _ = self.idle.cancelled() => {},
            _ = async {
                let first = first_relay(&mut clock).await;
                time::sleep_until(first.at + first.stagger * (first.candidates as u32 + 1)).await;
            } => {},
        }
    }
}

struct ReleaseRelay(Arc<RelayBootstrap>);

impl Drop for ReleaseRelay {
    fn drop(&mut self) {
        self.0.released.store(true, Ordering::Release);
    }
}

impl Dial<'_> {
    pub(super) async fn run(
        mut self,
        mut target: EndpointAddr,
        options: Option<MemberDialOptions>,
    ) -> io::Result<()> {
        let extra_routes = self.extra_routes.take();
        let Some(options) = options else {
            return self
                .connect(target, self.opts())
                .await
                .map(drop)
                .map_err(dial_error);
        };
        let mut seen_extra = target.addrs.clone();
        seen_extra.extend(options.priority.keys().cloned());
        for relay in &options.relay_fallbacks {
            seen_extra.insert(TransportAddr::Relay(relay.clone()));
        }
        for route in &options.restricted {
            seen_extra.insert(TransportAddr::Custom(route.clone()));
        }
        let lookup = options
            .discover_ip
            .then(|| self.endpoint.address_lookup().ok())
            .flatten()
            .filter(|lookup| !lookup.is_empty());
        let known_ips = if lookup.is_some() {
            target
                .addrs
                .iter()
                .filter(|route| route.is_ip())
                .cloned()
                .collect()
        } else {
            BTreeSet::new()
        };
        let direct_transport = self
            .endpoint
            .inner
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_direct())
            .map(|paths| paths.transport_id());
        let endpoint = &self.endpoint.inner.inner;
        let member_relay = endpoint
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_relay_transport());
        let policy = &endpoint.static_config.relay_resource_policy;
        let is_data_relay = |route: &TransportAddr| match route {
            TransportAddr::Relay(url) => policy.allows(url, RelayResourceUse::DataRelay),
            TransportAddr::Custom(address) => member_relay == Some(address.id()),
            _ => false,
        };
        let is_signaling_only_relay = |route: &TransportAddr| match route {
            TransportAddr::Relay(url) => {
                !policy.allows(url, RelayResourceUse::DataRelay)
                    && policy.allows(url, RelayResourceUse::Signaling)
            }
            _ => false,
        };
        let mut active = Vec::new();
        let mut recent_direct = Vec::new();
        let mut relays = Vec::new();
        let mut signaling_relays = Vec::new();
        target.addrs.retain(|route| {
            let priority = options.priority.get(route);
            if matches!(priority, Some((MemberDialSource::Active, _)))
                && !is_signaling_only_relay(route)
            {
                active.push(route.clone());
            } else if is_data_relay(route) {
                relays.push(route.clone());
            } else if is_signaling_only_relay(route) {
                signaling_relays.push(route.clone());
            } else if matches!(route, TransportAddr::Relay(_)) {
                // Disabled in both DataRelay and Signaling tables: drop so it
                // cannot fall through to cold direct routes.
            } else if priority.is_some()
                && (route.is_ip()
                    || matches!(route,
                TransportAddr::Custom(address) if Some(address.id()) == direct_transport))
            {
                recent_direct.push(route.clone());
            } else {
                return true;
            }
            false
        });
        let rank = |route: &TransportAddr| {
            options
                .priority
                .get(route)
                .map_or(usize::MAX, |(_, rank)| *rank)
        };
        active.sort_by_key(rank);
        recent_direct.sort_by_key(rank);
        relays.sort_by_key(rank);
        signaling_relays.sort_by_key(rank);
        for relay in options.relay_fallbacks {
            let route = TransportAddr::Relay(relay);
            if is_data_relay(&route) {
                if !relays.contains(&route) {
                    relays.push(route);
                }
            } else if is_signaling_only_relay(&route) && !signaling_relays.contains(&route) {
                signaling_relays.push(route);
            }
        }
        relays.retain(|route| self.relay_available(route));
        let mut seen = BTreeSet::new();
        let mut restricted = options
            .restricted
            .into_iter()
            .filter_map(|route| {
                let addr = TransportAddr::Custom(route);
                target.addrs.remove(&addr);
                seen.insert(addr.clone()).then_some(addr)
            })
            .collect::<Vec<_>>();
        for route in signaling_relays {
            if seen.insert(route.clone()) {
                restricted.push(route);
            }
        }
        if let Some(sig_rank) = options.signaling_route_rank.as_deref() {
            restricted.sort_by_key(|route| sig_rank(route));
        }
        if let Some(relay_rank) = options.relay_route_rank.as_deref() {
            relays.sort_by_key(|route| relay_rank(route));
        }
        let relay_route_rank = options.relay_route_rank;
        let contact_lookup = options.contact_lookup;
        let contact_lookup_immediate = options.contact_lookup_immediate;
        let restricted_immediate = options.restricted_immediate;
        let has_contact = !restricted.is_empty() || contact_lookup.is_some();
        let combined = has_contact && !relays.is_empty();
        let contact_budget = options.contact_budget.as_deref();
        let cold = target.addrs.into_iter().collect::<Vec<_>>();
        let progress = RouteProgress {
            started: options.route_started.as_deref(),
            identity_confirmed: options.identity_confirmed.as_deref(),
            authenticated: AtomicBool::new(false),
        };
        let id = target.id;
        let discovered = options.relay_candidates.map(|contacts| {
            contacts.filter_map(|address| {
                let route = TransportAddr::Custom(address);
                std::future::ready(self.relay_available(&route).then_some(route))
            })
        });
        let routes = async {
            let mut first = None;
            let has_race = !recent_direct.is_empty() || !relays.is_empty() || has_contact;
            let has_cold = !cold.is_empty();
            if !active.is_empty() {
                let stages = 1
                    + u32::from(has_race || discovered.is_some())
                    + u32::from(has_cold)
                    + u32::from(combined);
                let end = split_deadline(self.deadline, stages);
                match self.ordered(id, active, end, &progress).await {
                    Err(error) if !stops_dial(&error) => first = Some(error),
                    result => return result,
                }
            }
            let next_stage = split_deadline(self.deadline, 1 + u32::from(has_cold));
            let end = if combined { self.deadline } else { next_stage };
            let direct_only = relays.is_empty() && !has_contact;
            let pacing = RelayPacing::default();
            let relay_race = schedule_relays(
                relays,
                discovered,
                relay_route_rank,
                end,
                self.deadline,
                &pacing,
                |route, until| self.data_relay(id, route, until, &progress, &pacing, combined),
            );
            let ordinary = Box::pin(async {
                if has_race {
                    let alternative = async {
                        let static_drained = async {
                            pacing.static_drained.cancelled().await;
                            Err(io::ErrorKind::NotConnected.into())
                        };
                        if !has_contact {
                            return static_drained.await;
                        }
                        let has_lookup = contact_lookup.is_some();
                        let restricted_future = (!restricted.is_empty()).then(|| {
                            self.contact(
                                id,
                                restricted,
                                end,
                                &progress,
                                contact_budget,
                                has_lookup,
                            )
                        });
                        let lookup_future = contact_lookup.map(|lookup| {
                            self.contact_lookup_and_dial(id, lookup, self.deadline, &progress)
                        });
                        race(
                            static_drained,
                            schedule_contact_lane(
                                combined,
                                contact_lookup_immediate,
                                restricted_immediate,
                                &pacing,
                                &progress.authenticated,
                                restricted_future,
                                lookup_future,
                            ),
                        )
                        .await
                    };
                    let primary = async {
                        if recent_direct.is_empty() {
                            alternative.await
                        } else {
                            race(
                                self.parallel(id, recent_direct, end, &progress),
                                alternative,
                            )
                            .await
                        }
                    };
                    tokio::pin!(primary);
                    let result = if has_cold && (combined || direct_only) {
                        let cold_start = if combined {
                            next_stage
                        } else {
                            // Bound exclusive head-start for cached direct hints when no
                            // relay/contact is racing alongside them, so a dead cached TCP
                            // port cannot stall fresh explicit target hints for tens of seconds.
                            next_stage.min(Instant::now() + Duration::from_secs(2))
                        };
                        tokio::select! { biased;
                            result = &mut primary => result,
                            _ = time::sleep_until(cold_start) => {
                                return race(primary, self.cold(id, cold, &progress, first)).await;
                            }
                        }
                    } else {
                        primary.await
                    };
                    match result {
                        Err(error) if !stops_dial(&error) => {
                            first = Some(prefer_error(first, error))
                        }
                        result => return result,
                    }
                }
                self.cold(id, cold, &progress, first).await
            });
            race(relay_race, ordinary).await
        };
        let main_work = async {
            match lookup {
                Some(lookup) => {
                    race(
                        routes,
                        self.discover(id, lookup, known_ips, &progress, None),
                    )
                    .await
                }
                None => routes.await,
            }
        };
        let Some(mut extra_rx) = extra_routes else {
            return main_work.await;
        };
        tokio::pin!(main_work);
        let mut flying = FuturesUnordered::new();
        let mut main_error: Option<io::Error> = None;
        let mut intake_open = true;
        let mut supplemental_budget: usize = 16;
        loop {
            tokio::select! {
                biased;
                result = &mut main_work, if main_error.is_none() => match result {
                    Err(error) if !stops_dial(&error) => {
                        main_error = Some(error);
                        extra_rx.close();
                    }
                    result => return result,
                },
                maybe_route = extra_rx.recv(), if intake_open => match maybe_route {
                    Some(route) => {
                        if supplemental_budget > 0 && seen_extra.insert(route.clone()) {
                            supplemental_budget -= 1;
                            flying.push(self.route(id, route, self.deadline, &progress, None, None));
                        }
                    }
                    None => {
                        intake_open = false;
                        if let Some(err) = main_error.take() {
                            if flying.is_empty() {
                                return Err(err);
                            }
                            main_error = Some(err);
                        }
                    }
                },
                Some(result) = flying.next(), if !flying.is_empty() => match result {
                    Err(error) if !stops_dial(&error) => {
                        main_error = Some(prefer_error(main_error, error));
                    }
                    result => return result,
                },
                else => {
                    return Err(main_error.unwrap_or_else(|| io::ErrorKind::NotConnected.into()));
                }
            }
        }
    }

    fn relay_available(&self, route: &TransportAddr) -> bool {
        let endpoint = &self.endpoint.inner.inner;
        let policy = &endpoint.static_config.relay_resource_policy;
        match route {
            TransportAddr::Relay(url) => policy.allows(url, RelayResourceUse::DataRelay),
            TransportAddr::Custom(address) => {
                policy.allows_custom(address) && endpoint.has_custom_bootstrap(address)
            }
            _ => false,
        }
    }

    async fn data_relay(
        &self,
        id: EndpointId,
        route: TransportAddr,
        end: Instant,
        progress: &RouteProgress<'_>,
        pacing: &RelayPacing,
        track_failures: bool,
    ) -> io::Result<()> {
        // A queued candidate can lose permission or its custom sender.
        if !self.relay_available(&route) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.route(
            id,
            route,
            end,
            progress,
            Some((pacing, track_failures)),
            None,
        )
        .await
    }

    async fn cold(
        &self,
        id: EndpointId,
        cold: Vec<TransportAddr>,
        progress: &RouteProgress<'_>,
        mut first: Option<io::Error>,
    ) -> io::Result<()> {
        if !cold.is_empty() {
            match self.parallel(id, cold, self.deadline, progress).await {
                Err(error) if !stops_dial(&error) => first = Some(prefer_error(first, error)),
                result => return result,
            }
        }
        Err(first.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
    }

    async fn contact(
        &self,
        id: EndpointId,
        mut routes: Vec<TransportAddr>,
        end: Instant,
        progress: &RouteProgress<'_>,
        budget: Option<&ContactBudget>,
        reserve_followup_share: bool,
    ) -> io::Result<()> {
        let ready = |route: &TransportAddr| match route {
            TransportAddr::Custom(custom) => {
                self.endpoint.inner.inner.permits_custom_bootstrap(custom)
            }
            TransportAddr::Relay(url) => {
                let policy = &self
                    .endpoint
                    .inner
                    .inner
                    .static_config
                    .relay_resource_policy;
                !policy.allows(url, RelayResourceUse::DataRelay)
                    && policy.allows(url, RelayResourceUse::Signaling)
            }
            _ => false,
        };
        let Some(mut next) = routes.iter().position(&ready) else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let finish = budget
            .map(|acquire| acquire(id, self.deadline))
            .transpose()?;
        let mut failure = None;
        let result = loop {
            let route = routes.remove(next);
            let share = split_deadline(
                end,
                (routes.len() + 1 + usize::from(reserve_followup_share)) as u32,
            );
            let error = match self
                .route(id, route, end, progress, None, Some(share))
                .await
            {
                Err(error) if !stops_dial(&error) => prefer_error(failure, error),
                result => break result,
            };
            let Some(index) = routes.iter().position(&ready) else {
                break Err(error);
            };
            failure = Some(error);
            next = index;
        };
        if let Some(finish) = finish {
            finish(&result);
        }
        result
    }

    async fn contact_lookup_and_dial(
        &self,
        id: EndpointId,
        lookup: Box<ContactLookup>,
        end: Instant,
        progress: &RouteProgress<'_>,
    ) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let discovered = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(end) => return Err(io::ErrorKind::TimedOut.into()),
            res = lookup(id, end) => res?,
        };
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if progress.authenticated.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let policy = &self
            .endpoint
            .inner
            .inner
            .static_config
            .relay_resource_policy;
        let mut seen = BTreeSet::new();
        let mut routes = Vec::new();
        for addr in discovered {
            let permitted = match &addr {
                TransportAddr::Ip(_) => true,
                TransportAddr::Relay(url) => {
                    policy.allows(url, RelayResourceUse::DataRelay)
                        || policy.allows(url, RelayResourceUse::Signaling)
                }
                TransportAddr::Custom(custom) => policy.allows_custom(custom),
                _ => false,
            };
            if permitted && seen.insert(addr.clone()) {
                routes.push(addr);
            }
        }
        if routes.is_empty() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.parallel(id, routes, end, progress).await
    }

    async fn discover(
        &self,
        id: EndpointId,
        lookup: &AddressLookupServices,
        mut seen: BTreeSet<TransportAddr>,
        progress: &RouteProgress<'_>,
        mut failure: Option<io::Error>,
    ) -> io::Result<()> {
        let contacts = lookup.resolve(id);
        tokio::pin!(contacts);
        let mut flying = FuturesUnordered::new();
        let mut finished = false;
        while !finished || !flying.is_empty() {
            tokio::select! {
                contact = contacts.next(), if !finished => {
                    let Some(contact) = contact else { finished = true; continue };
                    let Ok(Ok(contact)) = contact else { continue };
                    for route in contact.into_endpoint_addr().addrs {
                        if route.is_ip() && seen.insert(route.clone()) {
                            flying.push(self.route(id, route, self.deadline, progress, None, None));
                        }
                    }
                }
                Some(result) = flying.next(), if !flying.is_empty() => match result {
                    Err(error) if !stops_dial(&error) => failure = Some(prefer_error(failure, error)),
                    result => return result,
                },
            }
        }
        Err(failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
    }

    fn opts(&self) -> ConnectOptions {
        ConnectOptions::default()
            .with_caller_deadline(self.deadline)
            .with_attempt_cancellation(self.cancel.clone())
    }

    async fn connect(
        &self,
        target: EndpointAddr,
        options: ConnectOptions,
    ) -> Result<usize, ConnectError> {
        let connecting = self
            .endpoint
            .connect_with_opts(target, self.alpn, options)
            .await?;
        Ok(connecting.await?.stable_id())
    }

    async fn route(
        &self,
        id: EndpointId,
        route: TransportAddr,
        end: Instant,
        progress: &RouteProgress<'_>,
        relay: Option<(&RelayPacing, bool)>,
        silent_until: Option<Instant>,
    ) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut options = self.opts().with_bootstrap_route(route.clone());
        let native_relay = relay.filter(|_| route.is_relay());
        let (watch_unavailable, unavailable) = if native_relay.is_some_and(|(_, track)| track) {
            let (send, receive) = oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let _relay_scope = native_relay.map(|_| {
            let scope = Arc::new(RelayBootstrap {
                released: AtomicBool::new(false),
                watch_unavailable: std::sync::Mutex::new(watch_unavailable),
            });
            options.exact_relay_bootstrap = Some(scope.clone());
            ReleaseRelay(scope)
        });
        let (ids, options, finished) = if let Some(start) = progress.started {
            let ((attempt, phase), finish) = start(&route, self.deadline);
            (
                Some((attempt, phase)),
                options.with_diagnostic_dial(attempt, phase),
                Some(finish),
            )
        } else {
            (None, options, None)
        };
        let contact = match &route {
            TransportAddr::Custom(contact) if silent_until.is_some() || relay.is_some() => {
                Some(contact.clone())
            }
            _ => None,
        };
        let target = EndpointAddr::new(id).with_addrs([route]);
        let authenticated = AtomicBool::new(false);
        let work = async {
            let pending = self
                .endpoint
                .connect_with_opts(target, self.alpn, options)
                .await
                .map_err(ConnectError::from)
                .map_err(dial_error)?;
            if let Some((pacing, _)) = relay {
                pacing.started(Instant::now(), self.deadline);
            }
            let connection = pending
                .with_authenticated_identity(|peer, stable_id| {
                    authenticated.store(true, Ordering::Release);
                    progress.authenticated.store(true, Ordering::Release);
                    if let (Some(report), Some(ids)) = (progress.identity_confirmed, ids) {
                        report(ids, peer, stable_id);
                    }
                })
                .await
                .map_err(ConnectError::from)
                .map_err(dial_error)?;
            Ok(connection.stable_id())
        };
        let failed_relay = async {
            match unavailable {
                Some(receive) => {
                    if let Ok(mut status) = receive.await {
                        let _ = status.wait_for(|unavailable| *unavailable).await;
                    }
                }
                None => std::future::pending().await,
            }
            if authenticated.load(Ordering::Acquire) {
                std::future::pending().await
            }
            Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "relay registration unavailable",
            ))
        };
        let silent_contact = async {
            if let Some(until) = silent_until {
                time::sleep_until(until).await;
                if !authenticated.load(Ordering::Acquire) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            std::future::pending().await
        };
        let unavailable_contact = async {
            if let Some(contact) = contact {
                self.endpoint
                    .inner
                    .inner
                    .custom_bootstrap_unavailable(&contact)
                    .await;
                if !authenticated.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "contact sender unavailable",
                    ));
                }
            }
            std::future::pending().await
        };
        let result = tokio::select! { biased;
            _ = time::sleep_until(end) => Err(io::ErrorKind::TimedOut.into()),
            result = work => result,
            result = failed_relay => result,
            result = unavailable_contact => result,
            result = silent_contact => result,
        };
        if let Some(finished) = finished {
            finished(result.as_ref().copied().map_err(io::Error::kind));
        }
        result.map(drop)
    }

    async fn parallel(
        &self,
        id: EndpointId,
        routes: Vec<TransportAddr>,
        end: Instant,
        progress: &RouteProgress<'_>,
    ) -> io::Result<()> {
        let mut flying = routes
            .into_iter()
            .map(|route| self.route(id, route, end, progress, None, None))
            .collect::<FuturesUnordered<_>>();
        let mut failure = None;
        while let Some(result) = flying.next().await {
            match result {
                Err(error) if !stops_dial(&error) => failure = Some(prefer_error(failure, error)),
                result => return result,
            }
        }
        Err(failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
    }

    async fn ordered(
        &self,
        id: EndpointId,
        routes: Vec<TransportAddr>,
        end: Instant,
        progress: &RouteProgress<'_>,
    ) -> io::Result<()> {
        let mut routes = routes.into_iter();
        let mut failure = None;
        while let Some(route) = routes.next() {
            let share = split_deadline(end, (routes.len() + 1) as u32);
            match self.route(id, route, share, progress, None, None).await {
                Err(error) if !stops_dial(&error) => failure = Some(prefer_error(failure, error)),
                result => return result,
            }
        }
        Err(failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
    }
}

/// Coordinate restricted signaling routes and out-of-band contact lookup.
///
/// When `contact_lookup_immediate` is `true` (e.g., MQTT/IRC precedes Iroh in
/// `policy.signaling` or no Iroh relay is configured), `contact_lookup` runs
/// immediately at `t = 0` without waiting behind `RelayPacing`.
async fn schedule_contact_lane<R, L>(
    combined: bool,
    contact_lookup_immediate: bool,
    restricted_immediate: bool,
    pacing: &RelayPacing,
    authenticated: &AtomicBool,
    restricted: Option<R>,
    contact_lookup: Option<L>,
) -> io::Result<()>
where
    R: Future<Output = io::Result<()>>,
    L: Future<Output = io::Result<()>>,
{
    if contact_lookup_immediate {
        let lookup_done = CancellationToken::new();
        let lookup_done_signal = lookup_done.clone();
        let lookup_lane = async move {
            let res = match contact_lookup {
                Some(lookup) => lookup.await,
                None => Err(io::ErrorKind::NotConnected.into()),
            };
            lookup_done_signal.cancel();
            res
        };
        let restricted_lane = async move {
            let Some(restricted) = restricted else {
                return Err(io::ErrorKind::NotConnected.into());
            };
            if combined && !restricted_immediate {
                pacing.contact_ready().await;
            } else if !restricted_immediate {
                // MQTT/IRC outranks restricted signaling and no data relay is pacing:
                // give contact_lookup a bounded head-start (250ms or until it finishes).
                tokio::select! {
                    _ = lookup_done.cancelled() => {}
                    _ = time::sleep(Duration::from_millis(250)) => {}
                }
            }
            if authenticated.load(Ordering::Acquire) {
                return Err(io::ErrorKind::NotConnected.into());
            }
            restricted.await
        };
        return race(lookup_lane, restricted_lane).await;
    }

    if combined && !restricted_immediate {
        pacing.contact_ready().await;
        if authenticated.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
    }
    let mut contact_failure = None;
    if let Some(restricted) = restricted {
        match restricted.await {
            Err(error) if !stops_dial(&error) => {
                contact_failure = Some(error);
            }
            result => return result,
        }
    }
    if let Some(lookup) = contact_lookup {
        if authenticated.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        match lookup.await {
            Err(error) if !stops_dial(&error) => {
                return Err(prefer_error(contact_failure, error));
            }
            result => return result,
        }
    }
    Err(contact_failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
}

/// One queue and one in-flight set for all first-dial data relays, strictly
/// ordered by unified `policy.data_relays` 0-based `rank` across both static
/// external relays and discovered `MID1` member-relay candidates.
async fn schedule_relays<F: Future<Output = io::Result<()>>>(
    initial: Vec<TransportAddr>,
    mut discovery: Option<impl Stream<Item = TransportAddr> + Unpin>,
    relay_rank: Option<Arc<RelayRouteRank>>,
    static_end: Instant,
    deadline: Instant,
    pacing: &RelayPacing,
    mut dial: impl FnMut(TransportAddr, Instant) -> F,
) -> io::Result<()> {
    let rank_of = |route: &TransportAddr| {
        relay_rank
            .as_ref()
            .map_or(u16::MAX, |scorer| scorer(route))
    };
    let mut seen: BTreeSet<_> = initial.iter().cloned().collect();
    pacing.candidates.store(seen.len(), Ordering::Relaxed);
    let mut static_pending = initial.len();
    let mut seq = 0usize;
    let mut queue: BTreeMap<(u16, usize), (TransportAddr, bool)> = BTreeMap::new();
    for route in initial {
        queue.insert((rank_of(&route), seq), (route, true));
        seq += 1;
    }
    // Drain any immediately-ready member-relay candidates before claiming slot 1
    // so a rank-0 PreferredPeer MID1 route precedes a rank-1 ExternalRelay at t=0.
    if let Some(stream) = discovery.as_mut() {
        while let Some(maybe_route) = futures_util::FutureExt::now_or_never(stream.next()) {
            match maybe_route {
                Some(route) if seen.insert(route.clone()) => {
                    pacing.candidates.fetch_add(1, Ordering::Relaxed);
                    queue.insert((rank_of(&route), seq), (route, false));
                    seq += 1;
                }
                None => {
                    discovery = None;
                    break;
                }
                _ => {}
            }
        }
    }
    let mut flying = FuturesUnordered::new();
    let mut failure = None;
    let mut clock = pacing.first.subscribe();
    let second = async {
        let first = first_relay(&mut clock).await;
        time::sleep_until(first.at + first.stagger).await;
    };
    let expire = time::sleep_until(deadline);
    tokio::pin!(second, expire);
    let mut slots = 1;
    loop {
        while flying.len() < slots {
            let Some((_, (route, is_static))) = queue.pop_first() else {
                break;
            };
            let until = if is_static {
                let remaining_static = queue.values().filter(|(_, s)| *s).count();
                split_deadline(static_end, (remaining_static + 1).div_ceil(2) as u32)
            } else {
                deadline
            };
            let dial = dial(route, until);
            flying.push(async move { (is_static, dial.await) });
        }
        if static_pending == 0 {
            pacing.static_drained.cancel();
        }
        if flying.is_empty() && queue.is_empty() {
            pacing.idle.cancel();
            if discovery.is_none() {
                return Err(failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()));
            }
        }
        tokio::select! { biased;
            _ = &mut expire => return Err(io::ErrorKind::TimedOut.into()),
            Some((is_static, result)) = flying.next(), if !flying.is_empty() => match result {
                Err(error) if !stops_dial(&error) => {
                    if is_static {
                        static_pending -= 1;
                    }
                    failure = Some(prefer_error(failure, error));
                    // A route that actually started owns the head start even
                    // if it fails before the stagger expires.
                    if slots == 1 && pacing.first.borrow().is_some() {
                        slots = 0;
                    }
                },
                result => return result,
            },
            _ = &mut second, if slots < 2 => slots = 2,
            route = async {
                match discovery.as_mut() {
                    Some(stream) => stream.next().await,
                    None => None,
                }
            }, if discovery.is_some() => {
                match route {
                    Some(route) if seen.insert(route.clone()) => {
                        pacing.candidates.fetch_add(1, Ordering::Relaxed);
                        queue.insert((rank_of(&route), seq), (route, false));
                        seq += 1;
                    }
                    None => discovery = None,
                    _ => {},
                }
            },
        }
    }
}

async fn first_relay(clock: &mut watch::Receiver<Option<RelayStart>>) -> RelayStart {
    clock
        .wait_for(Option::is_some)
        .await
        .expect("relay clock lives through the race")
        .unwrap()
}

pub(super) fn split_deadline(end: Instant, shares: u32) -> Instant {
    let now = Instant::now();
    now + end.saturating_duration_since(now) / shares
}

async fn race(
    left: impl Future<Output = io::Result<()>>,
    right: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    tokio::pin!(left, right);
    let (failure, other) = tokio::select! { biased;
        result = &mut left => match result {
            Err(error) if !stops_dial(&error) => (error, right.await),
            result => return result,
        },
        result = &mut right => match result {
            Err(error) if !stops_dial(&error) => (error, left.await),
            result => return result,
        },
    };
    match other {
        // An empty lane (e.g. no cold routes) shouldn't hide a real failure.
        Err(error) if error.kind() == io::ErrorKind::NotConnected && error.get_ref().is_none() => {
            Err(failure)
        }
        Err(error) if !stops_dial(&error) => Err(prefer_error(Some(failure), error)),
        result => result,
    }
}

pub(super) fn stops_dial(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
    )
}

pub(super) fn prefer_error(previous: Option<io::Error>, next: io::Error) -> io::Error {
    previous
        .filter(|error| error.kind() == io::ErrorKind::Unsupported)
        .unwrap_or(next)
}

fn dial_error(error: ConnectError) -> io::Error {
    let kind = match &error {
        ConnectError::Connect {
            source: ConnectWithOptsError::LocallyRejected { .. },
            ..
        } => io::ErrorKind::PermissionDenied,
        ConnectError::Connecting {
            source: ConnectingError::AdmissionFailed { reason, .. },
            ..
        } => match reason.kind() {
            io::ErrorKind::InvalidData => io::ErrorKind::InvalidInput,
            io::ErrorKind::Interrupted => io::ErrorKind::ConnectionAborted,
            kind => kind,
        },
        ConnectError::Connecting {
            source:
                ConnectingError::ConnectionError {
                    source: ConnectionError::ApplicationClosed(closed),
                    ..
                },
            ..
        } if closed.reason.as_ref() == MEMBER_ADMISSION_DENIED => io::ErrorKind::PermissionDenied,
        ConnectError::Connecting {
            source:
                ConnectingError::ConnectionError {
                    source: ConnectionError::ApplicationClosed(closed),
                    ..
                },
            ..
        } if closed.reason.as_ref() == MEMBER_DATA_UNAVAILABLE => io::ErrorKind::NotConnected,
        ConnectError::Connecting {
            source:
                ConnectingError::ConnectionError {
                    source: ConnectionError::ConnectionClosed(closed),
                    ..
                },
            ..
        } if closed.error_code == noq::TransportErrorCode::crypto(0x78) => {
            io::ErrorKind::Unsupported
        }
        // The iroh TLS verifier reports unknown_ca when the actual raw public
        // key differs from the requested identity.
        ConnectError::Connecting {
            source:
                ConnectingError::ConnectionError {
                    source: ConnectionError::TransportError(transport),
                    ..
                },
            ..
        } if transport.code == noq::TransportErrorCode::crypto(0x30) => io::ErrorKind::InvalidData,
        ConnectError::Connect {
            source: ConnectWithOptsError::AttemptTimedOut { .. },
            ..
        }
        | ConnectError::Connecting {
            source: ConnectingError::AttemptTimedOut { .. },
            ..
        } => io::ErrorKind::TimedOut,
        ConnectError::Connect {
            source: ConnectWithOptsError::AttemptCancelled { .. },
            ..
        }
        | ConnectError::Connecting {
            source: ConnectingError::AttemptCancelled { .. },
            ..
        } => io::ErrorKind::Interrupted,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, error)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn found_member_relays_share_the_public_relay_timeline() {
        let public =
            |host| TransportAddr::Relay(format!("https://{host}.example.net").parse().unwrap());
        let first = public("first");
        let second = public("second");
        let member = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(42, b"mid1"));
        let tail = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(42, b"tail"));
        let ms = Duration::from_millis;

        for (arrives, budget, public_count) in [(50, 4000, 1), (300, 4000, 2), (50, 120, 2)] {
            let now = Instant::now();
            let deadline = now + ms(budget);
            let starts = RefCell::new(Vec::new());
            let active = Cell::new(0);
            struct Active<'a>(&'a Cell<usize>);
            impl Drop for Active<'_> {
                fn drop(&mut self) {
                    self.0.set(self.0.get() - 1);
                }
            }
            let pacing = RelayPacing::default();
            let discovery = futures_util::stream::once(time::sleep_until(now + ms(arrives)))
                .flat_map(|()| {
                    futures_util::stream::iter([member.clone(), member.clone(), tail.clone()])
                })
                .boxed();
            let mut race = std::pin::pin!(schedule_relays(
                [first.clone(), second.clone()]
                    .into_iter()
                    .take(public_count)
                    .collect(),
                Some(discovery),
                None,
                deadline,
                deadline,
                &pacing,
                |route, until| {
                    let starts = &starts;
                    let active = &active;
                    let pacing = &pacing;
                    let first = &first;
                    let member = &member;
                    async move {
                        assert!(Instant::now() < until);
                        active.set(active.get() + 1);
                        let _active = Active(active);
                        assert!(active.get() <= 2);
                        starts
                            .borrow_mut()
                            .push((route.clone(), Instant::now() - now));
                        pacing.started(Instant::now(), deadline);
                        if &route == first && arrives == 300 {
                            time::sleep_until(now + ms(350)).await;
                            return Err(io::ErrorKind::ConnectionRefused.into());
                        }
                        if &route == member {
                            assert_eq!(until, deadline);
                            time::sleep_until(now + ms(if arrives == 300 { 360 } else { 260 }))
                                .await;
                            return Ok(());
                        }
                        std::future::pending().await
                    }
                },
            ));

            assert!(futures_util::poll!(race.as_mut()).is_pending());
            assert_eq!(*starts.borrow(), [(first.clone(), ms(0))]);
            match (arrives, budget) {
                (50, 4000) => {
                    time::advance(ms(50)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow().len(), 1);
                    time::advance(ms(199)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow().len(), 1);
                    time::advance(ms(2)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow()[1], (member.clone(), ms(251)));
                    time::advance(ms(10)).await;
                    race.await.unwrap();
                    assert_eq!(starts.borrow().len(), 2);
                }
                (300, 4000) => {
                    time::advance(ms(249)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow().len(), 1);
                    time::advance(ms(2)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow()[1], (second.clone(), ms(251)));
                    time::advance(ms(49)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow().len(), 2);
                    time::advance(ms(51)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow()[2], (member.clone(), ms(351)));
                    time::advance(ms(10)).await;
                    race.await.unwrap();
                    assert_eq!(starts.borrow().len(), 3);
                }
                (50, 120) => {
                    time::advance(ms(29)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow().len(), 1);
                    time::advance(ms(2)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    assert_eq!(starts.borrow()[1], (second.clone(), ms(31)));
                    time::advance(ms(19)).await;
                    assert!(futures_util::poll!(race.as_mut()).is_pending());
                    time::advance(ms(70)).await;
                    assert_eq!(race.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
                    assert_eq!(starts.borrow().len(), 2);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                active.get(),
                0,
                "winner or deadline must drop the losing lanes"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn contact_ready_waits_for_stagger_or_relay_idle() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(4);
        let pacing = RelayPacing::default();
        pacing.candidates.store(1, Ordering::Relaxed);

        // Before first relay starts, contact_ready remains pending.
        let ready = pacing.contact_ready();
        tokio::pin!(ready);
        assert!(futures_util::poll!(ready.as_mut()).is_pending());

        // With 1 relay candidate and 250ms stagger, contact_ready stays silent for
        // stagger * (candidates + 1) = 500ms so fast direct/primary dials emit 0 backup packets.
        pacing.started(now, deadline);
        time::advance(Duration::from_millis(499)).await;
        assert!(futures_util::poll!(ready.as_mut()).is_pending());

        // Past the stagger window, contact_ready wakes to trigger backup signaling.
        time::advance(Duration::from_millis(2)).await;
        assert!(futures_util::poll!(ready.as_mut()).is_ready());

        // Alternatively, if all relays are exhausted (idle), contact_ready wakes
        // immediately without waiting for the stagger window.
        let pacing2 = RelayPacing::default();
        pacing2.candidates.store(2, Ordering::Relaxed);
        let ready2 = pacing2.contact_ready();
        tokio::pin!(ready2);
        pacing2.started(Instant::now(), Instant::now() + Duration::from_secs(4));
        assert!(futures_util::poll!(ready2.as_mut()).is_pending());
        pacing2.idle.cancel();
        assert!(futures_util::poll!(ready2.as_mut()).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn contact_lookup_immediate_launches_at_t0_without_waiting_for_relay_pacing() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(4);
        let authenticated = AtomicBool::new(false);

        // Immediate mode: contact_lookup starts immediately at t = 0 even before
        // RelayPacing has received a relay start or finished its stagger window.
        let pacing_immediate = RelayPacing::default();
        pacing_immediate.candidates.store(2, Ordering::Relaxed);
        let lookup_started = std::cell::Cell::new(None);
        let restricted_started = std::cell::Cell::new(None);
        let lane = schedule_contact_lane(
            true,
            true,
            false,
            &pacing_immediate,
            &authenticated,
            Some(async {
                restricted_started.set(Some(Instant::now() - now));
                std::future::pending::<io::Result<()>>().await
            }),
            Some(async {
                lookup_started.set(Some(Instant::now() - now));
                Ok(())
            }),
        );
        tokio::pin!(lane);
        assert!(futures_util::poll!(lane.as_mut()).is_ready());
        assert_eq!(lookup_started.get(), Some(Duration::ZERO));
        assert_eq!(
            restricted_started.get(),
            None,
            "restricted Iroh lane should stay behind pacing when immediate lookup wins at t=0"
        );

        // Staggered mode (contact_lookup_immediate = false): contact_lookup waits
        // behind RelayPacing stagger before starting.
        let pacing_staggered = RelayPacing::default();
        pacing_staggered.candidates.store(1, Ordering::Relaxed);
        let staggered_started = std::cell::Cell::new(None);
        let lane2 = schedule_contact_lane(
            true,
            false,
            false,
            &pacing_staggered,
            &authenticated,
            None::<std::future::Pending<io::Result<()>>>,
            Some(async {
                staggered_started.set(Some(Instant::now() - now));
                Ok(())
            }),
        );
        tokio::pin!(lane2);
        assert!(futures_util::poll!(lane2.as_mut()).is_pending());
        assert_eq!(staggered_started.get(), None);

        pacing_staggered.started(now, deadline);
        time::advance(Duration::from_millis(499)).await;
        assert!(futures_util::poll!(lane2.as_mut()).is_pending());
        assert_eq!(staggered_started.get(), None);

        time::advance(Duration::from_millis(2)).await;
        assert!(futures_util::poll!(lane2.as_mut()).is_ready());
        assert_eq!(staggered_started.get(), Some(Duration::from_millis(501)));
    }
}

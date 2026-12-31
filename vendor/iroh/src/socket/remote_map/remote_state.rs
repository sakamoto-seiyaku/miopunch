use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use iroh_base::{EndpointId, TransportAddr};
use n0_future::{
    FuturesUnordered, MaybeFuture, MergeUnbounded, Stream, StreamExt,
    boxed::BoxStream,
    future::now_or_never,
    task::JoinSet,
    time::{self, Duration, Instant},
};
use n0_watcher::Watcher;
use noq::{Closed, PathStats, PathStatus, WeakConnectionHandle};
use noq_proto::{PathError, PathEvent as NoqPathEvent, PathId, n0_nat_traversal};
use rustc_hash::FxHashMap;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tracing::{Instrument, Level, Span, debug, error, event, info_span, instrument, trace, warn};

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
pub use self::member_udp::{
    verify_additional_direct_advances_past_failing_candidate,
    verify_private_lan_anti_starvation_invariants,
    verify_virtual_bridge_does_not_starve_public_candidate,
};
use self::path_state::RemotePathState;
pub(crate) use self::path_watcher::PathStateReceiver;
pub use self::{
    path_watcher::{Path, PathEvent, PathEventStream, PathList, PathListIter, PathListStream},
    remote_info::{RemoteInfo, TransportAddrInfo, TransportAddrUsage},
};
use super::{MappedAddrs, NetworkChange, NetworkChanges, Source};
use crate::{
    address_lookup::{AddressLookupFailed, AddressLookupServices, Item as AddressLookupItem},
    endpoint::DirectAddr,
    socket::{
        Metrics as SocketMetrics, RELAY_PATH_MAX_IDLE_TIMEOUT,
        remote_map::remote_state::path_watcher::PathStateSender,
        transports::{self, OwnedTransmit, TransportsSender},
    },
};

mod connection_routing;
use connection_routing::{ConnectionRouting, DirectSplit};

mod member_udp;
mod miocube_ext;
use member_udp::{DirectPaths, MemberUdpProbes, PrivateLanRoundInput, ProbeConditions};
#[cfg(not(wasm_browser))]
use miocube_ext::ConnectionSocket;
#[cfg(not(wasm_browser))]
pub(crate) use miocube_ext::MemberUdpPathWork;
#[cfg(feature = "miocube-test-hooks")]
use miocube_ext::RetirementFilterWork;
use miocube_ext::{ConnectionPurpose, MemberPaths, RetiredCustomPaths, SuspectPath};
pub(crate) use miocube_ext::{MemberPathPolicy, MioCubeMessage};

mod path_state;
mod path_watcher;
mod remote_info;

/// How often to attempt holepunching.
///
/// If there have been no changes to the NAT address candidates, holepunching will not be
/// attempted more frequently than at this interval.
const HOLEPUNCH_ATTEMPTS_INTERVAL: Duration = Duration::from_secs(5);
const MEMBER_REEVALUATION_INTERVAL: Duration = Duration::from_secs(1);
/// Minimum standby protection window for a newly-opened direct IP path so a
/// superior candidate (e.g. PrivateLan UDP) survives the 5s `BASELINE_UPGRADE_UP_DELAY`
/// before standby pruning can close secondary IP paths.
const NEW_IP_PATH_UPGRADE_PROTECTION: Duration = Duration::from_secs(6);

fn new_path_probe_budget(
    is_ip: bool,
    reevaluation_interval: Duration,
    probe_timeout: Duration,
) -> Duration {
    let base = 2 * reevaluation_interval.max(probe_timeout);
    if is_ip {
        base.max(NEW_IP_PATH_UPGRADE_PROTECTION)
    } else {
        base
    }
}
const MEMBER_DIRECT_ACK_STALL_MIN: Duration = Duration::from_millis(1800);
const LOCAL_PROBE_GRACE: Duration = Duration::from_millis(250);

/// A connection-specific retry is needed after noq issues further path IDs.
pub(crate) const PATH_IDENTIFIERS_UNAVAILABLE: &str =
    "path identifiers unavailable; retry explicit path";
pub(crate) const PATH_IDENTIFIERS_RETRY_INTERVAL: Duration = Duration::from_millis(333);

/// The latency at or under which we don't try to upgrade to a better path.
const GOOD_ENOUGH_LATENCY: Duration = Duration::from_millis(10);

// TODO: use this
// /// How long since the last activity we try to keep an established endpoint peering alive.
// ///
// /// It's also the idle time at which we stop doing QAD queries to keep NAT mappings alive.
// pub(super) const SESSION_ACTIVE_TIMEOUT: Duration = Duration::from_secs(45);

/// How often we try to upgrade to a better path.
///
/// Even if we have some non-relay route that works.
const UPGRADE_INTERVAL: Duration = Duration::from_secs(60);

/// The time after which an idle [`RemoteStateActor`] stops.
///
/// The actor only enters the idle state if no connections are active and no inbox senders exist
/// apart from the one stored in the endpoint map. Stopping and restarting the actor in this state
/// is not an issue; a timeout here serves the purpose of not stopping-and-recreating actors
/// in a high frequency, and to keep data about previous path around for subsequent connections.
const ACTOR_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// QUIC retransmits dropped Initials; a blocked transport must not retain them indefinitely.
const DATAGRAM_SEND_TIMEOUT: Duration = Duration::from_secs(3);

/// A stream of events from all paths for all connections.
///
/// The connection is identified using [`ConnId`].  The event `Err` variant happens when the
/// actor has lagged processing the events, which is rather critical for us.
type PathEvents = MergeUnbounded<
    Pin<Box<dyn Stream<Item = (ConnId, Result<NoqPathEvent, noq::Lagged>)> + Send + Sync>>,
>;

/// A stream of events of announced NAT traversal candidate addresses for all connections.
///
/// The connection is identified using [`ConnId`].
type AddrEvents = MergeUnbounded<
    Pin<
        Box<
            dyn Stream<Item = (ConnId, Result<n0_nat_traversal::Event, noq::Lagged>)> + Send + Sync,
        >,
    >,
>;

type MemberActivity = MergeUnbounded<Pin<Box<dyn Stream<Item = ConnId> + Send + Sync>>>;

/// The state we need to know about a single remote endpoint.
///
/// This actor manages all connections to the remote endpoint.  It will trigger holepunching
/// and select the best path etc.
pub(super) struct RemoteStateActor {
    /// All connections we have to this remote endpoint.
    connections: FxHashMap<ConnId, ConnectionState>,
    member_activity: MemberActivity,
    /// Shares the former 16-message bootstrap budget with the inbox. Pending
    /// carriers are driven by this actor rather than holding an async handler.
    bootstrap_sends: VecDeque<BootstrapSend>,
    bootstrap_flight: usize,
    #[cfg(feature = "miocube-test-hooks")]
    force_path_id_retry: Option<PathIdRetry>,
    /// State of the actor and hooks into the rest of the remote endpoint.
    ///
    /// This is on a separate struct so that we can have parallel mutable borrows to
    /// `connections` and `state`.
    state: State,
}

/// State of the [`RemoteStateActor`] and hooks into the rest of the remote endpoint.
struct State {
    /// The endpoint ID of the remote endpoint.
    endpoint_id: EndpointId,

    // Hooks into the rest of the Socket.
    //
    /// Metrics.
    metrics: Arc<SocketMetrics>,
    /// Our local addresses.
    ///
    /// These are our local addresses and any reflexive transport addresses.
    local_direct_addrs: n0_watcher::Direct<BTreeSet<DirectAddr>>,
    /// Live local network interface snapshot used for unified `AddressScope` classification.
    interface_state: n0_watcher::Direct<netwatch::interfaces::State>,
    /// The mapped addresses for this endpoint.
    mapped_addrs: MappedAddrs,
    /// Address lookup service, cloned from the socket.
    address_lookup: AddressLookupServices,
    /// Whether physical uplinks are preferred over third-party system VPN/TUN routes.
    physical_egress_preferred: Arc<AtomicBool>,

    // Internal state - Noq Connections we are managing.
    //
    /// Notifications when connections are closed.
    connections_close: FuturesUnordered<OnClosed>,
    /// Events emitted by Noq about path changes, for all paths, all connections.
    path_events: PathEvents,
    /// A stream of events of announced NAT traversal candidate addresses for all connections.
    addr_events: AddrEvents,

    // Internal state - Holepunching and path state.
    //
    /// All possible paths we are aware of.
    ///
    /// These paths might be entirely impossible to use, since they are added by Address Lookup
    /// mechanisms.  The are only potentially usable.
    paths: RemotePathState,
    /// Information about the last holepunching attempt.
    last_holepunch: Option<HolepunchAttempt>,

    /// The path we currently consider the preferred path to the remote endpoint.
    ///
    /// **We expect this path to work.** If we become aware this path is broken then it is
    /// set back to `None`.  Having a selected path does not mean we may not be able to get
    /// a better path: e.g. when the selected path is a relay path we still need to trigger
    /// holepunching regularly.
    ///
    /// We only select a path once the path is functional in Noq.
    selected_path: Option<transports::PathBinding>,
    /// Time at which we should schedule the next holepunch attempt.
    scheduled_holepunch: Option<Instant>,
    /// When to next attempt opening paths in [`Self::pending_open_paths`].
    scheduled_open_path: Option<Instant>,
    /// Paths which we still need to open.
    ///
    /// They failed to open because we did not have enough CIDs issued by the remote.
    pending_open_paths: VecDeque<transports::PathBinding>,

    // Internal state - address lookup
    //
    /// Stream of Address Lookup results, or always pending if Address Lookup is not running.
    address_lookup_stream: Option<BoxStream<Result<AddressLookupItem, AddressLookupFailed>>>,

    /// The path selector used to pick the preferred path among the candidates.
    path_selector: Arc<dyn PathSelector>,
    connection_path_selector: Option<Arc<dyn ConnectionPathSelector>>,
    reevaluation_interval: Option<Duration>,
    uses_path_health: bool,
}

#[cfg(feature = "miocube-test-hooks")]
struct PathIdRetry {
    connection: ConnId,
    pressure: Option<(
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
    )>,
}

impl RemoteStateActor {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        endpoint_id: EndpointId,
        local_direct_addrs: n0_watcher::Direct<BTreeSet<DirectAddr>>,
        interface_state: n0_watcher::Direct<netwatch::interfaces::State>,
        mapped_addrs: MappedAddrs,
        metrics: Arc<SocketMetrics>,
        address_lookup: AddressLookupServices,
        path_selector: Arc<dyn PathSelector>,
        connection_path_selector: Option<Arc<dyn ConnectionPathSelector>>,
        physical_egress_preferred: Arc<AtomicBool>,
    ) -> Self {
        let reevaluation_interval = connection_path_selector
            .as_ref()
            .map_or_else(
                || path_selector.reevaluation_interval(),
                |selector| selector.reevaluation_interval(),
            )
            .map(|interval| interval.clamp(Duration::from_millis(250), Duration::from_secs(30)));
        let uses_path_health = connection_path_selector
            .as_ref()
            .is_some_and(|selector| selector.uses_path_health());
        Self {
            connections: FxHashMap::default(),
            member_activity: MemberActivity::default(),
            bootstrap_sends: VecDeque::new(),
            bootstrap_flight: 0,
            #[cfg(feature = "miocube-test-hooks")]
            force_path_id_retry: None,
            state: State {
                endpoint_id,
                metrics: metrics.clone(),
                local_direct_addrs,
                interface_state,
                mapped_addrs,
                address_lookup,
                physical_egress_preferred,
                connections_close: Default::default(),
                path_events: Default::default(),
                addr_events: Default::default(),
                paths: RemotePathState::new(metrics),
                last_holepunch: None,
                selected_path: Default::default(),
                scheduled_holepunch: None,
                scheduled_open_path: None,
                pending_open_paths: VecDeque::new(),
                address_lookup_stream: None,
                path_selector,
                connection_path_selector,
                reevaluation_interval,
                uses_path_health,
            },
        }
    }

    pub(super) fn start(
        self,
        initial_msgs: Vec<RemoteStateMessage>,
        network_changes: Arc<NetworkChanges>,
        tasks: &mut JoinSet<(EndpointId, Vec<RemoteStateMessage>)>,
        shutdown_token: CancellationToken,
        parent_span: Span,
    ) -> mpsc::Sender<RemoteStateMessage> {
        let (tx, rx) = mpsc::channel(BOOTSTRAP_SEND_SLOTS);
        let endpoint_id = self.state.endpoint_id;

        // Ideally we'd use the endpoint span as parent.  We'd have to plug that span into
        // here somehow.  Instead we have no parent and explicitly set the me attribute.  If
        // we don't explicitly set a span we get the spans from whatever call happens to
        // first create the actor, which is often very confusing as it then keeps those
        // spans for all logging of the actor.
        tasks.spawn(
            self.run(initial_msgs, rx, network_changes, shutdown_token)
                .instrument(info_span!(
                    parent: parent_span,
                    "RemoteStateActor",
                    remote = %endpoint_id.fmt_short(),
                )),
        );
        tx
    }

    /// Runs the main loop of the actor.
    async fn run(
        mut self,
        initial_msgs: Vec<RemoteStateMessage>,
        mut inbox: mpsc::Receiver<RemoteStateMessage>,
        network_changes: Arc<NetworkChanges>,
        shutdown_token: CancellationToken,
    ) -> (EndpointId, Vec<RemoteStateMessage>) {
        trace!("actor started");
        // Snapshot reads in message handlers advance their watcher. Keep the
        // address-change notification independent so every connection is updated.
        let mut local_addr_updates = self.state.local_direct_addrs.clone();
        for msg in initial_msgs {
            self.handle_message(msg);
        }
        let idle_timeout = time::sleep(ACTOR_MAX_IDLE_TIMEOUT);
        n0_future::pin!(idle_timeout);

        let check_connections = time::interval(UPGRADE_INTERVAL);
        n0_future::pin!(check_connections);

        let mut next_reevaluation = None;
        loop {
            let bootstrap_paths = if self.bootstrap_sends.is_empty() {
                Vec::new()
            } else {
                self.state.bootstrap_paths()
            };
            let reevaluation_interval = self.state.reevaluation_interval.or_else(|| {
                self.connections
                    .values()
                    .any(|state| state.member_paths.is_some())
                    .then_some(MEMBER_REEVALUATION_INTERVAL)
            });
            if let Some(interval) = reevaluation_interval {
                next_reevaluation.get_or_insert_with(|| Instant::now() + interval);
            } else {
                next_reevaluation = None;
            }
            let reevaluation = match next_reevaluation {
                Some(when) => MaybeFuture::Some(time::sleep_until(when)),
                None => MaybeFuture::None,
            };
            n0_future::pin!(reevaluation);
            let scheduled_path_open = match self.state.scheduled_open_path {
                Some(when) => MaybeFuture::Some(time::sleep_until(when)),
                None => MaybeFuture::None,
            };
            n0_future::pin!(scheduled_path_open);
            let scheduled_hp = match self.state.scheduled_holepunch {
                Some(when) => MaybeFuture::Some(time::sleep_until(when)),
                None => MaybeFuture::None,
            };
            n0_future::pin!(scheduled_hp);
            let standby_recycle = match self.next_member_standby_deadline(Instant::now()) {
                Some(when) => MaybeFuture::Some(time::sleep_until(when)),
                None => MaybeFuture::None,
            };
            n0_future::pin!(standby_recycle);
            if !self.is_idle(&inbox) {
                idle_timeout
                    .as_mut()
                    .reset(Instant::now() + ACTOR_MAX_IDLE_TIMEOUT);
            }

            tokio::select! {
                biased;

                _ = shutdown_token.cancelled() => {
                    trace!("actor cancelled");
                    break;
                }
                change = network_changes.next() => {
                    let NetworkChange { is_major, families, unaffected_ips } = change;
                    self.handle_msg_network_change(is_major, families, unaffected_ips);
                }
                _ = std::future::poll_fn(|cx| poll_bootstrap_sends(
                    &mut self.bootstrap_sends, &bootstrap_paths, cx,
                )), if !self.bootstrap_sends.is_empty() => {}
                msg = inbox.recv() => {
                    match msg {
                        Some(msg) => self.handle_message(msg),
                        None => break,
                    }
                }
                Some((id, evt)) = self.state.path_events.next() => {
                    self.handle_path_event(id, evt);
                }
                Some((id, evt)) = self.state.addr_events.next() => {
                    trace!(?id, ?evt, "remote addrs updated, triggering holepunching");
                    let server_added = matches!(&evt, Ok(n0_nat_traversal::Event::AddressAdded(_)))
                        && self.connections.get(&id).and_then(|state| state.handle.upgrade())
                            .is_some_and(|conn| conn.side().is_server());
                    let mut refresh_marked = false;
                    if let Ok(n0_nat_traversal::Event::AddressAdded(address)) = &evt
                        && let Some(state) = self.connections.get_mut(&id)
                    {
                        let healthy = state.purpose == ConnectionPurpose::Ordinary
                            && state.custom_data_policy
                            && state.handle.upgrade().is_some_and(|conn| {
                            state.paths.iter().any(|(id, path)| {
                                !path.is_relay()
                                    && state.path_is_qualified(*id, &conn)
                                    && state.member_paths.as_ref().is_some_and(|member| {
                                        conn.path_stats(*id).is_some_and(|stats| member.has_current_ack(*id, &stats))
                                    })
                            })
                        });
                        if healthy
                            && let Some(member) = &mut state.member_paths
                            && member.policy.permits(transports::Addr::Ip(*address))
                        {
                            member.udp_probes.peer_added(*address);
                            refresh_marked = true;
                        }
                    } else if let Ok(n0_nat_traversal::Event::AddressRemoved(address)) = &evt
                        && let Some(member) = self.connections.get_mut(&id)
                            .and_then(|state| state.member_paths.as_mut())
                    {
                        member.udp_probes.peer_removed(address);
                    }
                    // REACH_OUT already drives a non-member server's own round.
                    // For member connections, also wake the planner on AddressAdded
                    // so newly announced peer candidates (e.g. VPN/Overlay) can be
                    // answered/probed immediately without waiting for another event.
                    let has_member_paths = self
                        .connections
                        .get(&id)
                        .is_some_and(|state| state.member_paths.is_some());
                    if server_added && !refresh_marked && !has_member_paths {
                        continue;
                    }
                    if has_member_paths {
                        self.update_member_udp(id, true);
                    } else {
                        self.trigger_holepunching();
                    }
                }
                Some(id) = self.member_activity.next() => {
                    self.refresh_member_idle(id, Instant::now());
                    self.select_path();
                    self.update_member_udp(id, false);
                }
                Some((conn_id, closed)) = self.state.connections_close.next(), if !self.state.connections_close.is_empty() => {
                    self.handle_connection_close(conn_id, closed);
                }
                res = local_addr_updates.updated() => {
                    if let Err(n0_watcher::Disconnected) = res {
                        trace!("direct address watcher disconnected, shutting down");
                        break;
                    }
                    self.update_local_direct_address();
                    self.update_active_member_udp();
                    trace!("local addrs updated, triggering holepunching");
                    self.trigger_holepunching();
                }
                _ = &mut scheduled_path_open => {
                    trace!("triggering scheduled path_open");
                    self.state.scheduled_open_path = None;
                    let mut addrs = std::mem::take(&mut self.state.pending_open_paths);
                    while let Some(addr) = addrs.pop_front() {
                        self.open_path_on_all_conns(&addr);
                    }
                }
                _ = &mut scheduled_hp => {
                    trace!("triggering scheduled holepunching");
                    self.state.scheduled_holepunch = None;
                    self.trigger_holepunching();
                }
                _ = &mut standby_recycle => {
                    trace!("triggering standby direct custom path recycle check");
                    self.select_path();
                }
                Some(item) = maybe_next(self.state.address_lookup_stream.as_mut()), if self.state.address_lookup_stream.is_some() => {
                    self.state.handle_address_lookup_item(item);
                    self.update_active_member_udp();
                }
                _ = check_connections.tick() => {
                    self.check_connections();
                }
                _ = &mut reevaluation => {
                    // Reschedule from now: a busy actor never catches up with a
                    // burst of delayed maintenance. No discovery or redial here.
                    next_reevaluation = reevaluation_interval.map(|interval| Instant::now() + interval);
                    self.reevaluate_paths();
                    self.update_active_member_udp();
                }
                _ = &mut idle_timeout => {
                    if self.is_idle(&inbox) {
                        trace!("idle timeout expired and still idle: terminate actor");
                        break;
                    } else {
                        // Seems like we weren't really idle, so we reset
                        idle_timeout.as_mut().reset(Instant::now() + ACTOR_MAX_IDLE_TIMEOUT);
                    }
                }
            }
        }

        inbox.close();
        // There might be a race between checking `inbox.is_empty()` and `inbox.close()`,
        // so we pull out all messages that are left over.
        let mut leftover_msgs = Vec::with_capacity(inbox.len());
        inbox.recv_many(&mut leftover_msgs, inbox.len()).await;

        trace!("actor terminating");
        (self.state.endpoint_id, leftover_msgs)
    }

    /// Returns `true` if the actor is fully idle.
    fn is_idle(&self, inbox: &mpsc::Receiver<RemoteStateMessage>) -> bool {
        self.connections.is_empty()
            && inbox.is_empty()
            && self.state.paths.resolve_requests_is_empty()
    }

    /// Handles an actor message.
    ///
    /// Error returns are fatal and kill the actor.
    #[instrument(skip(self))]
    fn handle_message(&mut self, msg: RemoteStateMessage) {
        // trace!("handling message");
        match msg {
            RemoteStateMessage::SendDatagram(sender, transmit, cancelled) => {
                if self.bootstrap_sends.len() >= BOOTSTRAP_SEND_SLOTS {
                    // QUIC retransmits dropped Initials; do not let blocked carriers
                    // retain unbounded work or prevent control messages being handled.
                    debug!("dropping datagram: send task limit reached");
                } else {
                    self.bootstrap_sends.push_back(BootstrapSend {
                        sender,
                        transmit,
                        flight: self.bootstrap_flight,
                        cancelled: Box::pin(cancelled.cancelled_owned()),
                        deadline: Box::pin(time::sleep(DATAGRAM_SEND_TIMEOUT)),
                        pending_paths: Vec::new(),
                    });
                    self.bootstrap_flight = self.bootstrap_flight.wrapping_add(1);
                }
            }
            RemoteStateMessage::AddConnection(handle, restricted, tx) => {
                self.handle_msg_add_connection(handle, restricted, tx);
            }
            RemoteStateMessage::MioCube(message) => self.handle_miocube_message(message),
            RemoteStateMessage::ResolveRemote(addrs, tx) => {
                self.state.handle_msg_resolve_remote(addrs, tx);
                self.update_active_member_udp();
            }
            RemoteStateMessage::RemoteInfo(tx) => {
                let addrs = self.state.paths.to_remote_addrs();
                let info = RemoteInfo {
                    endpoint_id: self.state.endpoint_id,
                    addrs,
                };
                tx.send(info).ok();
            }
        }
    }

    /// Updates the local [`DirectAddr`]s to all connections.
    ///
    /// Each connection needs to have the local direct addresses to use as QNT address
    /// candidates.
    fn update_local_direct_address(&mut self) {
        let local_addrs = self.state.local_candidates();
        let interfaces = self.state.interfaces_snapshot();
        for state in self
            .connections
            .values()
            .filter(|state| state.purpose != ConnectionPurpose::Control)
        {
            if let Some(conn) = state.handle.upgrade() {
                if state.member_paths.is_some() {
                    // Members schedule additions within their own window. Retire
                    // vanished addresses even when a healthy path needs no probes,
                    // while preserving this connection's live physical-bypass ports.
                    #[cfg(not(wasm_browser))]
                    let bypass_addrs = state.live_physical_bypass_addrs();
                    #[cfg(not(wasm_browser))]
                    if !bypass_addrs.is_empty() {
                        let mut keep_addrs = local_addrs.clone();
                        keep_addrs.extend(bypass_addrs);
                        let _ = withdraw_stale_qnt_candidates(&conn, &keep_addrs);
                    } else {
                        let _ = withdraw_stale_qnt_candidates(&conn, &local_addrs);
                    }
                    #[cfg(wasm_browser)]
                    let _ = withdraw_stale_qnt_candidates(&conn, &local_addrs);
                } else {
                    update_qnt_candidates(&conn, &local_addrs, interfaces.as_ref(), None);
                }
            }
        }
    }

    /// Triggers holepunching to the remote endpoint.
    ///
    /// This will manage the entire process of holepunching with the remote endpoint.
    ///
    /// - Holepunching happens on the Connection with the lowest [`ConnId`] which is a
    ///   client.
    ///   - Both endpoints may initiate holepunching if both have a client connection.
    ///   - Any opened paths are opened on all other connections without holepunching.
    /// - If there are no changes in local or remote candidate addresses since the
    ///   last attempt **and** there was a recent attempt, a trigger_holepunching call
    ///   will be scheduled instead.
    fn trigger_holepunching(&mut self) {
        if self.connections.is_empty() {
            trace!("not holepunching: no connections");
            return;
        }

        let Some(conn) = self
            .connections
            .iter()
            .filter(|(_, state)| {
                state.purpose != ConnectionPurpose::Control && state.member_paths.is_none()
            })
            .filter_map(|(id, state)| state.handle.upgrade().map(|conn| (*id, conn)))
            .filter(|(_, conn)| conn.side().is_client())
            .min_by_key(|(id, _)| *id)
            .map(|(_, conn)| conn)
        else {
            trace!("not holepunching: no client connection");
            return;
        };
        let remote_candidates = match conn.get_remote_nat_traversal_addresses() {
            Ok(addrs) => BTreeSet::from_iter(addrs),
            Err(err) => {
                warn!("failed to get nat candidate addresses: {err:#}");
                return;
            }
        };
        let local_candidates = self.state.local_candidates();
        let new_candidates = self
            .state
            .last_holepunch
            .as_ref()
            .map(|last_hp| {
                // Addrs are allowed to disappear, but if there are new ones we need to
                // holepunch again.
                trace!(
                    ?last_hp,
                    ?local_candidates,
                    ?remote_candidates,
                    "candidates to holepunch?"
                );
                !remote_candidates.is_subset(&last_hp.remote_candidates)
                    || !local_candidates.is_subset(&last_hp.local_candidates)
            })
            .unwrap_or(true);
        if !new_candidates && let Some(ref last_hp) = self.state.last_holepunch {
            let next_hp = last_hp.when + HOLEPUNCH_ATTEMPTS_INTERVAL;
            let now = Instant::now();
            if next_hp > now {
                trace!(scheduled_in = ?(next_hp - now), "not holepunching: no new addresses");
                self.state.scheduled_holepunch = Some(next_hp);
                return;
            }
        }

        self.state.do_holepunching(conn);
    }

    fn open_path_on_all_conns(&mut self, open_addr: &transports::PathBinding) {
        for (conn_id, conn_state) in self.connections.iter() {
            if (conn_state.member_paths.is_some() && open_addr.is_ip())
                || conn_state.requires_path_ack(open_addr)
            {
                continue;
            }
            let Some(conn) = conn_state.handle.upgrade() else {
                continue;
            };
            let _ = self
                .state
                .open_path_on_conn(*conn_id, conn_state, &conn, open_addr, false);
        }
    }

    /// Handles regularly checking if any paths need hole punching currently
    ///
    /// Currently we need to have 1 IP path, with a good enough latency.
    fn check_connections(&mut self) {
        let mut is_goodenough = true;
        for conn_state in self
            .connections
            .values()
            .filter(|state| state.member_paths.is_none())
        {
            let mut is_conn_goodenough = false;
            if let Some(conn) = conn_state.handle.upgrade() {
                let min_ip_rtt = conn_state
                    .paths
                    .iter()
                    .filter_map(|(path_id, addr)| {
                        if addr.is_ip() {
                            conn.path_stats(*path_id).map(|stats| stats.rtt)
                        } else {
                            None
                        }
                    })
                    .min();

                if let Some(min_ip_rtt) = min_ip_rtt {
                    let is_latency_goodenough = min_ip_rtt <= GOOD_ENOUGH_LATENCY;
                    is_conn_goodenough = is_latency_goodenough;
                } else {
                    // No IP transport found
                    is_conn_goodenough = false;
                }
            }
            is_goodenough &= is_conn_goodenough;
        }

        if !is_goodenough {
            debug!("connections are not good enough, triggering holepunching");
            self.trigger_holepunching();
        }
    }
}

impl State {
    /// Handles [`RemoteStateMessage::ResolveRemote`].
    fn handle_msg_resolve_remote(
        &mut self,
        addrs: BTreeSet<TransportAddr>,
        tx: oneshot::Sender<Result<(), AddressLookupFailed>>,
    ) {
        let addrs = to_transports_addr(self.endpoint_id, addrs);
        self.paths.insert_multiple(addrs, Source::App);
        self.paths.resolve_remote(tx);
        // Start Address Lookup if we have no selected path.
        self.trigger_address_lookup();
    }

    /// Triggers Address Lookup for the remote endpoint, if needed.
    ///
    /// Does not start Address Lookup if we have a selected path or if Address Lookup is
    /// currently running.
    fn trigger_address_lookup(&mut self) {
        let reusable_selected = self
            .selected_path
            .as_ref()
            .is_some_and(|path| self.may_bootstrap_on(path));
        if reusable_selected || self.address_lookup_stream.is_some() {
            return;
        }
        let stream = self.address_lookup.resolve(self.endpoint_id);
        let stream = stream.filter_map(|item| match item {
            // We don't care about errors from individual services, we just continue.
            // Individual errors are buffered into the final error by `AddressLookupServices::resolve`,
            // and if the lookup fails we return them upstream with the final `AddressLookupFailed` error.
            Ok(Err(_err)) => None,
            Ok(Ok(item)) => Some(Ok(item)),
            Err(err) => Some(Err(err)),
        });
        self.address_lookup_stream = Some(Box::pin(stream));
    }

    /// Handles an address lookup result.
    ///
    /// All address lookup results end up being sent here. It takes care of updating the
    /// [`RemotePathState`] with the results.
    fn handle_address_lookup_item(
        &mut self,
        item: Option<Result<AddressLookupItem, AddressLookupFailed>>,
    ) {
        match item {
            None => {
                self.paths.address_lookup_finished(Ok(()));
                self.address_lookup_stream = None;
            }
            Some(Err(err)) => {
                if let AddressLookupFailed::NoServiceConfigured { .. } = err {
                    trace!("Address Lookup not configured");
                } else {
                    debug!("Address Lookup failed: {err:#}");
                }
                self.paths.address_lookup_finished(Err(err));
                self.address_lookup_stream = None;
            }
            Some(Ok(item)) => {
                if item.endpoint_id() != self.endpoint_id {
                    warn!(
                        ?item,
                        "Address Lookup emitted item for wrong remote endpoint"
                    );
                } else {
                    let source = Source::AddressLookup {
                        name: item.provenance().to_string(),
                    };
                    let addrs =
                        to_transports_addr(self.endpoint_id, item.into_endpoint_addr().addrs);
                    self.paths.insert_multiple(addrs, source);
                }
            }
        }
    }

    /// Unconditionally perform holepunching.
    #[instrument(skip_all)]
    fn do_holepunching(&mut self, conn: noq::Connection) {
        self.metrics.holepunch_attempts.inc();
        let local_candidates = self.local_candidates();
        match conn.initiate_nat_traversal_round() {
            Ok(remote_candidates) => {
                let remote_candidates = remote_candidates
                    .iter()
                    .map(|addr| SocketAddr::new(addr.ip().to_canonical(), addr.port()))
                    .collect();
                event!(
                    target: "iroh::_events::qnt::init",
                    Level::DEBUG,
                    remote = %self.endpoint_id.fmt_short(),
                    ?local_candidates,
                    ?remote_candidates,
                );
                self.last_holepunch = Some(HolepunchAttempt {
                    when: Instant::now(),
                    local_candidates,
                    remote_candidates,
                });
            }
            Err(err) => {
                debug!("failed to initiate NAT traversal: {err:#}");
                use noq_proto::n0_nat_traversal::Error;
                match err {
                    Error::Closed
                    | Error::TooManyAddresses
                    | Error::WrongConnectionSide
                    | Error::ExtensionNotNegotiated => {
                        // Fatal, no need to retry for now
                    }
                    Error::Multipath(_) | Error::NotEnoughAddresses => {
                        // Retry in a bit
                        let now = Instant::now();
                        let next_hp = now + Duration::from_millis(100);
                        trace!(scheduled_in = ?(next_hp - now), "holepunching retry");
                        self.scheduled_holepunch = Some(next_hp);
                    }
                }
            }
        }
    }

    fn set_path_status(
        &mut self,
        conn_id: ConnId,
        path: &noq::Path,
        network_path: &transports::PathBinding,
    ) {
        let status = self.path_status_for_addr(network_path);
        match path.set_status(status) {
            Err(error) => warn!(?error, ?network_path, ?status, "set_status failed"),
            Ok(prev_status) if prev_status != status => {
                event!(
                    target: "iroh::_events::path::set_status",
                    Level::DEBUG,
                    remote = %self.endpoint_id.fmt_short(),
                    %conn_id,
                    path_id=%path.id(),
                    %network_path,
                    ?status,
                    ?prev_status,
                );
            }
            Ok(_) => {}
        }
    }

    /// Returns the [`PathStatus`] for `addr`.
    ///
    /// Returns [`PathStatus::Available`] if `addr` is the currently-selected path,
    /// or [`PathStatus::Backup`] otherwise.
    fn path_status_for_addr(&self, addr: &transports::PathBinding) -> PathStatus {
        if Some(addr) == self.selected_path.as_ref() {
            PathStatus::Available
        } else {
            PathStatus::Backup
        }
    }

    /// Returns the current set of local direct addresses.
    fn local_candidates(&mut self) -> BTreeSet<SocketAddr> {
        self.local_direct_addrs
            .get()
            .iter()
            .map(|d| d.addr)
            .collect()
    }
}

/// Updates QNT's candidate addresses to be the current set of direct addresses.
///
/// `direct_addrs` must be a set of addresses extracted from the endpoint's current
/// [`DirectAddr`]s.
fn update_qnt_candidates(
    conn: &noq::Connection,
    direct_addrs: &BTreeSet<SocketAddr>,
    interfaces: Option<&netwatch::interfaces::State>,
    peer_ip: Option<IpAddr>,
) {
    let Some(noq_candidates) = withdraw_stale_qnt_candidates(conn, direct_addrs) else {
        return;
    };
    let mut additions: Vec<SocketAddr> =
        direct_addrs.difference(&noq_candidates).copied().collect();
    netwatch::interfaces::sort_socket_addrs_by_scope(&mut additions, interfaces, peer_ip);
    for addr in additions {
        let result = conn.add_nat_traversal_address(addr);
        if addr.is_ipv6() && std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some() {
            eprintln!(
                "PEER_IPV6 qnt-announce stable_id={} address={addr} result={result:?}",
                conn.stable_id(),
            );
        }
        if let Err(err) = result {
            warn!("failed adding local addr: {err:#}",);
        }
    }
    trace!(?direct_addrs, "updated local QNT addresses");
}

/// Withdraw obsolete addresses and return the advertisements seen before the update.
fn withdraw_stale_qnt_candidates(
    conn: &noq::Connection,
    current: &BTreeSet<SocketAddr>,
) -> Option<BTreeSet<SocketAddr>> {
    let announced = match conn.get_local_nat_traversal_addresses() {
        Ok(addrs) => BTreeSet::from_iter(addrs),
        Err(err) => {
            warn!("failed to get local nat candidates: {err:#}");
            return None;
        }
    };
    for addr in announced.difference(current) {
        if let Err(err) = conn.remove_nat_traversal_address(*addr) {
            warn!("failed removing local addr: {err:#}");
        }
    }
    Some(announced)
}

// Bound pending Initial sends without spawning a task per datagram.
const BOOTSTRAP_SEND_SLOTS: usize = 16;

// A custom alias can allocate an entire TCP circuit for a single Initial.
// Rotate large alias sets across flights instead of exhausting the endpoint's
// circuits on one mapped contact. Selected paths and explicit dials bypass it.
const CUSTOM_ALIASES_PER_FLIGHT: usize = 16;

struct BootstrapSend {
    sender: Box<TransportsSender>,
    transmit: OwnedTransmit,
    flight: usize,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
    deadline: Pin<Box<time::Sleep>>,
    // Identities only: the existing item still owns the single encoded payload.
    pending_paths: Vec<transports::PathBinding>,
}

impl Drop for BootstrapSend {
    fn drop(&mut self) {
        for path in &self.pending_paths {
            self.sender.cancel_pending(&path.address);
        }
    }
}

fn poll_bootstrap_sends(
    pending: &mut VecDeque<BootstrapSend>,
    paths: &[(transports::PathBinding, bool)],
    cx: &mut std::task::Context<'_>,
) -> std::task::Poll<()> {
    let mut index = 0;
    while index < pending.len() {
        let work = &mut pending[index];
        if work.cancelled.as_mut().poll(cx).is_ready() || work.deadline.as_mut().poll(cx).is_ready()
        {
            pending.remove(index);
            return std::task::Poll::Ready(());
        }
        let sender = &mut work.sender;
        work.pending_paths.retain(|pending| {
            if paths.iter().any(|(path, _)| path == pending) {
                true
            } else {
                sender.cancel_pending(&pending.address);
                false
            }
        });
        let transmit = transports::Transmit {
            ecn: work.transmit.ecn,
            contents: work.transmit.contents.as_ref(),
            segment_size: work.transmit.segment_size,
        };
        let mut sent = false;
        let mut waiting = false;
        let mut aliases = FxHashMap::<u64, (usize, usize)>::default();
        if paths.len() > CUSTOM_ALIASES_PER_FLIGHT {
            for (path, selected) in paths {
                if !selected && let transports::FourTuple::Custom { remote, .. } = &path.address {
                    aliases.entry(remote.id()).or_default().0 += 1;
                }
            }
        }
        for (path, selected) in paths {
            if !selected
                && let transports::FourTuple::Custom { remote, .. } = &path.address
                && let Some((count, index)) = aliases.get_mut(&remote.id())
            {
                let batch = *index / CUSTOM_ALIASES_PER_FLIGHT;
                *index += 1;
                if batch != work.flight % count.div_ceil(CUSTOM_ALIASES_PER_FLIGHT) {
                    continue;
                }
            }
            match Pin::new(&mut *work.sender).poll_send(cx, path, &transmit) {
                std::task::Poll::Pending => {
                    waiting = true;
                    if !work.pending_paths.contains(path) {
                        work.pending_paths.push(path.clone());
                    }
                }
                std::task::Poll::Ready(Ok(())) => {
                    work.pending_paths.retain(|pending| pending != path);
                    sent = true;
                    if *selected {
                        break;
                    }
                }
                std::task::Poll::Ready(Err(error)) => {
                    work.pending_paths.retain(|pending| pending != path);
                    debug!(%path, %error, "bootstrap carrier send failed");
                }
            }
        }
        // A first flight needs one actual carrier acceptance. Pending
        // alternatives cannot hold back that successful delivery or the actor.
        if sent || !waiting {
            pending.remove(index);
            return std::task::Poll::Ready(());
        }
        index += 1;
    }
    std::task::Poll::Pending
}

/// Messages to send to the [`RemoteStateActor`].
#[derive(derive_more::Debug)]
pub(crate) enum RemoteStateMessage {
    /// Sends a datagram to all known paths.
    ///
    /// Used to send QUIC Initial packets.  If there is no working direct path this will
    /// trigger holepunching.
    ///
    /// This is not acceptable to use on the normal send path, as it is an async send
    /// operation with a bunch more copying.  So it should only be used for sending QUIC
    /// Initial packets.
    #[debug("SendDatagram(..)")]
    SendDatagram(Box<TransportsSender>, OwnedTransmit, CancellationToken),
    /// Adds an active connection to this remote endpoint.
    ///
    /// The actor will downgrade the connection to a [`noq::WeakConnectionHandle`] as soon
    /// as it processes the message. It will keep hold of the weak handle until it closes,
    /// but only update to a strong [`noq::Connection`] for brief moments.
    ///
    /// The actor will actively manage paths on the connection and start holepunching as needed.
    #[debug("AddConnection({})", _0.stable_id())]
    AddConnection(noq::Connection, bool, oneshot::Sender<PathStateReceiver>),
    /// MioCube-specific admission and path-control operations.
    MioCube(MioCubeMessage),
    /// Asks if there is any possible path that could be used.
    ///
    /// This adds the provided transport addresses to the list of potential paths for this
    /// remote and starts Address Lookup if needed.
    ///
    /// Sends back `Ok` immediately if the provided address list is non-empy or we have are
    /// other known paths.  Otherwise sends back `Ok` once Address Lookup produces a result,
    /// or the Address Lookup error if Address Lookup fails or produces no results,
    #[debug("ResolveRemote(..)")]
    ResolveRemote(
        BTreeSet<TransportAddr>,
        oneshot::Sender<Result<(), AddressLookupFailed>>,
    ),
    /// Returns information about the remote.
    ///
    /// This currently only includes a list of all known transport addresses for the remote.
    RemoteInfo(oneshot::Sender<RemoteInfo>),
}

/// Information about a holepunch attempt.
///
/// Addresses are always stored in canonical form.
#[derive(Debug)]
struct HolepunchAttempt {
    when: Instant,
    /// The set of local addresses which could take part in holepunching.
    ///
    /// This does not mean every address here participated in the holepunching.  E.g. we
    /// could have tried only a sub-set of the addresses because a previous attempt already
    /// covered part of the range.
    ///
    /// We do not store this as a [`DirectAddr`] because this is checked for equality and we
    /// do not want to compare the sources of these addresses.
    local_candidates: BTreeSet<SocketAddr>,
    /// The set of remote addresses which could take part in holepunching.
    ///
    /// Like [`Self::local_candidates`] we may not have used them.
    remote_candidates: BTreeSet<SocketAddr>,
}

/// Newtype to track Connections.
///
/// The wrapped value is the [`noq::Connection::stable_id`] value, and is thus only valid
/// for active connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, derive_more::Display)]
#[display("{_0}")]
struct ConnId(usize);

/// A connection managed by the [`RemoteStateActor`].
///
/// - A handle to the connection.
/// - The paths we know about.
/// - Some stuff to make observers happy.
#[derive(Debug)]
struct ConnectionState {
    connection_id: usize,
    observation_generation: usize,
    mapped_addrs: super::MappedAddrs,
    /// Weak handle to the connection.
    handle: WeakConnectionHandle,
    /// Writer-side handle for the connection's path observation state.
    ///
    /// The matching [`PathStateReceiver`] is held by the [`Connection`].
    ///
    /// [`Connection`]: crate::endpoint::Connection
    path_state: PathStateSender,
    /// The open paths that exist on this connection.
    ///
    /// This might be lagging from the connection state inside noq itself as this can only
    /// be updated once we received the event from noq.
    ///
    /// IP paths *should* have the local IP address filled in by the time we receive the
    /// event. The noq established event is only emitted once at least one datagram is
    /// received from the peer on the path.
    paths: FxHashMap<PathId, transports::PathBinding>,
    /// A tentative path must survive routing cleanup while its caller validates it.
    candidate_leases: Mutex<FxHashMap<PathId, Weak<()>>>,
    suspect_paths: FxHashMap<PathId, SuspectPath>,
    remote_path_status: FxHashMap<PathId, (PathStatus, u64)>,
    remote_status_seq: u64,
    pending_stream_handoff: Option<PathId>,
    /// Whether this connection has ever had a direct path.
    ///
    /// Used for recording metrics.
    has_been_direct: bool,
    purpose: ConnectionPurpose,
    allowed_data_custom_ids: BTreeSet<u64>,
    custom_data_policy: bool,
    relay_resource_policy: Option<crate::endpoint::RelayResourcePolicy>,
    member_paths: Option<MemberPaths>,
    /// Exact grant sealed by a restricted hook; never a type-wide permission.
    retained_control_custom: Option<iroh_base::CustomAddr>,
    retired_custom: Arc<RetiredCustomPaths>,
    #[cfg(feature = "miocube-test-hooks")]
    retirement_work: Arc<RetirementFilterWork>,
    #[cfg(not(wasm_browser))]
    udp_sockets: Vec<ConnectionSocket>,
}

impl ConnectionState {
    /// Tracks an open path for the connection.
    fn add_open_path(
        &mut self,
        network_path: transports::PathBinding,
        path_id: PathId,
        metrics: &Arc<SocketMetrics>,
    ) {
        #[cfg(not(wasm_browser))]
        if let Some(id) = network_path
            .local_socket
            .map(transports::LocalSocketId::from_noq)
            && let Some(socket) = self.udp_sockets.iter().find(|socket| socket.id == id)
        {
            socket.mark_path_used();
        }
        match &network_path.address {
            transports::FourTuple::Ip { .. } => metrics.paths_direct.inc(),
            transports::FourTuple::Relay { .. } => metrics.paths_relay.inc(),
            transports::FourTuple::Custom { .. } => metrics.paths_custom.inc(),
        };
        if !self.has_been_direct && network_path.is_ip() {
            self.has_been_direct = true;
            metrics.num_conns_direct.inc();
        }

        self.paths.insert(path_id, network_path.clone());
        if let Some(conn) = self.handle.upgrade()
            && let Some(path) = conn.path(path_id)
        {
            let handle = path.weak_handle();
            self.path_state.record_opened(handle, network_path);
        }
    }

    /// Removes a path from this connection.
    fn remove_path(
        &mut self,
        path_id: &PathId,
        conn: &noq::Connection,
    ) -> Option<transports::PathBinding> {
        let addr = self.paths.remove(path_id)?;
        self.suspect_paths.remove(path_id);
        self.remote_path_status.remove(path_id);
        if let Some(member) = &mut self.member_paths {
            member.new_path_probes.remove(path_id);
            member.network_changed_at.remove(path_id);
            if member
                .direct_primary_stable_since
                .is_some_and(|(id, _)| id == *path_id)
            {
                member.direct_primary_stable_since = None;
            }
        }
        self.path_state.record_abandoned(*path_id, conn);
        Some(addr)
    }
}

/// State of the endpoint relevant for path selection.
///
/// Constructed by the endpoint and passed to [`PathSelector::select`].  Borrows from
/// the endpoint's internal data.
#[derive(Debug)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub struct PathSelectionContext<'a> {
    current: Option<&'a transports::PathBinding>,
    source: PathsSource<'a>,
    health_window: Option<(Instant, Duration)>,
    interfaces: Option<&'a netwatch::interfaces::State>,
    local_reflexive_ips: Option<&'a BTreeSet<IpAddr>>,
}

/// Either a reference to live connection state, or a synthesized list of paths
/// (for unit-testing selectors).
#[derive(Debug)]
enum PathsSource<'a> {
    Live(&'a FxHashMap<ConnId, ConnectionState>),
    Connection(&'a ConnectionState),
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    Test {
        current: Option<&'a transports::FourTuple>,
        paths: Vec<PathSelectionData<'a>>,
    },
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionContext<'a> {
    fn new(
        current: Option<&'a transports::PathBinding>,
        connections: &'a FxHashMap<ConnId, ConnectionState>,
        interfaces: Option<&'a netwatch::interfaces::State>,
    ) -> Self {
        Self {
            current,
            source: PathsSource::Live(connections),
            health_window: None,
            interfaces,
            local_reflexive_ips: None,
        }
    }

    /// Constructs a context with synthetic path data for testing.
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(crate) fn for_test(
        current: Option<&'a transports::FourTuple>,
        paths: Vec<PathSelectionData<'a>>,
    ) -> Self {
        Self {
            current: None,
            source: PathsSource::Test { current, paths },
            health_window: None,
            interfaces: None,
            local_reflexive_ips: None,
        }
    }

    /// The path currently considered the preferred path to the remote endpoint, if any.
    pub fn current(&self) -> Option<&transports::FourTuple> {
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let PathsSource::Test { current, .. } = &self.source {
            return *current;
        }
        self.current.map(|path| &path.address)
    }
}

pub(super) fn fresh_ack_window(interval: Duration, probe_timeout: Duration) -> Duration {
    // Re-evaluation in standby skips a tick whenever the last probe is still
    // inside `sampling_window(interval, false)`. The next tick fires one full
    // `interval` later and evaluates paths immediately after queueing a new
    // ping, so an idle healthy path's previous ACK can legitimately be up to
    // `sampling_window + interval` old plus RTT/timer jitter.
    let idle_phase = miocube_ext::sampling_window(interval, false)
        .saturating_add(interval)
        .saturating_add(interval / 2);
    idle_phase.max(2 * interval.max(probe_timeout))
}

fn has_fresh_ack(stats: &PathStats, now: Instant, interval: Duration) -> bool {
    stats.acknowledgment.is_some_and(|ack| {
        now.saturating_duration_since(ack.received_at.into())
            <= fresh_ack_window(interval, stats.probe_timeout)
    })
}

/// Data the selector sees about one candidate path.
//
// In production this borrows from a live connection and looks up stats from noq on
// demand. Test builds can also wrap synthesized stats so selectors
// can be unit-tested without standing up real connections.
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
#[derive(derive_more::Debug, Clone)]
pub struct PathSelectionData<'a> {
    network_path: &'a transports::FourTuple,
    local_socket: Option<noq::LocalSocketId>,
    #[debug(skip)]
    source: StatsSource,
    suspect: bool,
    remote_status: Option<(PathStatus, u64)>,
}

#[derive(Clone)]
enum StatsSource {
    Live {
        path_id: PathId,
        conn: noq::Connection,
    },
    /// Boxed so `PathStats` doesn't inflate the enum in production, where
    /// only the `Live` variant is ever constructed.
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    Test(Option<Box<PathStats>>),
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionData<'a> {
    fn live(
        network_path: &'a transports::PathBinding,
        path_id: PathId,
        conn: noq::Connection,
        suspect: bool,
        remote_status: Option<(PathStatus, u64)>,
    ) -> Self {
        Self {
            network_path: &network_path.address,
            local_socket: network_path.local_socket,
            source: StatsSource::Live { path_id, conn },
            suspect,
            remote_status,
        }
    }

    /// Constructs a [`PathSelectionData`] with synthetic stats for testing.
    ///
    /// `PathStats` is `#[non_exhaustive]` so callers build it via
    /// `let mut s = PathStats::default(); s.rtt = ...;`.
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(crate) fn for_test(
        network_path: &'a transports::FourTuple,
        stats: Option<PathStats>,
    ) -> Self {
        Self {
            network_path,
            local_socket: None,
            source: StatsSource::Test(stats.map(Box::new)),
            suspect: false,
            remote_status: None,
        }
    }

    /// The network path of the candidate path.
    pub fn network_path(&self) -> &transports::FourTuple {
        self.network_path
    }

    /// Returns path statistics if available.
    pub fn stats(&self) -> Option<PathStats> {
        match &self.source {
            StatsSource::Live { path_id, conn } => conn.path_stats(*path_id),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            StatsSource::Test(stats) => stats.as_deref().copied(),
        }
    }
}

/// Trait to configure path selection.
///
/// Most users do not need to provide their own selector.
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub trait PathSelector: Send + Sync + std::fmt::Debug + 'static {
    /// Optional bounded reevaluation of live path quality. The actor clamps
    /// this to 250 milliseconds through 30 seconds and skips catch-up bursts.
    /// None preserves selection only on path lifecycle events.
    fn reevaluation_interval(&self) -> Option<Duration> {
        None
    }

    /// Pick the selected path to carry application data among the currently
    /// open network paths to the remote endpoint.
    ///
    /// Build the result by starting from [`PathSelection::none`] and calling
    /// [`PathSelection::set`] for the path the selector wants active.
    ///
    /// Returning an empty [`PathSelection`] keeps the current selection unchanged.
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection;
}

/// Explicit policy for one original connection's qualified paths.
///
/// Register with [`crate::endpoint::Builder::connection_path_selector`]. Unlike
/// [`PathSelector`], this callback never receives the peer aggregate. Returning
/// no selection preserves the connection's current qualified path. Retained
/// selections are checked again against current ownership and live paths.
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub trait ConnectionPathSelector: Send + Sync + std::fmt::Debug + 'static {
    /// Optional reevaluation, bounded by the actor to 250ms through 30s.
    fn reevaluation_interval(&self) -> Option<Duration> {
        None
    }

    /// Release selector history keyed by the first component of
    /// QualifiedRound::identity. Never a reusable connection pointer.
    fn connection_closed(&self, _observation_generation: usize) {}

    /// Enable connection-local ACK freshness, suspect detection and stream failover.
    fn uses_path_health(&self) -> bool {
        false
    }

    /// Pick a path using [`PathSelection::none`] and [`PathSelection::set`].
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection;
}

/// The set of paths a [`PathSelector`] has chosen.
///
/// Today this holds at most one path.  Build via [`PathSelection::none`] +
/// [`PathSelection::set`].
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub struct PathSelection {
    selection: Option<transports::PathBinding>,
    original: Option<(usize, PathId)>,
    pub(crate) stream_paths: Vec<(usize, PathId)>,
    pub(crate) priority_upgrade: bool,
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl PathSelection {
    /// An empty selection.
    pub fn none() -> Self {
        Self {
            selection: None,
            original: None,
            stream_paths: Vec::new(),
            priority_upgrade: false,
        }
    }

    /// Marks this selection as an explicit policy priority upgrade (such as a
    /// strictly higher-ranked `policy.data_relays` relay) that should bypass
    /// lateral RTT-jitter hold-down.
    pub fn with_priority_upgrade(mut self, priority_upgrade: bool) -> Self {
        self.priority_upgrade = priority_upgrade;
        self
    }

    /// Sets the path as the selected path.
    ///
    /// This discards any previously selected path and sets this one as a single selected
    /// path.
    pub fn set(&mut self, path: &PathSelectionData<'_>) {
        if self.selection.is_some() {
            tracing::warn!(
                path = %path.network_path(),
                "PathSelection already contains a path; ignoring additional path"
            );
            return;
        }
        self.selection = Some(transports::PathBinding::new(
            path.network_path.clone(),
            path.local_socket,
        ));
        if let StatsSource::Live { path_id, conn } = &path.source {
            self.original = Some((conn.stable_id(), *path_id));
        }
    }

    /// The selected path: the one data should be sent on. This is not public so
    /// we can later allow for selecting multiple paths without changing the
    /// public API of `PathSelection`.
    ///
    /// Returns `None` when nothing has been selected.
    pub(crate) fn selected(&self) -> Option<&transports::PathBinding> {
        self.selection.as_ref()
    }
}

/// Future that resolves to the `conn_id` once a connection is closed.
///
/// This uses [`noq::Connection::on_closed`], which does not keep the connection alive
/// while awaiting the future.
struct OnClosed {
    conn_id: ConnId,
    inner: noq::OnClosed,
}

impl OnClosed {
    fn new(conn: &noq::Connection) -> Self {
        Self {
            conn_id: ConnId(conn.stable_id()),
            inner: conn.on_closed(),
        }
    }
}

impl Future for OnClosed {
    type Output = (ConnId, Closed);

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let closed = std::task::ready!(Pin::new(&mut self.inner).poll(cx));
        Poll::Ready((self.conn_id, closed))
    }
}

/// Converts an iterator of [`TransportAddr'] into an iterator of [`transports::Addr`].
fn to_transports_addr(
    endpoint_id: EndpointId,
    addrs: impl IntoIterator<Item = TransportAddr>,
) -> impl Iterator<Item = transports::Addr> {
    addrs.into_iter().filter_map(move |addr| match addr {
        TransportAddr::Relay(relay_url) => Some(transports::Addr::from((relay_url, endpoint_id))),
        TransportAddr::Ip(sockaddr) => Some(transports::Addr::from(sockaddr)),
        TransportAddr::Custom(custom_addr) => Some(transports::Addr::from(custom_addr)),
        _ => {
            warn!(?addr, "Unsupported TransportAddr");
            None
        }
    })
}

/// Returns the next item if `maybe_stream` is `Some`, or `None` otherwise.
async fn maybe_next<S: Stream + Unpin>(maybe_stream: Option<&mut S>) -> Option<Option<S::Item>> {
    match maybe_stream {
        None => None,
        Some(s) => Some(s.next().await),
    }
}

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
#[doc(hidden)]
pub fn verify_new_ip_path_probe_budget_covers_baseline_upgrade_delay() {
    // Default 1s reevaluation interval and fast LAN PTO must still protect newly-opened
    // IP paths for at least 6s (5s BASELINE_UPGRADE_UP_DELAY + 1s).
    let ip_budget = new_path_probe_budget(
        true,
        MEMBER_REEVALUATION_INTERVAL,
        Duration::from_millis(200),
    );
    assert!(
        ip_budget >= Duration::from_secs(6),
        "IP path probe protection must cover 5s baseline upgrade window, got {ip_budget:?}"
    );

    // Larger PTO/interval still scales above the 6s floor.
    let slow_ip_budget =
        new_path_probe_budget(true, Duration::from_secs(5), Duration::from_millis(200));
    assert_eq!(slow_ip_budget, Duration::from_secs(10));

    // Non-IP carriers (relay/custom) retain the tighter 2x interval budget.
    let non_ip_budget = new_path_probe_budget(
        false,
        MEMBER_REEVALUATION_INTERVAL,
        Duration::from_millis(200),
    );
    assert_eq!(non_ip_budget, Duration::from_secs(2));
}

#[cfg(test)]
mod tests {
    #[cfg(not(wasm_browser))]
    #[tokio::test]
    async fn blocked_relay_does_not_delay_direct_initial() {
        use super::*;
        use futures_util::StreamExt;

        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut sender, mut relay_receiver) = TransportsSender::with_bounded_relay(
            1,
            [transports::IpConfig::V4 {
                ip_net: "127.0.0.1/8".parse().unwrap(),
                port: 0,
                is_required: true,
                is_default: true,
            }]
            .into_iter(),
        );
        let relay = transports::PathBinding::from(transports::FourTuple::Relay {
            url: "https://relay.example.invalid".parse().unwrap(),
            endpoint_id: iroh_base::SecretKey::from_bytes(&[1; 32]).public(),
        });
        let transmit = OwnedTransmit {
            ecn: None,
            contents: bytes::Bytes::from_static(b"initial"),
            segment_size: None,
        };
        let packet = transports::Transmit {
            ecn: transmit.ecn,
            contents: b"initial",
            segment_size: transmit.segment_size,
        };
        let mut inspector = sender.clone();
        std::future::poll_fn(|cx| Pin::new(&mut inspector).poll_send(cx, &relay, &packet))
            .await
            .unwrap();
        relay_receiver.next().await.unwrap();
        std::future::poll_fn(|cx| Pin::new(&mut sender).poll_send(cx, &relay, &packet))
            .await
            .unwrap();
        let cancellation = CancellationToken::new();
        let mut pending = VecDeque::from([BootstrapSend {
            sender: Box::new(sender),
            transmit,
            flight: 0,
            cancelled: Box::pin(cancellation.cancelled_owned()),
            deadline: Box::pin(time::sleep(DATAGRAM_SEND_TIMEOUT)),
            pending_paths: Vec::new(),
        }]);
        let paths = vec![
            (relay.clone(), false),
            (
                transports::PathBinding::from_remote(transports::Addr::Ip(
                    receiver.local_addr().unwrap(),
                )),
                false,
            ),
        ];
        time::timeout(
            Duration::from_secs(1),
            std::future::poll_fn(|cx| poll_bootstrap_sends(&mut pending, &paths, cx)),
        )
        .await
        .expect("direct Initial blocked behind full relay queue");
        let mut buf = [0; 64];
        let len = time::timeout(Duration::from_secs(1), receiver.recv(&mut buf))
            .await
            .expect("direct Initial did not arrive")
            .unwrap();
        assert_eq!(&buf[..len], b"initial");
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            Pin::new(&mut inspector)
                .poll_send(&mut cx, &relay, &packet)
                .is_pending(),
            "relay queue was unexpectedly drained"
        );
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn new_ip_path_probe_budget_covers_baseline_upgrade_delay() {
        super::verify_new_ip_path_probe_budget_covers_baseline_upgrade_delay();
    }
}

//! Validate new carriers on the already admitted QUIC connection.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io,
    sync::{Arc, Mutex, MutexGuard},
};

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use iroh_base::CustomAddr;
use tokio::{
    sync::{Notify, mpsc, watch},
    time::{self, Duration},
};

use super::{
    Connection, ControlExchange, ControlHandle, ControlMessageFormat, RecvStream, RelayResourceUse,
    StreamKind, TransportAddr,
};
use crate::{
    endpoint::{Endpoint, ObservationValidity, PathProbe},
    socket::remote_map::PATH_IDENTIFIERS_RETRY_INTERVAL,
};

const PREFACE: &[u8] = b"iroh/member-direct/2\0";
const MAX_CANDIDATES: usize = 4;
const MAX_PENDING_CANDIDATES: usize = 32;
const MAX_ADDRESS_HISTORY: usize = 128;
const MAX_VERIFIED_DIRECT_HINTS: usize = 16;
const MAX_DIRECT_ADDRESS: usize = 32;
const MAX_OFFER_ADDRESS: usize = 64;
const EXCHANGE_LIMIT: Duration = Duration::from_secs(6);
const VALIDATION_LIMIT: Duration = Duration::from_secs(6);
/// Deferral has not started an observation and should not consume its cooldown.
const TRAVERSAL_DEFERRED_RETRY_INTERVAL: Duration = Duration::from_millis(333);
const TRAVERSAL_STATUS: ControlMessageFormat = ControlMessageFormat::Fixed { length: 1 };
enum PeerOffer {
    Candidate(ObservationValidity, TransportAddr),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateResult {
    Verified,
    Failed,
    RelayUnavailable(time::Instant),
}

struct RelayRetry {
    deadline: time::Instant,
    retry_at: time::Instant,
    failures: u32,
}

enum CandidateCompletion {
    Address {
        address: TransportAddr,
        result: CandidateResult,
    },
    Traversal(io::Result<()>),
}

// A separate-contact TCP repair must take over the physical observation from
// ordinary traversal. A suspect data path alone is not such a takeover: the
// original control stream may still be making progress.
#[derive(Debug, Default)]
struct TraversalPriority {
    repairs: watch::Sender<usize>,
    traversals: tokio::sync::RwLock<()>,
}

struct RepairGuard<'a>(&'a watch::Sender<usize>);

impl Drop for RepairGuard<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl TraversalPriority {
    fn begin_repair(&self) -> RepairGuard<'_> {
        self.repairs.send_modify(|count| *count += 1);
        RepairGuard(&self.repairs)
    }

    async fn wait_for_repair(&self) {
        let mut repairs = self.repairs.subscribe();
        let _ = repairs.wait_for(|count| *count != 0).await;
    }
}

#[derive(Debug, Default)]
struct AddressHistory(VecDeque<TransportAddr>);

impl AddressHistory {
    fn insert(&mut self, address: TransportAddr) -> bool {
        if self.0.contains(&address) {
            return false;
        }
        if self.0.len() == MAX_ADDRESS_HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(address);
        true
    }

    fn remove(&mut self, address: &TransportAddr) {
        self.0.retain(|known| known != address);
    }
}

#[derive(Debug, Default)]
struct PendingCandidates {
    queue: VecDeque<TransportAddr>,
    learned: AddressHistory,
}

impl PendingCandidates {
    fn push(&mut self, address: TransportAddr) -> bool {
        if !self.learned.insert(address.clone()) {
            return false;
        }
        if self.queue.len() == MAX_PENDING_CANDIDATES
            && let Some(old) = self.queue.pop_front()
        {
            // Eviction is not a validation attempt. A later update can retry it.
            self.learned.remove(&old);
        }
        self.queue.push_back(address);
        true
    }
}

#[cfg(feature = "miocube-test-hooks")]
#[derive(Debug)]
struct ValidationHold {
    entered: tokio::sync::oneshot::Sender<super::PathId>,
    resume: tokio::sync::oneshot::Receiver<()>,
    retained: tokio::sync::oneshot::Sender<()>,
}

#[cfg(feature = "miocube-test-hooks")]
impl super::MemberConnection {
    /// Pause a single real candidate after starting its fresh probe. Cancellation
    /// drops the receipt; a replacement attempt cannot satisfy this hold.
    #[doc(hidden)]
    pub fn test_hold_validation(
        &self,
        remote: TransportAddr,
    ) -> (
        tokio::sync::oneshot::Receiver<super::PathId>,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        use tokio::sync::oneshot;
        let (entered, reached) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let (retained, receipt) = oneshot::channel();
        let paths = self.0.path_candidates.as_ref().expect("member candidates");
        let previous = paths.holds.lock().expect("validation holds").insert(
            remote,
            ValidationHold {
                entered,
                resume,
                retained,
            },
        );
        assert!(previous.is_none());
        (reached, release, receipt)
    }

    /// Observe the socket actor's processing of a real interface notification.
    #[doc(hidden)]
    pub fn test_family_generation(&self, ipv6: bool) -> ObservationValidity {
        self.0
            .path_candidates
            .as_ref()
            .expect("member candidates")
            .endpoint
            .inner
            .family_network_generation(ipv6)
    }
}

#[derive(Debug)]
pub(in crate::endpoint) struct PathCandidates {
    endpoint: Endpoint,
    direct: Option<u64>,
    member_relay: Option<u64>,
    native_relay: bool,
    dialer: bool,
    pending: Mutex<(ObservationValidity, PendingCandidates)>,
    pending_changed: Notify,
    traversal: Option<(Duration, Duration)>,
    activity: Arc<super::Activity>,
    last_traversal: Mutex<[Option<(ObservationValidity, time::Instant)>; 2]>,
    healthy_direct: watch::Receiver<bool>,
    traversal_priority: TraversalPriority,
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) delay_ready: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(feature = "miocube-test-hooks")]
    holds: Mutex<HashMap<TransportAddr, ValidationHold>>,
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) relay_failures: std::sync::atomic::AtomicUsize,
}

impl PathCandidates {
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn tcp_held(&self, peer: super::EndpointId, ipv6: bool) -> bool {
        self.endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_fusion())
            .is_some_and(|fusion| fusion.building.physical.tcp_held(peer, ipv6))
    }

    pub(super) fn supports_traversal(&self) -> bool {
        self.traversal.is_some()
    }

    pub(super) fn learn(&self, address: &TransportAddr) {
        if !self.permits(address) {
            return;
        }
        if self.dialer {
            self.enqueue(address.clone());
        } else if let TransportAddr::Custom(remote) = address
            && self.member_relay == Some(remote.id())
        {
            // The peer already owns `remote`. Deduplicate by the current
            // local registration to be announced, which may rotate while
            // the peer keeps the same contact address.
            for local in self.local_member_routes(remote) {
                self.enqueue(TransportAddr::Custom(local));
            }
        }
    }

    fn enqueue(&self, address: TransportAddr) {
        let added = self.pending_for_current_generation().1.push(address);
        if added {
            self.pending_changed.notify_one();
        }
    }

    fn refresh_generation(&self) -> ObservationValidity {
        self.pending_for_current_generation().0.clone()
    }

    fn pending_for_current_generation(
        &self,
    ) -> MutexGuard<'_, (ObservationValidity, PendingCandidates)> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.endpoint.udp_network_generation();
        if pending.0 != current {
            *pending = (current, PendingCandidates::default());
        }
        pending
    }

    async fn next_local(&self, generation: &ObservationValidity) -> PeerOffer {
        loop {
            let changed = self.pending_changed.notified();
            {
                let mut pending = self.pending_for_current_generation();
                if &pending.0 == generation
                    && let Some(address) = pending.1.queue.pop_front()
                {
                    return PeerOffer::Candidate(generation.clone(), address);
                }
            }
            changed.await;
        }
    }

    fn permits(&self, address: &TransportAddr) -> bool {
        let config = &self.endpoint.inner.static_config;
        let policy = config.admission.as_ref().expect("member policy");
        match address {
            TransportAddr::Custom(custom) if Some(custom.id()) == self.direct => {
                config.relay_resource_policy.allows_custom(custom)
                    && policy
                        .member_direct()
                        .is_some_and(|paths| paths.permits_candidate(custom))
            }
            TransportAddr::Custom(custom) => {
                Some(custom.id()) == self.member_relay
                    && policy.permits_member_data_path(address)
                    && config.relay_resource_policy.allows_custom(custom)
                    && self.endpoint.inner.has_custom_bootstrap(custom)
            }
            TransportAddr::Relay(url) => {
                self.native_relay
                    && policy.permits_member_data_path(address)
                    && config
                        .relay_resource_policy
                        .allows(url, RelayResourceUse::DataRelay)
            }
            _ => false,
        }
    }

    fn order_direct_candidates(&self, addrs: &mut [CustomAddr]) {
        let Some(direct_id) = self.direct else {
            return;
        };
        let Some(paths) = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_direct())
        else {
            return;
        };
        #[cfg(not(wasm_browser))]
        let interfaces = {
            use n0_watcher::Watcher;
            Some(self.endpoint.inner.interface_state().get())
        };
        #[cfg(wasm_browser)]
        let interfaces: Option<netwatch::interfaces::State> = None;
        addrs.sort_by_cached_key(|addr| {
            if addr.id() != direct_id {
                return (1u8, None);
            }
            let key = paths
                .candidate_socket_addr(addr)
                .map(|sock| netwatch::interfaces::candidate_priority_key(sock, interfaces.as_ref(), None));
            (0u8, key)
        });
    }

    fn local_addresses(&self, carrier: Option<u64>) -> impl Iterator<Item = CustomAddr> {
        self.endpoint
            .inner
            .local_addr()
            .into_iter()
            .filter_map(move |address| {
                let TransportAddr::Custom(address) = address.into() else {
                    return None;
                };
                (carrier == Some(address.id())).then_some(address)
            })
    }

    fn local_member_routes(&self, remote: &CustomAddr) -> impl Iterator<Item = CustomAddr> {
        let policy = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .expect("member policy");
        self.local_addresses(self.member_relay).filter(|local| {
            policy.shares_member_relay(local, remote)
                && self.permits(&TransportAddr::Custom(local.clone()))
        })
    }

    pub(super) fn has_qualified_direct(&self) -> bool {
        *self.healthy_direct.borrow()
    }

    pub(super) fn is_direct(&self, address: &TransportAddr) -> bool {
        address.is_ip()
            || matches!(address, TransportAddr::Custom(address) if self.direct == Some(address.id()))
    }

    fn classify_direct_hint_scope(
        &self,
        hint: &TransportAddr,
        interfaces: Option<&netwatch::interfaces::State>,
    ) -> Option<netwatch::AddressScope> {
        let remote_ip = match hint {
            TransportAddr::Ip(addr) => addr.ip(),
            TransportAddr::Custom(custom) if self.direct == Some(custom.id()) => self
                .endpoint
                .inner
                .static_config
                .admission
                .as_ref()
                .and_then(|policy| policy.member_direct())
                .and_then(|paths| paths.candidate_socket_addr(custom))?
                .ip(),
            _ => return None,
        };
        classify_scope_with_interfaces(None, remote_ip, interfaces)
    }

    async fn initiate(&self, connection: &Connection) -> io::Result<()> {
        let policy = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .expect("member policy");
        let mut families = policy
            .member_direct()
            .ok_or(io::ErrorKind::Unsupported)?
            .bindings()
            .into_iter()
            .map(|binding| binding.is_ipv6())
            .collect::<BTreeSet<_>>();
        if families.is_empty() {
            families.insert(false);
        }
        let mut attempts = families
            .into_iter()
            .map(|ipv6| self.run_traversal(connection, None, ipv6))
            .collect::<FuturesUnordered<_>>();
        let mut error = io::ErrorKind::Unsupported.into();
        while let Some(result) = attempts.next().await {
            match result {
                Ok(()) => return Ok(()),
                Err(failed) => error = failed,
            }
        }
        Err(error)
    }

    pub(super) async fn respond(
        &self,
        connection: &Connection,
        exchange: ControlExchange,
        ipv6: bool,
    ) {
        if !self.dialer {
            #[cfg(feature = "miocube-test-hooks")]
            {
                let delay = self.delay_ready.lock().expect("TCP ready fixture").take();
                if let Some((entered, release)) = delay {
                    let _ = entered.send(());
                    let _ = release.await;
                }
            }
            let _ = self.run_traversal(connection, Some(exchange), ipv6).await;
        }
    }

    async fn physical_tcp(
        &self,
        connection: &Connection,
        wait: bool,
        deadline: time::Instant,
        ipv6: bool,
    ) -> io::Result<Option<super::physical::MemberPunching>> {
        let policy = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .expect("member policy");
        let direct = policy.member_direct().ok_or(io::ErrorKind::Unsupported)?;
        let bindings = direct.bindings();
        let Some(configured) = bindings
            .iter()
            .copied()
            .find(|binding| binding.is_ipv6() == ipv6)
        else {
            return Ok(bindings
                .is_empty()
                .then(super::physical::MemberPunching::untracked));
        };
        let observers = direct.observers();
        if observers.is_empty() {
            return Ok(Some(super::physical::MemberPunching::untracked()));
        }
        let family = if ipv6 {
            iroh_relay::ObservationFamily::Ipv6
        } else {
            iroh_relay::ObservationFamily::Ipv4
        };
        let (binding, destination) = super::physical::observer_binding(
            &self.endpoint.inner,
            family,
            observers.into_iter().map(|url| (url, 3478)),
            Some(configured),
            deadline,
        )
        .await?;
        let scope = self.endpoint.inner.punching_scope(binding, true)?;
        let validity = self
            .endpoint
            .binding_route_generation(binding, destination)?;
        let pool = &policy
            .member_fusion()
            .expect("member fusion")
            .building
            .physical;
        if wait {
            let permit = tokio::select! { biased;
                _ = self.endpoint.inner.wait_for_binding_loss(&validity) => return Err(io::ErrorKind::Interrupted.into()),
                result = time::timeout_at(deadline, pool.acquire(scope, connection.remote_id())) =>
                    result.map_err(|_| io::ErrorKind::TimedOut)?,
            };
            Ok(Some(permit.with_binding(binding, validity)))
        } else {
            Ok(pool
                .try_acquire(scope, connection.remote_id())
                .map(|permit| permit.with_binding(binding, validity)))
        }
    }

    async fn run_traversal(
        &self,
        connection: &Connection,
        incoming: Option<ControlExchange>,
        ipv6: bool,
    ) -> io::Result<()> {
        let (budget, interval) = self.traversal.ok_or(io::ErrorKind::Unsupported)?;
        let deadline = time::Instant::now() + budget;
        let generation = self.endpoint.inner.family_network_generation(ipv6);
        let work = async {
            let _traversal = self.traversal_priority.traversals.read().await;
            // Physical serialization and pacing happen before the member position.
            // Outgoing work waits for the existing node owner before opening
            // a stream. An incoming attempt never waits while its peer holds
            // that peer's slot, so crossed work cannot deadlock.
            // Yield to another member's foreground work only before acquiring the
            // physical reservation and committing `TRAVERSAL_STATUS=[1]` with the peer.
            let physical = {
                let yield_standby = self.activity.wait_for_foreground_elsewhere();
                let acquire = self.physical_tcp(connection, incoming.is_none(), deadline, ipv6);
                tokio::select! { biased;
                    _ = yield_standby => {
                        if let Some(exchange) = incoming {
                            let _ = exchange.send_message(TRAVERSAL_STATUS, &[0]).await;
                            let _ = exchange.finish_send().await;
                        }
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    result = acquire => result?,
                }
            };
            let (physical, exchange, _position) = time::timeout_at(deadline, async {
                let paced = self.last_traversal.lock().expect("direct traversal")
                    [usize::from(ipv6)]
                .as_ref()
                .is_some_and(|(scope, started)| {
                    scope.is_current() && started.elapsed() < interval
                });
                if physical.is_none() || paced {
                    if let Some(exchange) = incoming {
                        exchange.send_message(TRAVERSAL_STATUS, &[0]).await?;
                        exchange.finish_send().await?;
                    }
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                let physical = physical.expect("physical TCP reservation");
                let ready = async {
                    if let Some(exchange) = incoming {
                        exchange.send_message(TRAVERSAL_STATUS, &[1]).await?;
                        Ok(exchange)
                    } else {
                        let (mut send, recv) =
                            connection.open_bi().await.map_err(io::Error::other)?;
                        let kind = if ipv6 {
                            StreamKind::DirectTraversalIpv6
                        } else {
                            StreamKind::DirectTraversal
                        };
                        send.write_all(&[kind as u8])
                            .await
                            .map_err(io::Error::other)?;
                        let exchange = ControlExchange::from_streams(send, recv);
                        match exchange.recv_message(TRAVERSAL_STATUS).await?.as_slice() {
                            [1] => Ok(exchange),
                            [0] => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                            _ => Err(io::ErrorKind::InvalidData.into()),
                        }
                    }
                };
                let exchange = tokio::select! { biased;
                    _ = physical.binding_lost_while_held(&self.endpoint) => return Err(io::Error::from(io::ErrorKind::Interrupted)),
                    result = ready => result?,
                };
                let fusion = self
                    .endpoint
                    .inner
                    .static_config
                    .admission
                    .as_ref()
                    .and_then(|policy| policy.member_fusion())
                    .expect("member fusion");
                let position = fusion
                    .building
                    .try_acquire(connection.remote_id())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
                Ok::<_, io::Error>((physical, exchange, position))
            })
            .await??;
            time::timeout_at(deadline, async {
                let started = time::Instant::now();
                let result = self.traverse(connection, exchange, physical).await;
                if !result
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                {
                    self.last_traversal.lock().expect("direct traversal")[usize::from(ipv6)] =
                        Some((generation.clone(), started));
                }
                result.map(|_| ())
            })
            .await?
        };
        tokio::select! { biased;
            _ = self.traversal_priority.wait_for_repair() => Err(io::ErrorKind::WouldBlock.into()),
            result = work => result,
        }
    }

    pub(super) async fn repair(
        &self,
        connection: &Connection,
        exchange: ControlExchange,
        deadline: time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> io::Result<(TransportAddr, u64)> {
        let (budget, _) = self.traversal.ok_or(io::ErrorKind::Unsupported)?;
        let deadline = deadline.min(time::Instant::now() + budget);
        let work = async {
            let _repair = self.traversal_priority.begin_repair();
            // Wait until the cancelled ordinary round has released its socket.
            let _exclusive = self.traversal_priority.traversals.write().await;
            let physical = self
                .physical_tcp(
                    connection,
                    true,
                    deadline,
                    self.endpoint
                        .inner
                        .static_config
                        .admission
                        .as_ref()
                        .and_then(|policy| policy.member_direct())
                        .and_then(|paths| paths.binding())
                        .is_some_and(|binding| binding.is_ipv6()),
                )
                .await?
                .ok_or(io::ErrorKind::WouldBlock)?;
            let fusion = self
                .endpoint
                .inner
                .static_config
                .admission
                .as_ref()
                .and_then(|policy| policy.member_fusion())
                .expect("member fusion");
            let _position = fusion
                .building
                .try_acquire(connection.remote_id())
                .ok_or(io::ErrorKind::WouldBlock)?;
            self.traverse(connection, exchange, physical).await
        };
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            _ = connection.closed() => Err(io::ErrorKind::NotConnected.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = work => result,
        }
    }

    async fn traverse(
        &self,
        connection: &Connection,
        exchange: ControlExchange,
        physical: super::physical::MemberPunching,
    ) -> io::Result<(TransportAddr, u64)> {
        let peer = exchange.send_control().await?;
        let control = ControlHandle::narrow(&self.endpoint, connection);
        let policy = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .expect("member policy");
        let reservation = physical.clone();
        let qualify = async {
            let prepared = policy
                .member_direct()
                .ok_or(io::ErrorKind::Unsupported)?
                .prepare(&control, &exchange, physical)
                .await?;
            verify_direct(&control, prepared).await
        };
        let verified = tokio::select! { biased;
            _ = connection.closed() => return Err(io::ErrorKind::NotConnected.into()),
            _ = reservation.binding_lost_while_held(&self.endpoint) => return Err(io::ErrorKind::Interrupted.into()),
            _ = peer.stopped() => return Err(io::ErrorKind::Interrupted.into()),
            result = qualify => result?,
        };
        let watermark = verified.probe.watermark();
        verified
            .commit(&control, &exchange)
            .await
            .map(|remote| (remote, watermark))
    }
}

pub(super) struct VerifiedDirect {
    prepared: super::MemberDirectCandidate,
    remote: TransportAddr,
    generation: ObservationValidity,
    probe: PathProbe,
}

impl VerifiedDirect {
    fn check(&self, control: &ControlHandle) -> io::Result<()> {
        let config = &control.endpoint.inner.static_config;
        let policy = config.admission.as_ref().expect("member policy");
        if self.generation.is_current()
            && config
                .relay_resource_policy
                .allows_custom(&self.prepared.remote)
            && policy
                .member_direct()
                .is_some_and(|paths| paths.permits_candidate(&self.prepared.remote))
        {
            Ok(())
        } else {
            Err(io::ErrorKind::Interrupted.into())
        }
    }

    pub(super) async fn commit(
        self,
        control: &ControlHandle,
        exchange: &ControlExchange,
    ) -> io::Result<TransportAddr> {
        const READY: ControlMessageFormat = ControlMessageFormat::Fixed { length: 1 };
        let remote = super::confirm_member_path(
            &[1],
            exchange.send_message(READY, &[1]),
            exchange.recv_message(READY),
            async {
                self.check(control)?;
                if !self.probe.is_acknowledged().map_err(io::Error::other)? {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                exchange.finish_send().await?;
                self.check(control)?;
                (self.prepared.retain)()?;
                Ok(self.remote)
            },
            #[cfg(feature = "miocube-test-hooks")]
            (control.commit_gate(), exchange),
        )
        .await?;
        eprintln!(
            "MEMBER_DIRECT_RETAINED stable_id={} path={:?} remote={:?}",
            control.stable_id(),
            control
                .paths()
                .iter()
                .find(|path| path.remote_addr() == &remote)
                .map(|path| path.id()),
            remote
        );
        Ok(remote)
    }
}

/// Validate the candidate while its transport resources remain tentative.
pub(super) async fn verify_direct(
    control: &ControlHandle,
    prepared: super::MemberDirectCandidate,
) -> io::Result<VerifiedDirect> {
    let remote = TransportAddr::Custom(prepared.remote.clone());
    let generation = prepared
        .network_validity
        .clone()
        .unwrap_or_else(|| control.endpoint.inner.direct_validation(&prepared.remote));
    let probe = control
        .paths()
        .iter()
        .find(|path| path.remote_addr() == &remote)
        .ok_or(io::ErrorKind::NotConnected)?
        .start_fresh_probe()?;
    let verified = VerifiedDirect {
        prepared,
        remote,
        generation,
        probe,
    };
    verified.check(control)?;
    tokio::select! {
        biased;
        _ = control.endpoint.inner.wait_for_binding_loss(&verified.generation) => {
            return Err(io::ErrorKind::Interrupted.into());
        }
        result = verified.probe.wait_acknowledged() => result.map_err(io::Error::other)?,
    }
    verified.check(control)?;
    Ok(verified)
}

pub(in crate::endpoint) fn watch_path_candidates(
    endpoint: Endpoint,
    connection: Connection,
    activity: Arc<super::Activity>,
    direct: Option<u64>,
    member_relay: Option<u64>,
    native_relay: bool,
    healthy_direct: watch::Receiver<bool>,
    _data_failed: Option<watch::Receiver<bool>>,
) -> Option<Arc<PathCandidates>> {
    if direct.is_none() && member_relay.is_none() {
        return None;
    }
    // Contact inputs can arrive before any business stream. Queue each
    // permitted route once and bound the number of simultaneous QUIC probes.
    let generation = endpoint.udp_network_generation();
    let traversal = direct.and_then(|_| {
        endpoint
            .inner
            .static_config
            .admission
            .as_ref()?
            .member_direct()?
            .traversal()
    });
    let candidates = Arc::new(PathCandidates {
        endpoint,
        direct,
        member_relay,
        native_relay,
        dialer: connection.side().is_client(),
        pending: Mutex::new((generation, PendingCandidates::default())),
        pending_changed: Notify::new(),
        traversal,
        activity: activity.clone(),
        last_traversal: Default::default(),
        healthy_direct,
        traversal_priority: TraversalPriority::default(),
        #[cfg(feature = "miocube-test-hooks")]
        delay_ready: Mutex::default(),
        #[cfg(feature = "miocube-test-hooks")]
        holds: Mutex::default(),
        #[cfg(feature = "miocube-test-hooks")]
        relay_failures: std::sync::atomic::AtomicUsize::default(),
    });
    tokio::spawn(watch(
        connection,
        activity.path_activity(),
        candidates.clone(),
    ));
    Some(candidates)
}

async fn watch(
    connection: Connection,
    mut activity: watch::Receiver<bool>,
    candidates: Arc<PathCandidates>,
) {
    let direct_offer_received = Notify::new();
    let mut offer_activity = activity.clone();
    // Bound pending offers from the peer; a full queue stops reading the
    // control stream until an original-connection validation slot opens.
    let (peer_offers, mut peer_receiver) = mpsc::channel(MAX_CANDIDATES);
    // Traversal capability is signaled independently so candidate validation slots
    // never head-of-line block simultaneous TCP traversal startup.
    let (traversal_tx, mut traversal_rx) = watch::channel(false);
    let announce_direct = async {
        use n0_watcher::Watcher;
        if candidates.direct.is_none() {
            return Ok::<(), io::Error>(());
        }
        // The transport watcher includes all current TCP interfaces and mappings.
        let mut addresses = candidates.endpoint.inner.watch_local_addrs();
        tokio::select! {
            _ = direct_offer_received.notified() => {},
            active = offer_activity.wait_for(|active| *active) => { active.map_err(io::Error::other)?; }
        }
        let mut previous = BTreeSet::new();
        loop {
            let mut current_ordered: Vec<_> = candidates
                .local_addresses(candidates.direct)
                .filter(|address| candidates.permits(&TransportAddr::Custom(address.clone())))
                .collect();
            candidates.order_direct_candidates(&mut current_ordered);
            #[cfg(feature = "miocube-test-hooks")]
            let current_ordered = if candidates
                .endpoint
                .inner
                .static_config
                .suppress_member_direct_announcements
            {
                Vec::new()
            } else {
                current_ordered
            };
            let current: BTreeSet<_> = current_ordered.iter().cloned().collect();
            let added: Vec<_> = current_ordered
                .into_iter()
                .filter(|address| !previous.contains(address))
                .collect();
            if !added.is_empty() || previous.is_empty() {
                // Stream credit backpressure must not retire the complete
                // candidate set or the watcher for later updates.
                send_offer(
                    &connection,
                    added,
                    MAX_DIRECT_ADDRESS,
                    candidates.supports_traversal(),
                )
                .await?;
            }
            previous = current;
            addresses.updated().await.map_err(io::Error::other)?;
        }
        #[allow(unreachable_code)]
        Ok::<(), io::Error>(())
    };
    let receive = async {
        let mut received_direct = false;
        while let Ok(stream) = connection.accept_uni().await {
            let generation = candidates.endpoint.udp_network_generation();
            let Ok(Ok((mut addresses, traversal))) =
                time::timeout(EXCHANGE_LIMIT, read_offer(stream)).await
            else {
                continue;
            };
            let first_direct = !received_direct
                && (addresses.is_empty()
                    || addresses
                        .iter()
                        .any(|address| candidates.direct == Some(address.id())));
            if first_direct {
                received_direct = true;
                direct_offer_received.notify_one();
            }
            if !candidates.dialer {
                continue;
            }
            if first_direct && traversal && candidates.supports_traversal() {
                let _ = traversal_tx.send(true);
            }
            candidates.order_direct_candidates(&mut addresses);
            for address in addresses {
                let accepted = (candidates.direct == Some(address.id()))
                    || (candidates.member_relay == Some(address.id())
                        && candidates.local_member_routes(&address).next().is_some());
                let address = TransportAddr::Custom(address);
                if accepted
                    && candidates.permits(&address)
                    && peer_offers
                        .send(PeerOffer::Candidate(generation.clone(), address))
                        .await
                        .is_err()
                {
                    return;
                }
            }
        }
    };
    let known = async {
        let mut paths = connection.paths_stream();
        let mut generation = candidates.endpoint.udp_network_generation();
        let mut attempted = AddressHistory::default();
        let mut verified_direct_hints: VecDeque<TransportAddr> = VecDeque::new();
        let mut in_flight_addrs = BTreeSet::new();
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff: HashMap<TransportAddr, (u32, time::Instant)> = HashMap::new();
        let mut relay_retries: HashMap<TransportAddr, RelayRetry> = HashMap::new();
        let mut in_flight: FuturesUnordered<BoxFuture<'_, CandidateCompletion>> =
            FuturesUnordered::new();
        let mut healthy_direct = candidates.healthy_direct.clone();
        let mut business_activity = candidates.activity.business_activity();
        let mut concurrent_business = candidates.activity.concurrent_business();
        let mut traversal_running = false;
        let mut traversal_interval: Option<Duration> = None;
        let mut next_traversal = None;
        let mut traversal_failures = 0;
        let mut previously_active = false;
        let mut previously_qualified = false;
        let mut previously_business = *business_activity.borrow();
        let mut previously_concurrent = *concurrent_business.borrow();
        let mut previously_healthy_direct = *healthy_direct.borrow();
        loop {
            let active = *activity.borrow_and_update();
            let business_now = *business_activity.borrow_and_update();
            let concurrent_now = *concurrent_business.borrow_and_update();
            let healthy_now = *healthy_direct.borrow_and_update();
            let now = time::Instant::now();
            let current = candidates.refresh_generation();
            if generation != current {
                generation = current;
                attempted = AddressHistory::default();
                // Rediscover hints, but let each running attempt keep its slot,
                // deadline and physical reservation until its own scope ends.
                verified_direct_hints.clear();
                redial_queue.clear();
                redial_backoff.clear();
                traversal_failures = 0;
                next_traversal = traversal_interval.map(|_| now);
            }
            let has_slot = in_flight_addrs.len() < MAX_CANDIDATES;
            let business_reopened = business_now && !previously_business;
            let concurrent_started = concurrent_now && !previously_concurrent;
            let healthy_dropped = previously_healthy_direct && !healthy_now;
            previously_business = business_now;
            previously_concurrent = concurrent_now;
            previously_healthy_direct = healthy_now;

            if candidates.dialer {
                for path in connection.paths().iter() {
                    let addr = path.remote_addr();
                    if matches!(addr, TransportAddr::Custom(custom) if candidates.direct == Some(custom.id()))
                        && path.stats().acknowledgment.is_some()
                        && candidates.permits(addr)
                    {
                        record_verified_direct_hint(
                            &mut verified_direct_hints,
                            &mut redial_backoff,
                            addr.clone(),
                        );
                    }
                }
            }
            let open_paths = (candidates.dialer && !verified_direct_hints.is_empty())
                .then(|| connection.paths());
            let redial_interfaces = (healthy_now
                && !concurrent_now
                && business_reopened
                && open_paths.is_some())
            .then(|| {
                use n0_watcher::Watcher;
                candidates.endpoint.inner.interface_state().get()
            });
            let best_udp_scope = if healthy_now && !concurrent_now && business_reopened {
                best_healthy_udp_scope(open_paths.as_ref(), redial_interfaces.as_ref())
            } else {
                None
            };
            let next_redial_wake = schedule_verified_direct_redials(
                candidates.dialer,
                &verified_direct_hints,
                business_reopened,
                concurrent_started,
                concurrent_now,
                healthy_now,
                healthy_dropped,
                best_udp_scope,
                now,
                |hint| {
                    candidates.permits(hint)
                        && !open_paths.as_ref().is_some_and(|paths| {
                            paths.iter().any(|path| path.remote_addr() == hint)
                        })
                },
                |hint| candidates.classify_direct_hint_scope(hint, redial_interfaces.as_ref()),
                &in_flight_addrs,
                &mut redial_queue,
                &mut redial_backoff,
                &mut attempted,
            );
            // A refused relay releases its validation slot immediately. Keep
            // retrying it inside the original six-second validation window so
            // transient recovery still works while later candidates advance.
            relay_retries.retain(|address, retry| {
                (retry.deadline > now || in_flight_addrs.contains(address))
                    && candidates.permits(address)
            });
            if candidates.dialer
                && has_slot
                && active
                && let Some((address, deadline)) = relay_retries
                    .iter()
                    .filter(|(address, retry)| {
                        retry.retry_at <= now && !in_flight_addrs.contains(*address)
                    })
                    .map(|(address, retry)| (address.clone(), retry.deadline))
                    .next()
            {
                attempted.remove(&address);
                if attempted.insert(address.clone()) {
                    in_flight_addrs.insert(address.clone());
                    let original = &connection;
                    let paths = &candidates;
                    in_flight.push(
                        async move {
                            let result =
                                process_candidate(original, paths, address.clone(), Some(deadline))
                                    .await;
                            CandidateCompletion::Address { address, result }
                        }
                        .boxed(),
                    );
                    continue;
                }
            }
            if has_slot && let Some(address) = redial_queue.pop_front() {
                if !in_flight_addrs.contains(&address)
                    && candidates.permits(&address)
                    && attempted.insert(address.clone())
                {
                    in_flight_addrs.insert(address.clone());
                    in_flight.push(
                        async {
                            let result =
                                process_candidate(&connection, &candidates, address.clone(), None)
                                    .await;
                            CandidateCompletion::Address { address, result }
                        }
                        .boxed(),
                    );
                    continue;
                }
            }

            let can_traverse = active && traversal_interval.is_some();
            let qualified = can_traverse && candidates.has_qualified_direct();
            if can_traverse && (!previously_active || (previously_qualified && !qualified)) {
                next_traversal.get_or_insert(now);
            }
            previously_active = active;
            previously_qualified = qualified;
            let mut wake_at = next_traversal.filter(|_| active && !traversal_running);
            if let Some((due, _)) = wake_at.zip(traversal_interval) {
                if qualified {
                    next_traversal = None;
                    wake_at = None;
                    traversal_failures = 0;
                } else if due <= now {
                    next_traversal = None;
                    // TCP has its own node slot and need not wait for ordinary
                    // candidates. Only the QUIC dialer opens this private stream.
                    traversal_running = true;
                    let mut running_activity = activity.clone();
                    let owner = &candidates;
                    let original = &connection;
                    in_flight.push(async move {
                        CandidateCompletion::Traversal(tokio::select! { biased;
                            _ = running_activity.wait_for(|active| !*active) => Err(io::ErrorKind::WouldBlock.into()),
                            result = owner.initiate(original) => result,
                        })
                    }.boxed());
                    continue;
                }
            }
            if candidates.dialer
                && has_slot
                && active
                && let Some(relay_due) = relay_retries
                    .iter()
                    .filter(|(address, _)| !in_flight_addrs.contains(*address))
                    .map(|(_, retry)| retry.retry_at)
                    .min()
            {
                wake_at = Some(wake_at.map_or(relay_due, |existing| existing.min(relay_due)));
            }
            if let Some(redial_due) = next_redial_wake {
                wake_at = Some(match wake_at {
                    Some(existing) => existing.min(redial_due),
                    None => redial_due,
                });
            }
            let offer = tokio::select! {
                biased;
                _ = candidates.endpoint.inner.wait_network_generation_change(&generation) => continue,
                Ok(()) = activity.changed() => continue,
                Ok(()) = business_activity.changed() => continue,
                Ok(()) = concurrent_business.changed() => continue,
                Ok(()) = healthy_direct.changed() => continue,
                Some(_) = paths.next(), if can_traverse || candidates.dialer => continue,
                Some(result) = in_flight.next() => {
                    match result {
                        CandidateCompletion::Address { address, result } => {
                            in_flight_addrs.remove(&address);
                            if let CandidateResult::RelayUnavailable(deadline) = result {
                                #[cfg(feature = "miocube-test-hooks")]
                                candidates.relay_failures.fetch_add(1, std::sync::atomic::Ordering::Release);
                                let completed_at = time::Instant::now();
                                if relay_retries.len() == MAX_ADDRESS_HISTORY
                                    && !relay_retries.contains_key(&address)
                                    && let Some(oldest) = relay_retries.iter()
                                        .min_by_key(|(_, retry)| retry.deadline)
                                        .map(|(addr, _)| addr.clone())
                                {
                                    relay_retries.remove(&oldest);
                                }
                                let retry = relay_retries.entry(address.clone()).or_insert(RelayRetry {
                                    deadline,
                                    retry_at: completed_at,
                                    failures: 0,
                                });
                                retry.failures = (retry.failures + 1).min(5);
                                retry.retry_at = completed_at + Duration::from_millis(250) * (1 << (retry.failures - 1));
                                if retry.retry_at >= retry.deadline || !candidates.permits(&address) {
                                    relay_retries.remove(&address);
                                }
                            } else {
                                relay_retries.remove(&address);
                            }
                            if candidates.dialer
                                && matches!(&address, TransportAddr::Custom(custom) if candidates.direct == Some(custom.id()))
                            {
                                if result == CandidateResult::Verified {
                                    record_verified_direct_hint(
                                        &mut verified_direct_hints,
                                        &mut redial_backoff,
                                        address.clone(),
                                    );
                                    redial_backoff.remove(&address);
                                } else if verified_direct_hints.contains(&address) {
                                    let failures = redial_backoff
                                        .get(&address)
                                        .map_or(1, |(count, _)| (*count + 1).min(5));
                                    let delay = Duration::from_secs(1 << (failures - 1));
                                    redial_backoff
                                        .insert(address, (failures, time::Instant::now() + delay));
                                }
                            }
                        }
                        CandidateCompletion::Traversal(result) => {
                            traversal_running = false;
                            match result {
                                Ok(()) => {
                                    traversal_failures = 0;
                                    next_traversal = None;
                                    previously_qualified = candidates.has_qualified_direct();
                                }
                                Err(error) => {
                                    let interval = traversal_interval.expect("running TCP traversal interval");
                                    let delay = if error.kind() == io::ErrorKind::WouldBlock {
                                        interval.min(TRAVERSAL_DEFERRED_RETRY_INTERVAL)
                                    } else {
                                        traversal_failures = (traversal_failures + 1).min(5);
                                        interval * (1 << traversal_failures)
                                    };
                                    next_traversal = Some(time::Instant::now() + delay);
                                }
                            }
                        }
                    }
                    continue;
                },
                Ok(()) = traversal_rx.changed(), if traversal_interval.is_none() => {
                    if *traversal_rx.borrow_and_update() {
                        traversal_interval = candidates.traversal.map(|(_, interval)| interval);
                        next_traversal.get_or_insert(now);
                    }
                    continue;
                }
                Some(address) = peer_receiver.recv(), if has_slot => address,
                offer = candidates.next_local(&generation), if has_slot && active => offer,
                _ = async { time::sleep_until(wake_at.expect("scheduled direct traversal")).await }, if wake_at.is_some() => continue,
                else => break,
            };
            let address = match offer {
                PeerOffer::Candidate(received, hint)
                    if received == generation && received.is_current() =>
                {
                    hint
                }
                PeerOffer::Candidate(..) => continue,
            };
            if !in_flight_addrs.contains(&address)
                && !relay_retries.contains_key(&address)
                && candidates.permits(&address)
                && attempted.insert(address.clone())
            {
                if traversal_interval.is_some() {
                    next_traversal.get_or_insert(now);
                }
                in_flight_addrs.insert(address.clone());
                in_flight.push(
                    async {
                        let result =
                            process_candidate(&connection, &candidates, address.clone(), None)
                                .await;
                        CandidateCompletion::Address { address, result }
                    }
                    .boxed(),
                );
            }
        }
    };
    tokio::select! {
        _ = connection.closed() => {}
        _ = async { let _ = tokio::join!(announce_direct, receive, known); } => {}
    }
}

async fn process_candidate(
    connection: &Connection,
    candidates: &PathCandidates,
    address: TransportAddr,
    retry_deadline: Option<time::Instant>,
) -> CandidateResult {
    if candidates.dialer {
        let fusion = candidates
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_fusion())
            .expect("member fusion");
        let endpoint = &candidates.endpoint.inner;
        let validity = endpoint.validation_scope(&address, candidates.direct);
        let invalidated = async {
            if let Some(scope) = &validity {
                endpoint.wait_for_binding_loss(scope).await;
            } else if let TransportAddr::Custom(relay) = &address {
                endpoint.custom_bootstrap_unavailable(relay).await;
            } else {
                // Native relay failures participate in the bounded retry below.
                std::future::pending::<()>().await;
            }
        };
        let mut activity = candidates.activity.path_activity();
        let validate_known = async {
            let mut retrying = false;
            loop {
                if retrying && activity.wait_for(|active| *active).await.is_err() {
                    return CandidateResult::Failed;
                }
                if !candidates.permits(&address) {
                    return CandidateResult::Failed;
                }
                let active = *activity.borrow_and_update();
                let result = tokio::select! { biased;
                    _ = activity.wait_for(|active| !*active), if active => {
                        retrying = true;
                        continue;
                    }
                    result = async {
                        let _position = fusion.building.acquire(connection.remote_id()).await;
                        let deadline = retry_deadline.unwrap_or_else(|| time::Instant::now() + VALIDATION_LIMIT);
                        let relay_unavailable = async {
                            if let TransportAddr::Relay(url) = &address {
                                candidates.endpoint.inner.wait_relay_unavailable(
                                    url.clone(), connection.remote_id(),
                                ).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        };
                        tokio::select! { biased;
                            _ = relay_unavailable => Some(CandidateResult::RelayUnavailable(deadline)),
                            result = time::timeout_at(deadline, validate(candidates, connection, address.clone(), validity.as_ref())) => {
                                match result {
                                    Ok(Err(error)) if error.kind() == io::ErrorKind::WouldBlock => None,
                                    Ok(Ok(true)) => Some(CandidateResult::Verified),
                                    _ => Some(CandidateResult::Failed),
                                }
                            }
                        }
                    } => result,
                };
                if let Some(result) = result {
                    return result;
                }
                // Identifier pressure has not consumed this candidate. Release
                // its node position before pacing another try on this same M.
                // Actual path validation keeps its existing six-second limit.
                retrying = true;
                time::sleep(PATH_IDENTIFIERS_RETRY_INTERVAL).await;
            }
        };
        tokio::select! { biased;
            _ = fusion.shutdown.cancelled() => CandidateResult::Failed,
            _ = invalidated => CandidateResult::Failed,
            result = validate_known => result,
            _ = async { time::sleep_until(retry_deadline.expect("relay retry deadline")).await }, if retry_deadline.is_some() => CandidateResult::Failed,
        }
        // `watch` owns original-connection close cancellation, including a
        // candidate still waiting for a building position or identifier retry.
    } else if let TransportAddr::Custom(local) = address
        && candidates
            .local_addresses(candidates.member_relay)
            .any(|current| current == local)
    {
        let _ = time::timeout(
            EXCHANGE_LIMIT,
            send_offer(connection, vec![local], MAX_OFFER_ADDRESS, false),
        )
        .await;
        CandidateResult::Failed
    } else {
        CandidateResult::Failed
    }
}

fn batch_offer_addresses(addresses: Vec<CustomAddr>, max_address: usize) -> Vec<Vec<Vec<u8>>> {
    let limit = PREFACE.len() + 1 + MAX_CANDIDATES * (1 + MAX_OFFER_ADDRESS);
    let mut batches = vec![Vec::new()];
    let mut bytes = PREFACE.len() + 1;
    let mut seen = BTreeSet::new();
    for address in addresses {
        if !seen.insert(address.clone()) {
            continue;
        }
        let encoded = address.to_vec();
        if encoded.len() > max_address {
            continue;
        }
        let batch = batches.last_mut().unwrap();
        if bytes + 1 + encoded.len() > limit || batch.len() == MAX_CANDIDATES {
            batches.push(Vec::new());
            bytes = PREFACE.len() + 1;
        }
        bytes += 1 + encoded.len();
        batches.last_mut().unwrap().push(encoded);
    }
    batches
}

async fn send_offer(
    connection: &Connection,
    addresses: Vec<CustomAddr>,
    max_address: usize,
    traversal: bool,
) -> io::Result<()> {
    // Preserve caller-supplied candidate priority order while deduplicating and
    // framing into batches of at most MAX_CANDIDATES addresses.
    for batch in batch_offer_addresses(addresses, max_address) {
        let mut offer = PREFACE.to_vec();
        offer.push(u8::from(traversal));
        for encoded in batch {
            offer.push(encoded.len() as u8);
            offer.extend_from_slice(&encoded);
        }
        let mut stream = connection.open_uni().await.map_err(io::Error::other)?;
        stream.write_all(&offer).await.map_err(io::Error::other)?;
        stream.finish().map_err(io::Error::other)?;
    }
    Ok(())
}

async fn read_offer(mut stream: RecvStream) -> io::Result<(Vec<CustomAddr>, bool)> {
    let offer = stream
        .read_to_end(PREFACE.len() + 1 + MAX_CANDIDATES * (1 + MAX_OFFER_ADDRESS))
        .await
        .map_err(io::Error::other)?;
    let (&traversal, mut body) = offer
        .strip_prefix(PREFACE)
        .and_then(|body| body.split_first())
        .filter(|(flag, _)| **flag <= 1)
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut addresses = Vec::new();
    while let Some((&length, rest)) = body.split_first() {
        let length = usize::from(length);
        if length > MAX_OFFER_ADDRESS || addresses.len() == MAX_CANDIDATES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (bytes, next) = rest
            .split_at_checked(length)
            .ok_or(io::ErrorKind::InvalidData)?;
        let address = CustomAddr::from_bytes(bytes).map_err(io::Error::other)?;
        addresses.push(address);
        body = next;
    }
    addresses.dedup();
    Ok((addresses, traversal == 1))
}

async fn validate(
    candidates: &PathCandidates,
    connection: &Connection,
    remote: TransportAddr,
    validity: Option<&ObservationValidity>,
) -> io::Result<bool> {
    let endpoint = &candidates.endpoint;
    let Some(candidate) = endpoint
        .inner
        .request_admitted_data_path(
            connection.remote_id(),
            connection.stable_id(),
            remote.clone(),
            true,
        )
        .await?
    else {
        return Ok(validity.is_none_or(ObservationValidity::is_current)
            && connection.paths().iter().any(|path| {
                path.remote_addr() == &remote && path.stats().acknowledgment.is_some()
            }));
    };
    let mut paths = connection.paths_stream();
    let probe = loop {
        let paths = paths.next().await.ok_or(io::ErrorKind::NotConnected)?;
        if let Some(path) = paths
            .iter()
            .find(|path| path.id() == candidate.id() && path.remote_addr() == &remote)
        {
            break path.start_fresh_probe()?;
        }
    };
    #[cfg(feature = "miocube-test-hooks")]
    let receipt = {
        let hold = candidates
            .holds
            .lock()
            .expect("validation holds")
            .remove(&remote);
        if let Some(hold) = hold {
            let _ = hold.entered.send(candidate.id());
            let _ = hold.resume.await;
            Some(hold.retained)
        } else {
            None
        }
    };
    probe.wait_acknowledged().await.map_err(io::Error::other)?;
    let custom = match &remote {
        TransportAddr::Custom(address) => Some(address.id()),
        _ => None,
    };
    if candidates.permits(&remote)
        && endpoint
            .inner
            .qualifies_admission_data_path(
                connection.remote_id(),
                connection.stable_id(),
                &remote,
                custom.as_slice(),
            )
            .await
        && validity.is_none_or(ObservationValidity::is_current)
    {
        candidate.retain();
        #[cfg(feature = "miocube-test-hooks")]
        if let Some(retained) = receipt {
            let _ = retained.send(());
        }
        return Ok(true);
    }
    Ok(false)
}

fn record_verified_direct_hint(
    hints: &mut VecDeque<TransportAddr>,
    backoff: &mut HashMap<TransportAddr, (u32, time::Instant)>,
    addr: TransportAddr,
) {
    if let Some(pos) = hints.iter().position(|existing| existing == &addr) {
        hints.remove(pos);
    } else if hints.len() >= MAX_VERIFIED_DIRECT_HINTS
        && let Some(evicted) = hints.pop_front()
    {
        backoff.remove(&evicted);
    }
    hints.push_back(addr);
}

fn classify_scope_with_interfaces(
    local_ip: Option<std::net::IpAddr>,
    remote_ip: std::net::IpAddr,
    interfaces: Option<&netwatch::interfaces::State>,
) -> Option<netwatch::AddressScope> {
    match interfaces {
        Some(state) => state.classify_routed_path_scope(local_ip, None, remote_ip),
        None => netwatch::interfaces::classify_ip_scope(remote_ip),
    }
}

fn best_healthy_udp_scope(
    open_paths: Option<&crate::endpoint::PathList<'_>>,
    interfaces: Option<&netwatch::interfaces::State>,
) -> Option<netwatch::AddressScope> {
    let paths = open_paths?;
    let mut best: Option<netwatch::AddressScope> = None;
    for path in paths.iter() {
        if !path.is_selected() || path.stats().acknowledgment.is_none() {
            continue;
        }
        let TransportAddr::Ip(remote) = path.remote_addr() else {
            continue;
        };
        let local_ip = match path.local_addr() {
            crate::endpoint::LocalTransportAddr::Ip(ip) => *ip,
            _ => None,
        };
        if let Some(scope) = classify_scope_with_interfaces(local_ip, remote.ip(), interfaces) {
            best = Some(match best {
                Some(prev) if prev.rank() <= scope.rank() => prev,
                _ => scope,
            });
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn schedule_verified_direct_redials(
    dialer: bool,
    verified_direct_hints: &VecDeque<TransportAddr>,
    business_reopened: bool,
    concurrent_started: bool,
    concurrent_now: bool,
    healthy_now: bool,
    healthy_dropped: bool,
    best_healthy_udp_scope: Option<netwatch::AddressScope>,
    now: time::Instant,
    mut can_redial: impl FnMut(&TransportAddr) -> bool,
    mut hint_scope: impl FnMut(&TransportAddr) -> Option<netwatch::AddressScope>,
    in_flight_addrs: &BTreeSet<TransportAddr>,
    redial_queue: &mut VecDeque<TransportAddr>,
    redial_backoff: &mut HashMap<TransportAddr, (u32, time::Instant)>,
    attempted: &mut AddressHistory,
) -> Option<time::Instant> {
    let mut next_redial_wake: Option<time::Instant> = None;
    if dialer
        && !verified_direct_hints.is_empty()
        && (business_reopened || concurrent_now || !healthy_now)
    {
        for hint in verified_direct_hints {
            if !can_redial(hint) || in_flight_addrs.contains(hint) || redial_queue.contains(hint) {
                continue;
            }
            // When a healthy non-concurrent direct UDP path is already active at an
            // equal or superior AddressScope (`rank <=`), suppress `business_reopened`
            // Direct TCP redials to eliminate 30s standby-recycle ping-pong loops.
            if healthy_now
                && !concurrent_now
                && let Some(udp_scope) = best_healthy_udp_scope
                && let Some(tcp_scope) = hint_scope(hint)
                && udp_scope.rank() <= tcp_scope.rank()
            {
                continue;
            }
            if business_reopened || concurrent_started || healthy_dropped {
                redial_backoff.remove(hint);
            }
            if let Some((_, due)) = redial_backoff.get(hint)
                && *due > now
            {
                next_redial_wake = Some(match next_redial_wake {
                    Some(existing) => existing.min(*due),
                    None => *due,
                });
                continue;
            }
            attempted.remove(hint);
            if redial_queue.len() == MAX_VERIFIED_DIRECT_HINTS {
                redial_queue.pop_front();
            }
            redial_queue.push_back(hint.clone());
        }
    }
    next_redial_wake
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_candidates_and_history_evict_oldest_entries() {
        let address = |id| TransportAddr::Custom(CustomAddr::from_parts(id, &[]));
        let mut pending = PendingCandidates::default();
        for index in 0..=MAX_ADDRESS_HISTORY {
            assert!(pending.push(address(index as u64)));
        }
        assert_eq!(pending.queue.len(), MAX_PENDING_CANDIDATES);
        assert_eq!(
            pending.queue.back(),
            Some(&address(MAX_ADDRESS_HISTORY as u64))
        );
        assert!(!pending.push(address(MAX_ADDRESS_HISTORY as u64)));
        assert!(pending.push(address(0)));

        let mut history = AddressHistory::default();
        for index in 0..=MAX_ADDRESS_HISTORY {
            assert!(history.insert(address(index as u64)));
        }
        assert_eq!(history.0.len(), MAX_ADDRESS_HISTORY);
        assert_eq!(history.0.front(), Some(&address(1)));
    }

    #[tokio::test]
    async fn separate_repair_preempts_traversal_before_taking_its_socket() {
        let priority = Arc::new(TraversalPriority::default());
        let running = priority.clone();
        let (ready, started) = tokio::sync::oneshot::channel();
        let traversal = tokio::spawn(async move {
            let _reservation = running.traversals.read().await;
            ready.send(()).unwrap();
            running.wait_for_repair().await;
        });
        started.await.unwrap();

        let repair = priority.begin_repair();
        let exclusive = time::timeout(Duration::from_secs(1), priority.traversals.write())
            .await
            .expect("repair must wait for the ordinary traversal to release its reservation");
        traversal.await.unwrap();
        assert!(priority.traversals.try_read().is_err());
        drop(exclusive);
        drop(repair);
        assert!(priority.traversals.try_read().is_ok());
        assert_eq!(*priority.repairs.borrow(), 0);
    }

    #[tokio::test]
    async fn cancelled_waiting_repair_releases_traversal_priority() {
        let priority = TraversalPriority::default();
        let _traversal = priority.traversals.read().await;
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut repair = Box::pin(async {
            let _repair = priority.begin_repair();
            ready.send(()).unwrap();
            let _exclusive = priority.traversals.write().await;
        });
        tokio::select! {
            _ = &mut repair => panic!("repair acquired the active traversal reservation"),
            result = started => result.unwrap(),
        }
        assert_eq!(*priority.repairs.borrow(), 1);
        drop(repair);
        assert_eq!(*priority.repairs.borrow(), 0);
        assert!(priority.traversals.try_read().is_ok());
    }

    #[test]
    fn overlapping_repairs_keep_traversal_deferred_until_both_finish() {
        let priority = TraversalPriority::default();
        let first = priority.begin_repair();
        let second = priority.begin_repair();
        drop(first);
        assert_eq!(*priority.repairs.borrow(), 1);
        drop(second);
        assert_eq!(*priority.repairs.borrow(), 0);
    }

    #[test]
    fn concurrent_business_retries_verified_direct_hint_after_transient_backoff() {
        let hint = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            0x6d696f746370,
            &[127, 0, 0, 1, 0x10, 0x00],
        ));
        let mut verified = VecDeque::new();
        verified.push_back(hint.clone());
        let in_flight = BTreeSet::new();
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff = HashMap::new();
        let mut attempted = AddressHistory::default();
        attempted.insert(hint.clone());

        let t0 = time::Instant::now();
        let due = t0 + Duration::from_secs(1);
        redial_backoff.insert(hint.clone(), (1, due));

        // While UDP is healthy and concurrent business remains steady (>=2), a transient
        // failure must still schedule the backoff wake rather than being suppressed forever.
        let wake = schedule_verified_direct_redials(
            true,
            &verified,
            false,
            false,
            true,
            true,
            false,
            None,
            t0,
            |_| true,
            |_| None,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake, Some(due));
        assert!(redial_queue.is_empty());
        assert!(attempted.0.contains(&hint));

        // Once the backoff deadline passes, the hint is cleared from `attempted` and queued.
        let wake_after = schedule_verified_direct_redials(
            true,
            &verified,
            false,
            false,
            true,
            true,
            false,
            None,
            due,
            |_| true,
            |_| None,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake_after, None);
        assert!(!attempted.0.contains(&hint));
        assert_eq!(redial_queue.pop_front(), Some(hint));
    }

    #[test]
    fn healthy_non_concurrent_business_reopen_suppresses_same_or_worse_scope_tcp_redial() {
        let overlay_tcp = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            0x6d696f746370,
            &[100, 64, 10, 2, 0x11, 0x51],
        ));
        let public_tcp = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            0x6d696f746370,
            &[8, 8, 8, 8, 0x11, 0x51],
        ));
        let lan_tcp = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            0x6d696f746370,
            &[192, 168, 1, 20, 0x11, 0x51],
        ));

        let decode_scope = |hint: &TransportAddr| -> Option<netwatch::AddressScope> {
            let TransportAddr::Custom(custom) = hint else {
                return None;
            };
            let bytes = custom.data();
            let ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                bytes[0], bytes[1], bytes[2], bytes[3],
            ));
            classify_scope_with_interfaces(None, ip, None)
        };
        assert_eq!(decode_scope(&overlay_tcp), Some(netwatch::AddressScope::Overlay));
        assert_eq!(decode_scope(&public_tcp), Some(netwatch::AddressScope::Public));
        assert_eq!(decode_scope(&lan_tcp), Some(netwatch::AddressScope::PrivateLan));

        let in_flight = BTreeSet::new();
        let t0 = time::Instant::now();

        // 1. Healthy Overlay UDP + non-concurrent business_reopened:
        //    Overlay TCP is suppressed, while Public TCP and PrivateLan TCP are still allowed.
        let verified = VecDeque::from([overlay_tcp.clone(), public_tcp.clone(), lan_tcp.clone()]);
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff = HashMap::new();
        redial_backoff.insert(overlay_tcp.clone(), (1, t0 + Duration::from_secs(5)));
        let mut attempted = AddressHistory::default();
        attempted.insert(overlay_tcp.clone());
        attempted.insert(public_tcp.clone());
        attempted.insert(lan_tcp.clone());

        let wake = schedule_verified_direct_redials(
            true,
            &verified,
            true,  // business_reopened
            false, // concurrent_started
            false, // concurrent_now
            true,  // healthy_now
            false, // healthy_dropped
            Some(netwatch::AddressScope::Overlay),
            t0,
            |_| true,
            decode_scope,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake, None);
        assert_eq!(
            redial_queue.into_iter().collect::<Vec<_>>(),
            vec![public_tcp.clone(), lan_tcp.clone()]
        );
        assert!(
            attempted.0.contains(&overlay_tcp),
            "suppressed Overlay TCP hint must keep its attempted history"
        );
        assert!(
            redial_backoff.contains_key(&overlay_tcp),
            "suppressed Overlay TCP hint must not clear backoff"
        );

        // 2. Healthy Public UDP + non-concurrent business_reopened:
        //    Public TCP and Overlay TCP are suppressed; PrivateLan TCP is allowed.
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff = HashMap::new();
        let mut attempted = AddressHistory::default();
        let wake = schedule_verified_direct_redials(
            true,
            &verified,
            true,
            false,
            false,
            true,
            false,
            Some(netwatch::AddressScope::Public),
            t0,
            |_| true,
            decode_scope,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake, None);
        assert_eq!(
            redial_queue.into_iter().collect::<Vec<_>>(),
            vec![lan_tcp.clone()]
        );

        // 3. Healthy Overlay UDP + concurrent_now == true:
        //    Overlay TCP is NOT suppressed (concurrent split-stream still allowed).
        let only_overlay = VecDeque::from([overlay_tcp.clone()]);
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff = HashMap::new();
        let mut attempted = AddressHistory::default();
        let wake = schedule_verified_direct_redials(
            true,
            &only_overlay,
            true,
            true,
            true, // concurrent_now
            true, // healthy_now
            false,
            Some(netwatch::AddressScope::Overlay),
            t0,
            |_| true,
            decode_scope,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake, None);
        assert_eq!(redial_queue.pop_front(), Some(overlay_tcp.clone()));

        // 4. Unhealthy direct (`healthy_now == false`):
        //    Overlay TCP is NOT suppressed.
        let mut redial_queue = VecDeque::new();
        let mut redial_backoff = HashMap::new();
        let mut attempted = AddressHistory::default();
        let wake = schedule_verified_direct_redials(
            true,
            &only_overlay,
            false,
            false,
            false,
            false, // healthy_now
            true,  // healthy_dropped
            Some(netwatch::AddressScope::Overlay),
            t0,
            |_| true,
            decode_scope,
            &in_flight,
            &mut redial_queue,
            &mut redial_backoff,
            &mut attempted,
        );
        assert_eq!(wake, None);
        assert_eq!(redial_queue.pop_front(), Some(overlay_tcp));
    }

    #[test]
    fn offer_batching_preserves_order_dedups_and_uses_four_candidate_frames() {
        let a = iroh_base::CustomAddr::from_parts(0x6d696f746370, &[192, 168, 1, 6, 0x10, 0x00]);
        let b = iroh_base::CustomAddr::from_parts(0x6d696f746370, &[114, 254, 0, 1, 0x10, 0x01]);
        let c = iroh_base::CustomAddr::from_parts(0x6d696f746370, &[172, 18, 0, 1, 0x10, 0x02]);
        let d = iroh_base::CustomAddr::from_parts(0x6d696f746370, &[100, 64, 10, 8, 0x10, 0x03]);
        let e = iroh_base::CustomAddr::from_parts(0x6d696f746370, &[10, 0, 0, 1, 0x10, 0x04]);

        // Order intentionally differs from byte/lexicographic order (a > b > c > d > e)
        // and includes a duplicate `b`.
        let batches = batch_offer_addresses(
            vec![a.clone(), b.clone(), b.clone(), c.clone(), d.clone(), e.clone()],
            MAX_DIRECT_ADDRESS,
        );
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0], vec![a.to_vec(), b.to_vec(), c.to_vec(), d.to_vec()]);
        assert_eq!(batches[1], vec![e.to_vec()]);
    }
}

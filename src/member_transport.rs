//! One-hop carriers over existing admitted member connections. Signaling and
//! explicitly enabled data forwarding use distinct qualification and route IDs.
//! Envelopes carry opaque QUIC datagrams, never decrypted application streams;
//! the ordinary endpoint gate owns each inner connection's admission.

use crate::admission_gate::{AdmissionGate, ProtocolScope};
use crate::member_data_wire as wire;
use futures_util::StreamExt;
use iroh::{
    EndpointId,
    endpoint::{
        Connection, RecvStream, SendStream,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use n0_watcher::{Direct, Watchable};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, PollSender};

#[cfg(any(
    feature = "miocube-test-hooks",
    feature = "member-signaling-test-hooks"
))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

/// Independently qualified ordinary-member data carrier; never a signaling ID.
pub use miocube_core::transport_ids::MEMBER_DATA_TRANSPORT_ID as DATA_TRANSPORT_ID;
pub use miocube_core::transport_ids::MEMBER_SIGNALING_TRANSPORT_ID as TRANSPORT_ID; // "miomem"
#[derive(Clone, Copy, Debug)]
enum Carrier {
    Signaling,
    Data,
}
impl Carrier {
    fn id(self) -> u64 {
        match self {
            Self::Signaling => TRANSPORT_ID,
            Self::Data => DATA_TRANSPORT_ID,
        }
    }
    fn magic(self) -> &'static [u8; 4] {
        match self {
            Self::Signaling => b"MIM1",
            Self::Data => wire::MAGIC,
        }
    }
    fn check(self, gate: &AdmissionGate, connection: &Connection) -> io::Result<()> {
        check_member(gate, connection)?;
        // An outer connection must not itself use a member circuit. This keeps
        // this service to one hop, including later outer path changes.
        if matches!(self, Self::Data) && connection.has_open_custom_path(DATA_TRANSPORT_ID) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "nested member data circuit",
            ));
        }
        Ok(())
    }
}
use wire::{QUEUE_DEPTH, Route};
const MAX_LINKS: usize = 16;
const MAX_DATA_REGISTRATIONS: usize = 4096;
fn address(carrier: Carrier, via: EndpointId, route: Route) -> CustomAddr {
    let mut bytes = [0; 48];
    bytes[..32].copy_from_slice(via.as_bytes());
    bytes[32..].copy_from_slice(&route);
    CustomAddr::from_parts(carrier.id(), &bytes)
}
fn route(carrier: Carrier, addr: &CustomAddr, via: EndpointId) -> io::Result<Route> {
    if addr.id() != carrier.id() || addr.data().len() != 48 || &addr.data()[..32] != via.as_bytes()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wrong member signaling route",
        ));
    }
    Ok(addr.data()[32..].try_into().unwrap())
}
fn check_member(gate: &AdmissionGate, connection: &Connection) -> io::Result<()> {
    // The gate already checks the original connection's liveness.
    if !gate.allows(connection, ProtocolScope::Member) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "signaling requires a live admitted member connection",
        ));
    }
    Ok(())
}
fn check_lifetime(lifetime: Duration) -> io::Result<()> {
    if lifetime.is_zero() || lifetime > Duration::from_secs(300) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "signaling lease must be greater than zero and at most 300 seconds",
        ));
    }
    Ok(())
}

fn remove_registration_if_current<T>(
    links: &mut HashMap<Route, Arc<T>>,
    route: &Route,
    target: &Arc<T>,
) -> bool {
    if links
        .get(route)
        .is_some_and(|current| Arc::ptr_eq(current, target))
    {
        links.remove(route);
        true
    } else {
        false
    }
}

#[derive(Debug)]
struct Packet {
    peer: Route,
    bytes: Vec<u8>,
}

async fn read_packet(recv: &mut RecvStream) -> io::Result<Packet> {
    let mut header = [0; 18];
    recv.read_exact(&mut header)
        .await
        .map_err(io::Error::other)?;
    let len = u16::from_be_bytes(header[16..].try_into().unwrap()) as usize;
    if !wire::valid_payload_len(len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid member datagram size",
        ));
    }
    let mut bytes = vec![0; len];
    recv.read_exact(&mut bytes)
        .await
        .map_err(io::Error::other)?;
    Ok(Packet {
        peer: header[..16].try_into().unwrap(),
        bytes,
    })
}
async fn transmit_packets(
    carrier: Carrier,
    connection: &Connection,
    gate: &AdmissionGate,
    send: &mut SendStream,
    queue: &mut mpsc::Receiver<Packet>,
    epoch: Option<&ForwardEpoch>,
) -> io::Result<()> {
    while let Some(packet) = queue.recv().await {
        if let Some(epoch) = epoch {
            epoch.check()?;
        }
        carrier.check(gate, connection)?;
        // Queueing does not authorize a new write after retirement while
        // checking the outer path. Already begun outer writes stay in flight.
        if let Some(epoch) = epoch {
            epoch.check()?;
        }
        wire::write_packet(send, packet.peer, packet.bytes).await?;
    }
    Ok(())
}

/// Owns only a reserved signaling stream. Expiry/drop interrupts forwarding,
/// without closing the underlying A-B or B-C member connection.
#[derive(Debug)]
pub struct SignalingLease {
    task: Option<tokio::task::JoinHandle<()>>,
    stop: Option<CancellationToken>,
}
impl Drop for SignalingLease {
    fn drop(&mut self) {
        self.stop();
    }
}
impl SignalingLease {
    fn stop(&self) {
        if let Some(task) = &self.task {
            if let Some(stop) = &self.stop {
                stop.cancel();
            } else {
                task.abort();
            }
        }
    }

    /// Stop and join only this forwarding stream, preserving its outer M.
    pub async fn close(&mut self) {
        self.stop();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|task| task.is_finished())
    }
}

#[derive(Clone)]
struct ForwardEpoch {
    permission: watch::Receiver<bool>,
    stop: CancellationToken,
    expires: Option<tokio::time::Instant>,
}
impl ForwardEpoch {
    fn check(&self) -> io::Result<()> {
        if self.stop.is_cancelled()
            || !*self.permission.borrow()
            || self.permission.has_changed().unwrap_or(true)
            || self
                .expires
                .is_some_and(|end| tokio::time::Instant::now() >= end)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "member forwarding registration retired",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ForwardLink {
    stop: CancellationToken,
    connection: Connection,
    sender: mpsc::Sender<Packet>,
    expires: Option<tokio::time::Instant>,
    activated: Arc<AtomicBool>,
    data_route_released: Arc<AtomicBool>,
}
type ForwardLinks = Arc<Mutex<HashMap<Route, Arc<ForwardLink>>>>;

fn release_data_route(
    data_routes: &Arc<Mutex<DataRouteRegistry>>,
    route: Route,
    released: &AtomicBool,
    retire: bool,
) {
    if !released.swap(true, Ordering::AcqRel) {
        data_routes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .release(route, retire);
    }
}
#[derive(Debug, Default)]
struct DataRouteRegistry {
    active: HashSet<Route>,
    retired: HashSet<Route>,
    retired_order: VecDeque<Route>,
}

impl DataRouteRegistry {
    fn reserve(&mut self, route: Route) -> io::Result<()> {
        if self.active.contains(&route) || self.retired.contains(&route) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "member data route already active or retired",
            ));
        }
        if self.active.len() >= MAX_LINKS {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "member signaling link limit or duplicate",
            ));
        }
        self.active.insert(route);
        Ok(())
    }

    fn release(&mut self, route: Route, retire: bool) {
        self.active.remove(&route);
        if retire && self.retired.insert(route) {
            self.retired_order.push_back(route);
            while self.retired_order.len() > MAX_DATA_REGISTRATIONS {
                if let Some(oldest) = self.retired_order.pop_front() {
                    self.retired.remove(&oldest);
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemberForwarder {
    carrier: Carrier,
    enabled: watch::Sender<bool>,
    data_routes: Arc<Mutex<DataRouteRegistry>>,
    gate: AdmissionGate,
    links: ForwardLinks,
    #[cfg(any(
        feature = "miocube-test-hooks",
        feature = "member-signaling-test-hooks"
    ))]
    forward_delay_ms: Arc<AtomicU64>,
    #[cfg(feature = "member-signaling-test-hooks")]
    faults: Arc<ForwardFaults>,
}
#[cfg(feature = "member-signaling-test-hooks")]
#[derive(Debug, Default)]
struct ForwardFaults {
    duplicate: AtomicBool,
    target: Mutex<Option<ForwardWitness>>,
    egress_turn: Mutex<Option<EgressTurn>>,
    observed: Mutex<Vec<Vec<u8>>>,
    forwarded: AtomicU64,
    unknown_route: AtomicU64,
    queue_dropped: AtomicU64,
}
#[cfg(feature = "member-signaling-test-hooks")]
#[derive(Debug)]
struct ForwardWitness {
    route: Route,
    check: Option<tokio::sync::oneshot::Sender<()>>,
    enqueued: tokio::sync::oneshot::Sender<()>,
}
#[cfg(feature = "member-signaling-test-hooks")]
#[derive(Debug)]
struct EgressTurn {
    route: Route,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    delayed: Option<tokio::sync::oneshot::Receiver<()>>,
    release: tokio::sync::oneshot::Sender<()>,
}
#[cfg(feature = "member-signaling-test-hooks")]
impl ForwardFaults {
    fn witness_target_check(&self, route: Route) {
        let mut witness = self.target.lock().unwrap();
        if let Some(witness) = witness.as_mut().filter(|w| w.route == route)
            && let Some(check) = witness.check.take()
        {
            let _ = check.send(());
        }
    }

    fn witness_target_enqueue(&self, route: Route) {
        let mut witness = self.target.lock().unwrap();
        if witness.as_ref().is_some_and(|w| w.route == route) {
            let _ = witness.take().unwrap().enqueued.send(());
        }
    }
    async fn delay_egress_until_full(&self, route: Route) {
        let wait = {
            let mut gate = self.egress_turn.lock().unwrap();
            gate.as_mut()
                .filter(|gate| gate.route == route)
                .and_then(|gate| Some((gate.entered.take()?, gate.delayed.take()?)))
        };
        if let Some((entered, delayed)) = wait {
            let _ = entered.send(());
            let _ = delayed.await;
        }
    }

    fn release_egress_on_full(&self, route: Route) {
        let mut gate = self.egress_turn.lock().unwrap();
        if gate.as_ref().is_some_and(|gate| gate.route == route) {
            let _ = gate.take().unwrap().release.send(());
        }
    }
}

impl MemberForwarder {
    pub fn new(gate: AdmissionGate) -> Self {
        Self::with_carrier(gate, Carrier::Signaling)
    }
    fn with_carrier(gate: AdmissionGate, carrier: Carrier) -> Self {
        Self {
            carrier,
            enabled: watch::channel(matches!(carrier, Carrier::Signaling)).0,
            data_routes: Arc::new(Mutex::new(DataRouteRegistry::default())),
            gate,
            links: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(any(
                feature = "miocube-test-hooks",
                feature = "member-signaling-test-hooks"
            ))]
            forward_delay_ms: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "member-signaling-test-hooks")]
            faults: Arc::new(ForwardFaults::default()),
        }
    }

    /// Current bounded registrations, including leases whose streams are idle.
    pub fn active_links(&self) -> usize {
        self.links.lock().unwrap().len()
    }

    /// Fault injection at the actual opaque carrier boundary, without mocking
    /// TLS, admission, candidate coordination or QUIC duplicate handling.
    #[cfg(feature = "member-signaling-test-hooks")]
    pub fn test_duplicate_datagrams(&self, enabled: bool) {
        self.faults.duplicate.store(enabled, Ordering::Relaxed);
    }

    /// First 64 actual datagrams observed by B, bounded to 128 KiB. Test-only;
    /// normal builds retain no packet capture or decrypted inner state.
    #[cfg(feature = "member-signaling-test-hooks")]
    pub fn test_observed_datagrams(&self) -> Vec<Vec<u8>> {
        self.faults.observed.lock().unwrap().clone()
    }

    #[cfg(feature = "member-signaling-test-hooks")]
    fn test_counts(&self) -> (u64, u64, u64) {
        (
            self.faults.forwarded.load(Ordering::Relaxed),
            self.faults.unknown_route.load(Ordering::Relaxed),
            self.faults.queue_dropped.load(Ordering::Relaxed),
        )
    }

    /// The caller dispatches the next reserved bi-stream on its existing
    /// member connection. No data-relay permission is granted by this service.
    pub async fn accept_link(
        &self,
        connection: &Connection,
        lifetime: Duration,
    ) -> io::Result<SignalingLease> {
        check_lifetime(lifetime)?;
        self.carrier.check(&self.gate, connection)?;
        if !*self.enabled.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "member data relay disabled",
            ));
        }
        let (send, recv) = tokio::time::timeout(Duration::from_secs(5), connection.accept_bi())
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "member signaling stream timeout")
            })??;
        let (lease, _) = self
            .register(connection, send, recv, Some(lifetime))
            .await?;
        Ok(lease)
    }

    async fn register(
        &self,
        connection: &Connection,
        mut send: SendStream,
        mut recv: RecvStream,
        lifetime: Option<Duration>,
    ) -> io::Result<(SignalingLease, Route)> {
        let mut enabled = self.enabled.subscribe();
        self.carrier.check(&self.gate, connection)?;
        let mut hello = [0; 20];
        tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut hello))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "member signaling hello timeout"))?
            .map_err(io::Error::other)?;
        if &hello[..4] != self.carrier.magic() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid signaling hello",
            ));
        }
        let own: Route = hello[4..].try_into().unwrap();
        let (sender, mut queue) = mpsc::channel(QUEUE_DEPTH);
        let expires = lifetime.map(|lifetime| tokio::time::Instant::now() + lifetime);
        let activated = Arc::new(AtomicBool::new(false));
        let data_route_released = Arc::new(AtomicBool::new(false));
        let stop = CancellationToken::new();
        let link = Arc::new(ForwardLink {
            stop: stop.clone(),
            connection: connection.clone(),
            sender,
            expires,
            activated: activated.clone(),
            data_route_released: data_route_released.clone(),
        });
        self.carrier.check(&self.gate, connection)?;
        {
            let mut links = self.links.lock().unwrap();
            if !*enabled.borrow() || enabled.has_changed().unwrap_or(true) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "member data relay disabled",
                ));
            }
            if links.len() >= MAX_LINKS
                || links.contains_key(&own)
                || links
                    .values()
                    .any(|link| link.connection.remote_id() == connection.remote_id())
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "member signaling link limit or duplicate",
                ));
            }
            if matches!(self.carrier, Carrier::Data) {
                self.data_routes.lock().unwrap().reserve(own)?;
            }
            links.insert(own, link.clone());
        }
        let registration = Registration {
            links: self.links.clone(),
            data_routes: matches!(self.carrier, Carrier::Data).then(|| self.data_routes.clone()),
            data_route_released,
            activated: activated.clone(),
            route: own,
            link,
        };
        tokio::time::timeout(Duration::from_secs(5), send.write_all(self.carrier.magic()))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "member signaling reply timeout")
            })??;
        if lifetime.is_none() {
            let mut ready = [0];
            tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut ready))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map_err(io::Error::other)?;
            if ready != [1] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if !*enabled.borrow() || enabled.has_changed().unwrap_or(true) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        activated.store(true, Ordering::Release);
        let carrier = self.carrier;
        let gate = self.gate.clone();
        let connection = connection.clone();
        let links = self.links.clone();
        let receive_data_routes =
            matches!(self.carrier, Carrier::Data).then(|| self.data_routes.clone());
        #[cfg(any(
            feature = "miocube-test-hooks",
            feature = "member-signaling-test-hooks"
        ))]
        let forward_delay_ms = self.forward_delay_ms.clone();
        #[cfg(feature = "member-signaling-test-hooks")]
        let faults = self.faults.clone();
        let epoch = ForwardEpoch {
            permission: enabled.clone(),
            stop: stop.clone(),
            expires,
        };
        let receive_connection = connection.clone();
        let receive_gate = gate.clone();
        let receive_epoch = epoch.clone();
        #[cfg(feature = "member-signaling-test-hooks")]
        let egress_faults = faults.clone();
        let receive = async move {
            let mut batch = crate::shared_member_relay::ReceiveBatch::default();
            loop {
                batch.next().await;
                let packet = read_packet(&mut recv).await?;
                #[cfg(any(
                    feature = "miocube-test-hooks",
                    feature = "member-signaling-test-hooks"
                ))]
                {
                    let delay_ms = forward_delay_ms.load(Ordering::Relaxed);
                    if delay_ms != 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
                receive_epoch.check()?;
                carrier.check(&receive_gate, &receive_connection)?;
                if packet.peer == own {
                    continue;
                }

                // No route-table lock may be held while checking an outer
                // connection. Its synchronous path query may wait on Noq.
                let target = links.lock().unwrap().get(&packet.peer).cloned();
                let Some(target) = target else {
                    #[cfg(feature = "member-signaling-test-hooks")]
                    faults.unknown_route.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let route = packet.peer;
                let submit = |outbound: Packet, initial: bool| -> io::Result<Option<Packet>> {
                    #[cfg(feature = "member-signaling-test-hooks")]
                    if initial {
                        faults.witness_target_check(route);
                    }
                    #[cfg(not(feature = "member-signaling-test-hooks"))]
                    let _ = initial;
                    let target_check = carrier.check(&receive_gate, &target.connection);
                    let mut links = links.lock().unwrap_or_else(|error| error.into_inner());
                    // Do not enqueue for an old route, including a disable/enable
                    // epoch or a lease that expired while the check was waiting.
                    receive_epoch.check()?;
                    let registered = links
                        .get(&route)
                        .is_some_and(|current| Arc::ptr_eq(current, &target));
                    let expired = target
                        .expires
                        .is_some_and(|end| tokio::time::Instant::now() >= end);
                    if !registered || target_check.is_err() || expired {
                        let evicted = if target_check.is_err() || expired {
                            remove_registration_if_current(&mut links, &route, &target)
                        } else {
                            false
                        };
                        drop(links);
                        if evicted && let Some(data_routes) = &receive_data_routes {
                            release_data_route(
                                data_routes,
                                route,
                                &target.data_route_released,
                                target.activated.load(Ordering::Acquire),
                            );
                        }
                        return Ok(None);
                    }

                    #[cfg(feature = "member-signaling-test-hooks")]
                    if initial {
                        faults.forwarded.fetch_add(1, Ordering::Relaxed);
                        let mut observed = faults.observed.lock().unwrap();
                        if observed.len() < 64 {
                            observed.push(outbound.bytes.clone());
                        }
                        if faults.duplicate.load(Ordering::Relaxed) {
                            let _ = target.sender.try_send(Packet {
                                peer: outbound.peer,
                                bytes: outbound.bytes.clone(),
                            });
                        }
                    }
                    match target.sender.try_send(outbound) {
                        Ok(()) => {
                            #[cfg(feature = "member-signaling-test-hooks")]
                            faults.witness_target_enqueue(route);
                            Ok(None)
                        }
                        Err(mpsc::error::TrySendError::Full(pending)) => Ok(Some(pending)),
                        Err(mpsc::error::TrySendError::Closed(_)) => Ok(None),
                    }
                };

                let Some(pending) = submit(
                    Packet {
                        peer: own,
                        bytes: packet.bytes,
                    },
                    true,
                )?
                else {
                    continue;
                };
                #[cfg(feature = "member-signaling-test-hooks")]
                faults.release_egress_on_full(route);
                if matches!(carrier, Carrier::Data) {
                    // Give a ready egress one turn with no table lock held.
                    // Never wait for this target's capacity or retain a backlog.
                    tokio::task::yield_now().await;
                    receive_epoch.check()?;
                    carrier.check(&receive_gate, &receive_connection)?;
                    if submit(pending, false)?.is_none() {
                        continue;
                    }
                }
                // A target still full after its opportunity loses the
                // datagram; inner QUIC owns retransmission.
                #[cfg(feature = "member-signaling-test-hooks")]
                faults.queue_dropped.fetch_add(1, Ordering::Relaxed);
            }
            #[allow(unreachable_code)]
            Ok::<_, io::Error>(())
        };
        let transmit_connection = connection.clone();
        let transmit_gate = gate.clone();
        let transmit_epoch = epoch.clone();
        let transmit = async move {
            #[cfg(feature = "member-signaling-test-hooks")]
            egress_faults.delay_egress_until_full(own).await;
            transmit_packets(
                carrier,
                &transmit_connection,
                &transmit_gate,
                &mut send,
                &mut queue,
                Some(&transmit_epoch),
            )
            .await
        };
        let task = tokio::spawn(async move {
            // A receive-side check of another member must not stall writes
            // that are already ready on this member's own outer connection.
            let mut workers = tokio::task::JoinSet::new();
            workers.spawn(receive);
            workers.spawn(transmit);
            let operation = async {
                let invalid = async {
                    let mut paths = connection.path_events();
                    while carrier.check(&gate, &connection).is_ok() && paths.next().await.is_some()
                    {
                    }
                };
                tokio::select! {
                    _ = workers.join_next() => {},
                    _ = epoch.stop.cancelled() => {},
                    _ = enabled.changed() => {},
                    _ = connection.closed() => {},
                    _ = invalid, if lifetime.is_none() => {},
                }
            };
            if let Some(end) = expires {
                let _ = tokio::time::timeout_at(end, operation).await;
            } else {
                operation.await;
            }
            epoch.stop.cancel();
            drop(registration);
            workers.shutdown().await;
        });
        Ok((
            SignalingLease {
                task: Some(task),
                stop: Some(stop),
            },
            own,
        ))
    }
}
struct Registration<L = ForwardLink> {
    links: Arc<Mutex<HashMap<Route, Arc<L>>>>,
    data_routes: Option<Arc<Mutex<DataRouteRegistry>>>,
    data_route_released: Arc<AtomicBool>,
    activated: Arc<AtomicBool>,
    route: Route,
    link: Arc<L>,
}
impl<L> Drop for Registration<L> {
    fn drop(&mut self) {
        {
            let mut links = self.links.lock().unwrap_or_else(|error| error.into_inner());
            remove_registration_if_current(&mut links, &self.route, &self.link);
        }
        // Unconditionally release the owned data_routes active slot (idempotently
        // via data_route_released) even if `receive` or `set_enabled` already
        // removed this link from `links`.
        if let Some(data_routes) = &self.data_routes {
            release_data_route(
                data_routes,
                self.route,
                &self.data_route_released,
                self.activated.load(Ordering::Acquire),
            );
        }
    }
}

#[derive(Debug)]
struct Binding {
    incoming: mpsc::Sender<Packet>,
    outbound: Option<mpsc::Receiver<Packet>>,
}
/// Bind this adapter on the endpoint, then attach an existing member link to
/// `via`. Both ends use the ordinary connect/accept interface.
#[derive(Debug)]
pub struct MemberSignalingTransport {
    carrier: Carrier,
    via: EndpointId,
    own: Route,
    gate: AdmissionGate,
    binding: Mutex<Option<Binding>>,
    addresses: Watchable<Vec<CustomAddr>>,
    stopped: watch::Sender<bool>,
}
impl MemberSignalingTransport {
    pub fn new(via: EndpointId, gate: AdmissionGate) -> Self {
        Self::with_carrier(via, gate, Carrier::Signaling)
    }
    fn with_carrier(via: EndpointId, gate: AdmissionGate, carrier: Carrier) -> Self {
        Self {
            carrier,
            via,
            own: rand::random(),
            gate,
            binding: Mutex::new(None),
            addresses: Watchable::new(Vec::new()),
            stopped: watch::channel(false).0,
        }
    }
    pub fn address(&self) -> io::Result<CustomAddr> {
        self.addresses.get().first().cloned().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "member signaling not attached")
        })
    }
    pub async fn attach(
        &self,
        connection: &Connection,
        lifetime: Duration,
    ) -> io::Result<SignalingLease> {
        check_lifetime(lifetime)?;
        self.carrier.check(&self.gate, connection)?;
        if connection.remote_id() != self.via {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wrong forwarding member",
            ));
        }
        let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(5), async {
            let (mut send, mut recv) = connection.open_bi().await?;
            let mut hello = self.carrier.magic().to_vec();
            hello.extend_from_slice(&self.own);
            send.write_all(&hello).await?;
            let mut ack = [0; 4];
            recv.read_exact(&mut ack).await.map_err(io::Error::other)?;
            if &ack != self.carrier.magic() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid signaling acknowledgement",
                ));
            }
            Ok::<_, io::Error>((send, recv))
        })
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "member signaling attach timeout")
        })??;
        let (incoming, mut outbound) = {
            let mut binding = self.binding.lock().unwrap();
            let binding = binding.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "member transport not bound")
            })?;
            if *self.stopped.borrow() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "member endpoint stopped",
                ));
            }
            self.carrier.check(&self.gate, connection)?;
            (
                binding.incoming.clone(),
                binding.outbound.take().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "member transport already attached",
                    )
                })?,
            )
        };
        let carrier = self.carrier;
        let gate = self.gate.clone();
        let connection = connection.clone();
        let addresses = self.addresses.clone();
        let mut stopped = self.stopped.subscribe();
        addresses
            .set(vec![address(carrier, self.via, self.own)])
            .ok();
        let task = tokio::spawn(async move {
            let _advertisement = Advertisement(addresses);
            let receive = async {
                let mut batch = crate::shared_member_relay::ReceiveBatch::default();
                loop {
                    batch.next().await;
                    let packet = read_packet(&mut recv).await?;
                    carrier.check(&gate, &connection)?;
                    let _ = incoming.try_send(packet);
                }
                #[allow(unreachable_code)]
                Ok::<_, io::Error>(())
            };
            let transmit =
                transmit_packets(carrier, &connection, &gate, &mut send, &mut outbound, None);
            let operation = async {
                tokio::select! { result = receive => result, result = transmit => result, _ = stopped.changed() => Ok(()) }
            };
            let _ = tokio::time::timeout(lifetime, operation).await;
        });
        Ok(SignalingLease {
            task: Some(task),
            stop: None,
        })
    }
}
struct Advertisement(Watchable<Vec<CustomAddr>>);
impl Drop for Advertisement {
    fn drop(&mut self) {
        self.0.set(vec![]).ok();
    }
}

#[derive(Debug)]
struct MemberEndpoint {
    carrier: Carrier,
    via: EndpointId,
    incoming: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    addresses: Watchable<Vec<CustomAddr>>,
    stopped: watch::Sender<bool>,
}
impl Drop for MemberEndpoint {
    fn drop(&mut self) {
        self.stopped.send_replace(true);
        self.addresses.set(vec![]).ok();
    }
}
impl CustomTransport for MemberSignalingTransport {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let mut binding = self.binding.lock().unwrap();
        if binding.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "member transport already bound",
            ));
        }
        let (incoming, receiver) = mpsc::channel(QUEUE_DEPTH);
        let (outbound, queue) = mpsc::channel(QUEUE_DEPTH);
        *binding = Some(Binding {
            incoming,
            outbound: Some(queue),
        });
        Ok(Box::new(MemberEndpoint {
            carrier: self.carrier,
            via: self.via,
            incoming: receiver,
            outbound,
            addresses: self.addresses.clone(),
            stopped: self.stopped.clone(),
        }))
    }
}
impl CustomEndpoint for MemberEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.addresses.watch()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(MemberSender {
            carrier: self.carrier,
            via: self.via,
            outbound: self.outbound.clone(),
            sending: Mutex::new(HashMap::new()),
            addresses: self.addresses.clone(),
        })
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            match self.incoming.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "member transport stopped",
                    )));
                }
                Poll::Ready(Some(packet)) if packet.bytes.len() <= bufs[0].len() => {
                    bufs[0][..packet.bytes.len()].copy_from_slice(&packet.bytes);
                    metas[0].len = packet.bytes.len();
                    metas[0].stride = packet.bytes.len();
                    infos[0] = RecvInfo::new(
                        address(self.carrier, self.via, packet.peer),
                        self.addresses.get().first().cloned(),
                    );
                    return Poll::Ready(Ok(1));
                }
                _ => {}
            }
        }
    }
}
#[derive(Debug)]
struct MemberSender {
    carrier: Carrier,
    via: EndpointId,
    outbound: mpsc::Sender<Packet>,
    sending: Mutex<HashMap<(Route, Option<CustomAddr>), PollSender<Packet>>>,
    addresses: Watchable<Vec<CustomAddr>>,
}
impl CustomSender for MemberSender {
    fn cancel_pending(&self, remote: &CustomAddr, local: Option<&CustomAddr>) {
        if let Ok(peer) = route(self.carrier, remote, self.via) {
            self.sending.lock().unwrap().remove(&(peer, local.cloned()));
        }
    }

    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        if matches!(self.carrier, Carrier::Signaling) {
            return None;
        }
        Some(Arc::new(self.independent()))
    }
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        route(self.carrier, addr, self.via).is_ok()
            && (matches!(self.carrier, Carrier::Signaling) || !self.outbound.is_closed())
    }
    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        self.is_valid_send_addr(addr)
            && !self.outbound.is_closed()
            && !self.addresses.get().is_empty()
    }
    fn poll_send(
        &self,
        cx: &mut Context,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let peer = match route(self.carrier, dst, self.via) {
            Ok(peer) => peer,
            Err(error) => return Poll::Ready(Err(error)),
        };
        if !wire::valid_payload_len(transmit.contents.len()) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid member datagram size",
            )));
        }
        self.poll_datagram(cx, peer, _src, transmit.contents)
    }
}
impl MemberSender {
    fn independent(&self) -> Self {
        Self {
            carrier: self.carrier,
            via: self.via,
            outbound: self.outbound.clone(),
            sending: Mutex::new(HashMap::new()),
            addresses: self.addresses.clone(),
        }
    }
    fn poll_datagram(
        &self,
        cx: &mut Context<'_>,
        peer: Route,
        source: Option<&CustomAddr>,
        contents: &[u8],
    ) -> Poll<io::Result<()>> {
        if matches!(self.carrier, Carrier::Signaling) {
            return Poll::Ready(
                match self.outbound.try_send(Packet {
                    peer,
                    bytes: contents.to_vec(),
                }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                },
            );
        }
        let mut sending = self.sending.lock().unwrap();
        let binding = (peer, source.cloned());
        let mut sender = sending
            .remove(&binding)
            .unwrap_or_else(|| PollSender::new(self.outbound.clone()));
        match sender.poll_reserve(cx) {
            Poll::Pending => {
                sending.insert(binding, sender);
                Poll::Pending
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "member sending queue stopped",
            ))),
            Poll::Ready(Ok(())) => Poll::Ready(
                sender
                    .send_item(Packet {
                        peer,
                        bytes: contents.to_vec(),
                    })
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "member signaling stopped")
                    }),
            ),
        }
    }
}

/// A bounded one-hop data service over existing admitted links. Disabled by
/// default; signaling-service installation never grants this permission.
#[derive(Clone, Debug)]
pub struct MemberDataRelay(MemberForwarder);
impl MemberDataRelay {
    pub fn new(gate: AdmissionGate) -> Self {
        Self(MemberForwarder::with_carrier(gate, Carrier::Data))
    }
    /// Every change retires the existing leases. Re-enabling requires fresh
    /// registrations/tokens, so old addresses cannot silently revive.
    pub fn set_enabled(&self, enabled: bool) {
        let drained: Vec<(Route, Arc<ForwardLink>)> = {
            let mut links = self
                .0
                .links
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if self.0.enabled.send_if_modified(|old| {
                if *old == enabled {
                    false
                } else {
                    *old = enabled;
                    true
                }
            }) {
                links.drain().collect()
            } else {
                Vec::new()
            }
        };
        for (route, link) in drained {
            release_data_route(
                &self.0.data_routes,
                route,
                &link.data_route_released,
                link.activated.load(Ordering::Acquire),
            );
        }
    }
    pub fn active_links(&self) -> usize {
        self.0.active_links()
    }
    pub async fn accept_link(
        &self,
        connection: &Connection,
        lifetime: Duration,
    ) -> io::Result<SignalingLease> {
        self.0.accept_link(connection, lifetime).await
    }

    /// One FIND admission permit covers both endpoints. No registry guard
    /// crosses the round trip, and the owner must consent for this exact route.
    pub(crate) async fn make_room(
        &self,
        relay: &crate::shared_member_relay::MemberRelay,
        source: EndpointId,
        destination: EndpointId,
    ) -> io::Result<()> {
        let mut asked = HashSet::new();
        loop {
            let (route, target) = {
                let links = self.0.links.lock().unwrap();
                let registered = links
                    .values()
                    .map(|link| link.connection.remote_id())
                    .collect();
                if crate::shared_member_relay::registration_shortfall(
                    &registered,
                    MAX_LINKS,
                    source,
                    destination,
                )? == 0
                {
                    return Ok(());
                }
                links
                    .iter()
                    .find_map(|(&route, link)| {
                        let peer = link.connection.remote_id();
                        (peer != source
                            && peer != destination
                            && link.expires.is_none()
                            && link.activated.load(Ordering::Acquire)
                            && link.sender.capacity() == link.sender.max_capacity()
                            && asked.insert(route))
                        .then(|| (route, link.clone()))
                    })
                    .ok_or(io::ErrorKind::AlreadyExists)?
            };
            let Some(outer) = relay.outer(target.connection.remote_id()) else {
                continue;
            };
            if outer.connection.stable_id() != target.connection.stable_id()
                || self
                    .0
                    .carrier
                    .check(&self.0.gate, &target.connection)
                    .is_err()
                || !matches!(
                    crate::shared_member_relay::request_idle_release(&outer.connection, route)
                        .await,
                    Ok(true)
                )
            {
                continue;
            }
            let mut links = self.0.links.lock().unwrap();
            if remove_registration_if_current(&mut links, &route, &target) {
                target.stop.cancel();
                release_data_route(
                    &self.0.data_routes,
                    route,
                    &target.data_route_released,
                    true,
                );
            }
        }
    }

    pub(crate) fn permission(&self) -> watch::Receiver<bool> {
        self.0.enabled.subscribe()
    }

    pub(crate) fn registered_route(&self, connection: &Connection) -> Option<Route> {
        self.0.carrier.check(&self.0.gate, connection).ok()?;
        self.0
            .links
            .lock()
            .unwrap()
            .iter()
            .find_map(|(route, link)| {
                (link.expires.is_none() && link.connection.stable_id() == connection.stable_id())
                    .then_some(*route)
            })
    }

    pub(crate) async fn register_member_stream(
        &self,
        connection: &Connection,
        stream: iroh::endpoint::MemberStream,
    ) -> io::Result<Route> {
        let (send, recv, _) = stream.into_parts();
        let (mut lease, route) = self.0.register(connection, send, recv, None).await?;
        // The forwarding task owns its registration and ends with this stream
        // or with the provider's current permission generation.
        lease.task.take();
        Ok(route)
    }
    /// Observe a real incoming frame's target check and successful enqueue.
    #[cfg(feature = "member-signaling-test-hooks")]
    #[doc(hidden)]
    pub fn test_watch_target(
        &self,
        route: Route,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (check, checked) = tokio::sync::oneshot::channel();
        let (enqueued, queued) = tokio::sync::oneshot::channel();
        let mut witness = self.0.faults.target.lock().unwrap();
        assert!(witness.is_none());
        *witness = Some(ForwardWitness {
            route,
            check: Some(check),
            enqueued,
        });
        (checked, queued)
    }

    /// Delay the target worker's first queue poll until its real queue fills.
    #[cfg(feature = "member-signaling-test-hooks")]
    #[doc(hidden)]
    pub fn test_release_target_on_full(&self, route: Route) -> tokio::sync::oneshot::Receiver<()> {
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, delayed) = tokio::sync::oneshot::channel();
        let mut gate = self.0.faults.egress_turn.lock().unwrap();
        assert!(gate.is_none());
        *gate = Some(EgressTurn {
            route,
            entered: Some(entered),
            delayed: Some(delayed),
            release,
        });
        waiting
    }

    /// Delay each actual forwarding operation before its current permission check.
    /// Existing operation cancellation also cancels this test-only delay.
    #[cfg(any(
        feature = "miocube-test-hooks",
        feature = "member-signaling-test-hooks"
    ))]
    pub fn test_forward_delay_ms(&self, delay_ms: u64) {
        self.0.forward_delay_ms.store(delay_ms, Ordering::Relaxed);
    }

    #[cfg(feature = "member-signaling-test-hooks")]
    pub fn test_observed_datagrams(&self) -> Vec<Vec<u8>> {
        self.0.test_observed_datagrams()
    }
    /// Initial target submissions, unknown destinations, and datagrams dropped
    /// for a full target. A successful retry does not increase either count.
    #[cfg(feature = "member-signaling-test-hooks")]
    pub fn test_counts(&self) -> (u64, u64, u64) {
        self.0.test_counts()
    }
}
/// Client of an explicitly enabled member data service. The forwarding member
/// gets opaque A-C QUIC packets, not the A-C TLS state or application streams.
#[derive(Debug)]
pub struct MemberDataTransport(MemberSignalingTransport);
impl MemberDataTransport {
    pub fn new(via: EndpointId, gate: AdmissionGate) -> Self {
        Self(MemberSignalingTransport::with_carrier(
            via,
            gate,
            Carrier::Data,
        ))
    }
    pub fn address(&self) -> io::Result<CustomAddr> {
        self.0.address()
    }

    pub(crate) fn shares_forwarder(local: &CustomAddr, remote: &CustomAddr) -> bool {
        let Some(via) = local
            .data()
            .first_chunk::<32>()
            .and_then(|bytes| EndpointId::from_bytes(bytes).ok())
        else {
            return false;
        };
        route(Carrier::Data, local, via).is_ok() && route(Carrier::Data, remote, via).is_ok()
    }

    pub async fn attach(
        &self,
        connection: &Connection,
        lifetime: Duration,
    ) -> io::Result<SignalingLease> {
        self.0.attach(connection, lifetime).await
    }
}
impl CustomTransport for MemberDataTransport {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        self.0.bind()
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    #[test]
    fn invalid_or_replaced_target_drops_only_its_packet() {
        let source_route = [1; 16];
        let target_route = [2; 16];
        let source = Arc::new(());
        let old_target = Arc::new(());
        let new_target = Arc::new(());
        let mut links = HashMap::from([
            (source_route, source.clone()),
            (target_route, old_target.clone()),
        ]);
        assert!(remove_registration_if_current(
            &mut links,
            &target_route,
            &old_target
        ));
        assert!(Arc::ptr_eq(&links[&source_route], &source));
        links.insert(target_route, new_target.clone());
        assert!(!remove_registration_if_current(
            &mut links,
            &target_route,
            &old_target
        ));
        assert!(Arc::ptr_eq(&links[&target_route], &new_target));
        assert!(Arc::ptr_eq(&links[&source_route], &source));
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);
    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn sender(outbound: mpsc::Sender<Packet>) -> MemberSender {
        let via = iroh::SecretKey::generate().public();
        MemberSender {
            carrier: Carrier::Data,
            via,
            sending: Mutex::new(HashMap::new()),
            outbound,
            addresses: Watchable::new(vec![address(Carrier::Data, via, [1; 16])]),
        }
    }

    #[test]
    fn full_data_sender_waits_before_accepting_another_datagram() {
        let (outbound, mut received) = mpsc::channel(1);
        outbound
            .try_send(Packet {
                peer: [1; 16],
                bytes: vec![1],
            })
            .unwrap();
        let sender = sender(outbound);
        let contents = b"pending original bytes";
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            sender
                .poll_datagram(&mut cx, [2; 16], None, contents)
                .is_pending()
        );
        assert_eq!(received.try_recv().unwrap().bytes, [1]);
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            sender.poll_datagram(&mut cx, [2; 16], None, contents),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(received.try_recv().unwrap().bytes, contents);
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn independent_waiters_wake_and_closing_the_queue_ends_both_waits() {
        let (outbound, mut received) = mpsc::channel(1);
        outbound
            .try_send(Packet {
                peer: [1; 16],
                bytes: vec![1],
            })
            .unwrap();
        let first = sender(outbound);
        let second = first.independent();
        let a = Arc::new(Wakes::default());
        let b = Arc::new(Wakes::default());
        let wa = Waker::from(a.clone());
        let wb = Waker::from(b.clone());
        let mut ca = Context::from_waker(&wa);
        let mut cb = Context::from_waker(&wb);
        assert!(
            first
                .poll_datagram(&mut ca, [2; 16], None, b"first")
                .is_pending()
        );
        assert!(
            second
                .poll_datagram(&mut cb, [2; 16], None, b"second")
                .is_pending()
        );
        assert_eq!(a.0.load(Ordering::Relaxed) + b.0.load(Ordering::Relaxed), 0);
        received.try_recv().unwrap();
        assert!(a.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            first.poll_datagram(&mut ca, [2; 16], None, b"first"),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(received.try_recv().unwrap().bytes, b"first");
        assert!(b.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            second.poll_datagram(&mut cb, [2; 16], None, b"second"),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(received.try_recv().unwrap().bytes, b"second");
        first
            .outbound
            .try_send(Packet {
                peer: [1; 16],
                bytes: vec![1],
            })
            .unwrap();
        assert!(
            first
                .poll_datagram(&mut ca, [2; 16], None, b"late-a")
                .is_pending()
        );
        assert!(
            second
                .poll_datagram(&mut cb, [2; 16], None, b"late-b")
                .is_pending()
        );
        let before = (a.0.load(Ordering::Relaxed), b.0.load(Ordering::Relaxed));
        received.close();
        assert!(a.0.load(Ordering::Relaxed) > before.0);
        assert!(b.0.load(Ordering::Relaxed) > before.1);
        for (sender, cx) in [(&first, &mut ca), (&second, &mut cb)] {
            assert!(matches!(
                sender.poll_datagram(cx, [2; 16], None, b"late"),
                Poll::Ready(Err(_))
            ));
        }
    }

    #[test]
    fn dropping_cancelled_senders_releases_waiters_while_capacity_stays_full() {
        let (outbound, mut received) = mpsc::channel(1);
        outbound
            .try_send(Packet {
                peer: [1; 16],
                bytes: vec![1],
            })
            .unwrap();
        let original = sender(outbound);
        let wakes = Arc::new(Wakes::default());
        for _ in 0..128 {
            let cancelled = original.independent();
            let waker = Waker::from(wakes.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(
                cancelled
                    .poll_datagram(&mut cx, [2; 16], None, b"cancelled")
                    .is_pending()
            );
            drop(cancelled);
            drop(waker);
            assert_eq!(
                Arc::strong_count(&wakes),
                1,
                "a cancelled driver retains no task waker"
            );
        }
        assert_eq!(received.try_recv().unwrap().bytes, [1]);
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(
            wakes.0.load(Ordering::Relaxed),
            0,
            "cancellation does not busy-wake"
        );
    }

    #[test]
    fn cancelling_one_binding_releases_only_its_waiter_in_a_retained_sender() {
        let (outbound, mut received) = mpsc::channel(1);
        outbound
            .try_send(Packet {
                peer: [1; 16],
                bytes: vec![1],
            })
            .unwrap();
        let sender = sender(outbound);
        let remote = address(Carrier::Data, sender.via, [2; 16]);
        let first = address(Carrier::Data, sender.via, [3; 16]);
        let second = address(Carrier::Data, sender.via, [4; 16]);
        let a = Arc::new(Wakes::default());
        let b = Arc::new(Wakes::default());
        let contents = b"still owned by Noq";
        {
            let wa = Waker::from(a.clone());
            let wb = Waker::from(b.clone());
            assert!(
                sender
                    .poll_datagram(
                        &mut Context::from_waker(&wa),
                        [2; 16],
                        Some(&first),
                        contents
                    )
                    .is_pending()
            );
            assert!(
                sender
                    .poll_datagram(
                        &mut Context::from_waker(&wb),
                        [2; 16],
                        Some(&second),
                        contents
                    )
                    .is_pending()
            );
        }
        sender.cancel_pending(&remote, Some(&second));
        assert_eq!(
            Arc::strong_count(&b),
            1,
            "abandoned binding releases its task waker while the queue stays Full"
        );
        assert!(
            Arc::strong_count(&a) > 1,
            "the other binding in the same driver keeps its own readiness wait"
        );
        assert_eq!(received.try_recv().unwrap().bytes, [1]);
        assert!(a.0.load(Ordering::Relaxed) > 0);
        let wa = Waker::from(a.clone());
        assert!(matches!(
            sender.poll_datagram(
                &mut Context::from_waker(&wa),
                [2; 16],
                Some(&first),
                contents
            ),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(received.try_recv().unwrap().bytes, contents);
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn data_route_registry_reclaims_slots_beyond_4096_cycles_and_rolls_back_failed_handshakes() {
        let mut registry = DataRouteRegistry::default();

        // Failed handshake rollback releases active slot without retiring the route.
        let rolled_back = [0x99u8; 16];
        registry
            .reserve(rolled_back)
            .expect("reserve before handshake");
        assert_eq!(registry.active.len(), 1);
        registry.release(rolled_back, false);
        assert!(registry.active.is_empty());
        assert!(registry.retired.is_empty());
        registry
            .reserve(rolled_back)
            .expect("rolled back route may be reserved again");
        registry.release(rolled_back, false);

        // Repeated register + retire cycles beyond MAX_DATA_REGISTRATIONS (4096) keep succeeding.
        let total = MAX_DATA_REGISTRATIONS + 256;
        for i in 0..total {
            let mut route = [0u8; 16];
            route[..8].copy_from_slice(&(i as u64).to_be_bytes());
            registry
                .reserve(route)
                .unwrap_or_else(|e| panic!("cycle {i} should reserve route: {e}"));
            registry.release(route, true);
        }
        assert!(registry.active.is_empty());
        assert_eq!(registry.retired.len(), MAX_DATA_REGISTRATIONS);
        assert_eq!(registry.retired_order.len(), MAX_DATA_REGISTRATIONS);

        // Recently retired route is still rejected against immediate replay.
        let mut recent = [0u8; 16];
        recent[..8].copy_from_slice(&((total - 1) as u64).to_be_bytes());
        assert_eq!(
            registry.reserve(recent).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn evicted_data_link_releases_data_route_slot_without_max_links_lockout() {
        let links: Arc<Mutex<HashMap<Route, Arc<u32>>>> = Arc::new(Mutex::new(HashMap::new()));
        let data_routes = Arc::new(Mutex::new(DataRouteRegistry::default()));

        // Fill all MAX_LINKS active slots.
        let mut registrations = Vec::new();
        for i in 0..MAX_LINKS {
            let mut route = [0u8; 16];
            route[0] = i as u8;
            data_routes.lock().unwrap().reserve(route).unwrap();
            let link = Arc::new(i as u32);
            links.lock().unwrap().insert(route, link.clone());
            let activated = Arc::new(AtomicBool::new(true));
            let released = Arc::new(AtomicBool::new(false));
            registrations.push((
                route,
                link.clone(),
                activated.clone(),
                released.clone(),
                Registration {
                    links: links.clone(),
                    data_routes: Some(data_routes.clone()),
                    data_route_released: released,
                    activated,
                    route,
                    link,
                },
            ));
        }

        // At capacity, reserving another route fails.
        let overflow_route = [0xFEu8; 16];
        assert_eq!(
            data_routes
                .lock()
                .unwrap()
                .reserve(overflow_route)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );

        // Case 1: `receive` evicts an expired/revoked link AND immediately releases its data_routes slot
        // BEFORE its `Registration` drops.
        let (route0, link0, activated0, released0, reg0) = registrations.remove(0);
        let evicted = {
            let mut table = links.lock().unwrap();
            remove_registration_if_current(&mut table, &route0, &link0)
        };
        assert!(evicted);
        release_data_route(
            &data_routes,
            route0,
            &released0,
            activated0.load(Ordering::Acquire),
        );
        assert_eq!(data_routes.lock().unwrap().active.len(), MAX_LINKS - 1);
        assert!(data_routes.lock().unwrap().retired.contains(&route0));

        // A new route can immediately claim the freed slot even while `reg0` is still alive.
        let replacement_a = [0xAAu8; 16];
        data_routes
            .lock()
            .unwrap()
            .reserve(replacement_a)
            .expect("evicted slot must be immediately reusable");
        assert_eq!(data_routes.lock().unwrap().active.len(), MAX_LINKS);

        // Dropping `reg0` afterwards is an idempotent no-op on `data_routes`.
        drop(reg0);
        assert_eq!(data_routes.lock().unwrap().active.len(), MAX_LINKS);
        data_routes.lock().unwrap().release(replacement_a, true);

        // Case 2: External removal from `links` (e.g. without explicit early release) still
        // releases the `data_routes` slot when `Registration::drop` runs.
        let (route1, link1, _activated1, _released1, reg1) = registrations.remove(0);
        assert!(remove_registration_if_current(
            &mut links.lock().unwrap(),
            &route1,
            &link1
        ));
        drop(reg1);
        assert_eq!(data_routes.lock().unwrap().active.len(), MAX_LINKS - 2);
        assert!(data_routes.lock().unwrap().retired.contains(&route1));

        // Dropping all remaining registrations clears `active` to zero.
        drop(registrations);
        assert!(data_routes.lock().unwrap().active.is_empty());
    }
}

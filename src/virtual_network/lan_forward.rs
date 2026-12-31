//! Provider-side L3 forwarding through per-flow, source-bound LAN sockets.
//! The caller authenticates the member, validates its source VIP and authorizes
//! the route before handing us a packet. We never listen for a new LAN flow.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4},
    sync::{Arc, Mutex, RwLock, Weak},
    time::Duration,
};

use miocube_core::virtual_network::{
    acl_conntrack::{FlowTuple, L3_TCP_CLOSING, L3_TCP_ESTABLISHED, L3_TCP_HANDSHAKE},
    fragment::tcp_read_cap,
    ip_pool::{Ipv4Cidr, VirtualNetworkPool, encode_via6},
    packet::{
        IpVersion, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, VN_MTU, ValidatedPacket, VnProto,
        build_transport_reply, ipv4_header_checksum, translate_ipv4_to_via6, transport_checksum_v4,
    },
};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    windows,
    test,
    feature = "miocube-test-hooks"
))]
use socket2::Domain;
use socket2::{Protocol, Socket, Type};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpSocket, TcpStream, UdpSocket},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

pub const MAX_SNAT_FLOWS: usize = 1024;
pub const MAX_SNAT_FLOWS_PER_PEER: usize = 256;
pub const UDP_SNAT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const TCP_SNAT_IDLE_TIMEOUT: Duration = L3_TCP_ESTABLISHED;
pub const ICMP_SNAT_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_RETRY: Duration = Duration::from_millis(350);
const TCP_MAX_RETRIES: u8 = 5;
const TCP_PSH: u8 = 0x08;
const IPV4_HEADER: usize = 20;
const IPV6_HEADER: usize = 40;
const TCP_HEADER: usize = 20;
const UDP_HEADER: usize = 8;
const TCP_MSS_V4: u16 = 1220;
const TCP_MSS_VIA6: u16 = 1200;
// Unscaled TCP windows. Bound metadata separately for streams of tiny reads.
const TCP_BUFFER: usize = u16::MAX as usize;
const MAX_FLIGHTS: usize = 128;
const FLOW_INBOX: usize = 16;
const UDP_SEND_LIMIT: Duration = Duration::from_millis(250);
const LOCAL_RETRY: Duration = Duration::from_millis(5);
const LARGE_QUEUE: usize = 16 * 1024;
const TRIM_THRESHOLD: usize = 4096;
// Only large formerly active queues participate. Small streams never touch
// this lock; the pool retains at most eight 64 KiB backing allocations.
static LAN_BUFFERS: Mutex<Vec<VecDeque<u8>>> = Mutex::new(Vec::new());

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Accepted,
    // This frame is obsolete, but the original socket still owns its bytes.
    Reconfirm,
    Backpressured,
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LanInterfaceBinding {
    pub local_ip: Ipv4Addr,
    pub interface_name: String,
    pub interface_index: u32,
    pub subnet: Ipv4Cidr,
    #[serde(skip)]
    pub android: Option<super::tun::AndroidExitBinding>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnatFlowMeta {
    pub peer: VerifyingKey,
    pub route_id: String,
    pub site_id: u32,
    pub via6_peer_src: Option<Ipv6Addr>,
    pub dst_ipv4: Ipv4Addr,
    pub proto: VnProto,
    pub dst_port: Option<u16>,
    pub offer_id: Hash,
    pub session_generation: u64,
}

pub struct LanReplyPacket {
    pub meta: SnatFlowMeta,
    pub inner_ip_packet: Vec<u8>,
    pub(super) flow: FlowTuple,
    gate: Gate,
}

impl LanReplyPacket {
    pub(super) fn live_generation(&self) -> Option<u64> {
        *self.gate.lock().unwrap()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FlowKey {
    peer: VerifyingKey,
    offer_id: Hash,
    via6_peer_src: Option<Ipv6Addr>,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    transport: TransportKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TransportKey {
    Tcp { src: u16, dst: u16 },
    Udp { src: u16, dst: u16 },
    Echo { id: u16 },
}

// A directory entry owns the only live gate for this incarnation. Session
// rollover updates it in place; revocation closes it before removing the key.
type Gate = Arc<Mutex<Option<u64>>>;
type ReplyCredit<'a> = Option<mpsc::Permit<'a, LanReplyPacket>>;
type Inbox = mpsc::Receiver<(u64, Outbound, Option<OwnedSemaphorePermit>)>;

/// The host must reauthorize under its own lock at final admission. These
/// callbacks run without any directory or flow gate held.
pub(super) trait TcpDownstream: Send + Sync {
    fn datagram_budget(&self, meta: &SnatFlowMeta) -> usize;
    fn try_enqueue(&self, reply: &LanReplyPacket) -> Admission;
}

struct Flow {
    generation: u64,
    meta: SnatFlowMeta,
    binding: LanInterfaceBinding,
    cancel: CancellationToken,
    gate: Gate,
    bytes: Option<Arc<Semaphore>>,
    inbox: mpsc::Sender<(u64, Outbound, Option<OwnedSemaphorePermit>)>,
}

impl Flow {
    fn enqueue(
        &self,
        meta: &SnatFlowMeta,
        binding: &LanInterfaceBinding,
        outbound: Outbound,
    ) -> io::Result<()> {
        if &self.meta != meta || &self.binding != binding {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "LAN flow binding or authorization changed",
            ));
        }
        let charge = match (&outbound, &self.bytes) {
            (Outbound::Tcp(segment), Some(bytes)) if !segment.payload.is_empty() => Some(
                bytes
                    .clone()
                    .try_acquire_many_owned(segment.payload.len() as u32)
                    .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "SNAT byte limit"))?,
            ),
            _ => None,
        };
        self.inbox
            .try_send((meta.session_generation, outbound, charge))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "SNAT flow inbox full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "SNAT flow closed")
                }
            })?;
        Ok(())
    }

    fn revoke(&self) {
        *self.gate.lock().unwrap() = None;
        self.cancel.cancel();
    }

    fn reconcile(&mut self, generation: Option<u64>) -> bool {
        if let Some(generation) = generation {
            if self.meta.session_generation != generation {
                *self.gate.lock().unwrap() = Some(generation);
                self.meta.session_generation = generation;
            }
            true
        } else {
            self.revoke();
            false
        }
    }
}

struct State {
    pool: VirtualNetworkPool,
    flows: HashMap<VerifyingKey, HashMap<FlowKey, Flow>>,
    next_generation: u64,
    oversized_lan_replies: u64,
    peer_slots: HashMap<VerifyingKey, Weak<Semaphore>>,
    stopped: bool,
}

impl State {
    fn revoke(&mut self, predicate: impl Fn(&SnatFlowMeta) -> bool) -> usize {
        let mut retired = 0;
        self.flows.retain(|_, flows| {
            flows.retain(|_, flow| {
                if predicate(&flow.meta) {
                    flow.revoke();
                    retired += 1;
                    false
                } else {
                    true
                }
            });
            !flows.is_empty()
        });
        retired
    }
}

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
const ECHO_WINDOW: usize = 16;

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
struct EchoProbe {
    session: u64,
    request: Vec<u8>,
    sent: Instant,
    deadline: Instant,
}

// The test clock advances only flow lifetimes, not QUIC leases, LAN I/O or RTOs.
#[derive(Clone, Default)]
pub(super) struct FlowClock {
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    frozen: tokio::sync::watch::Sender<Option<Instant>>,
}

impl FlowClock {
    pub(super) fn now(&self) -> Instant {
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let Some(now) = *self.frozen.borrow() {
            return now;
        }
        Instant::now()
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(super) fn advance(&self, by: Duration) {
        self.frozen
            .send_modify(|at| *at = Some(at.unwrap_or_else(Instant::now) + by));
    }

    async fn wait_until(&self, deadline: Instant) {
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        {
            let mut clock = self.frozen.subscribe();
            loop {
                let frozen = *clock.borrow_and_update();
                if let Some(now) = frozen {
                    if now >= deadline {
                        return;
                    }
                    clock.changed().await.expect("clock owner is alive");
                } else {
                    tokio::select! {
                        _ = sleep_until(deadline) => return,
                        _ = clock.changed() => {}
                    }
                }
            }
        }
        #[cfg(not(any(test, feature = "miocube-test-hooks")))]
        sleep_until(deadline).await;
    }
}

pub struct LanForwarder {
    pub(super) clock: FlowClock,
    state: Arc<RwLock<State>>,
    reply_tx: mpsc::Sender<LanReplyPacket>,
    slots: Arc<Semaphore>,
    pub(super) downstream: Option<Arc<dyn TcpDownstream>>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(super) allow_loopback_lan: bool,
    #[cfg(test)]
    echo_target: Option<SocketAddrV4>,
}

impl LanForwarder {
    pub fn new(
        reply_tx: mpsc::Sender<LanReplyPacket>,
        pool: VirtualNetworkPool,
        #[cfg(any(test, feature = "miocube-test-hooks"))] allow_loopback_lan: bool,
    ) -> Self {
        Self {
            clock: FlowClock::default(),
            state: Arc::new(RwLock::new(State {
                pool,
                flows: HashMap::new(),
                next_generation: 0,
                oversized_lan_replies: 0,
                peer_slots: HashMap::new(),
                stopped: false,
            })),
            reply_tx,
            slots: Arc::new(Semaphore::new(MAX_SNAT_FLOWS)),
            downstream: None,
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            allow_loopback_lan,
            #[cfg(test)]
            echo_target: None,
        }
    }

    /// Enqueue traffic already authorized for this peer, route and epoch.
    /// No network I/O runs on the caller's task. Call from a Tokio runtime.
    pub fn handle_outbound_from_member(
        &self,
        meta: SnatFlowMeta,
        raw_ipv4_packet: &[u8],
        binding: &LanInterfaceBinding,
        local_interface_ips: &BTreeSet<IpAddr>,
    ) -> io::Result<()> {
        let view = ValidatedPacket::parse(raw_ipv4_packet, VN_MTU.into())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let IpAddr::V4(src) = view.parsed().src else {
            return Err(invalid_packet("SNAT requires IPv4"));
        };
        if view.parsed().dst != IpAddr::V4(meta.dst_ipv4) {
            return Err(invalid_packet("unauthorized LAN destination"));
        }
        self.handle_view(meta, &view, src, binding, local_interface_ips)
    }

    pub(super) fn handle_view(
        &self,
        meta: SnatFlowMeta,
        view: &ValidatedPacket<'_>,
        src: Ipv4Addr,
        binding: &LanInterfaceBinding,
        local_interface_ips: &BTreeSet<IpAddr>,
    ) -> io::Result<()> {
        if meta.dst_ipv4 == binding.local_ip
            || local_interface_ips.contains(&IpAddr::V4(meta.dst_ipv4))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "LAN destination is a provider-local interface address",
            ));
        }
        let (key, outbound) = Self::parse_outbound(&meta, view, src, binding)?;
        {
            let state = self.state.read().unwrap();
            if let Some(flow) = state.flows.get(&key.peer).and_then(|flows| flows.get(&key)) {
                return flow.enqueue(&meta, binding, outbound);
            }
        }
        // Only first packets need exclusive access. Recheck after upgrading
        // because another producer may have opened this tuple.
        let mut state = self.state.write().unwrap();
        if state.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LAN forwarder stopped",
            ));
        }

        if let Some(flow) = state.flows.get(&key.peer).and_then(|flows| flows.get(&key)) {
            return flow.enqueue(&meta, binding, outbound);
        }
        if matches!(&outbound, Outbound::Tcp(segment) if !segment.is_initial_syn()) {
            return Ok(());
        }
        let at_capacity = |_| io::Error::new(io::ErrorKind::WouldBlock, "SNAT flow limit reached");
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(at_capacity)?;
        let peer_slots = match state.peer_slots.get(&meta.peer).and_then(Weak::upgrade) {
            Some(slots) => slots,
            None => {
                state
                    .peer_slots
                    .retain(|_, slots| slots.strong_count() != 0);
                let slots = Arc::new(Semaphore::new(MAX_SNAT_FLOWS_PER_PEER));
                state.peer_slots.insert(meta.peer, Arc::downgrade(&slots));
                slots
            }
        };
        let peer_permit = peer_slots.try_acquire_owned().map_err(at_capacity)?;

        let cancel = CancellationToken::new();
        let generation = state.next_generation;
        state.next_generation = generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("SNAT generations exhausted"))?;
        let tcp = matches!(&outbound, Outbound::Tcp(_));
        let (inbox, recv) = mpsc::channel(if tcp { MAX_FLIGHTS } else { FLOW_INBOX });
        let gate = Arc::new(Mutex::new(Some(meta.session_generation)));
        #[cfg(target_os = "android")]
        let vpn = super::tun::android::with_binding(binding, Some(key.dst), |lease| lease)
            .ok_or(io::ErrorKind::NotConnected)?;
        #[cfg(target_os = "android")]
        let permits = Arc::new((permit, peer_permit));
        #[cfg(not(target_os = "android"))]
        let permits = (permit, peer_permit);
        let context = FlowContext {
            gate: gate.clone(),
            downstream: self.downstream.clone(),
            #[cfg(target_os = "android")]
            vpn,
            #[cfg(target_os = "android")]
            permits: Some(permits.clone()),
            clock: self.clock.clone(),
            key: key.clone(),
            generation,
            state: Arc::downgrade(&self.state),
            meta: meta.clone(),
            binding: binding.clone(),
            pool: state.pool,
            reply_tx: self.reply_tx.clone(),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            allow_loopback_lan: self.allow_loopback_lan,
            #[cfg(test)]
            echo_target: self.echo_target,
        };
        state.flows.entry(key.peer).or_default().insert(
            key,
            Flow {
                generation,
                meta,
                binding: binding.clone(),
                gate,
                bytes: tcp.then(|| Arc::new(Semaphore::new(TCP_BUFFER))),
                cancel: cancel.clone(),
                inbox,
            },
        );
        drop(state);
        tokio::spawn(async move {
            // Revocation removes the lookup entry immediately; only the worker
            // can release capacity, after the socket future and context drop.
            let _permits = permits;
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(()),
                result = context.run(outbound, recv) => result,
            };
            if let Err(error) = result {
                #[cfg(target_os = "android")]
                if error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error().is_some()
                {
                    context.report_binding_failure(&error);
                }
                tracing::debug!(route_id = %context.meta.route_id, %error, "LAN SNAT flow stopped");
            }
            drop(context);
        });
        Ok(())
    }

    fn parse_outbound(
        meta: &SnatFlowMeta,
        view: &ValidatedPacket<'_>,
        src: Ipv4Addr,
        binding: &LanInterfaceBinding,
    ) -> io::Result<(FlowKey, Outbound)> {
        let translation_overhead =
            if meta.via6_peer_src.is_some() && view.parsed().version == IpVersion::V4 {
                IPV6_HEADER - IPV4_HEADER
            } else {
                0
            };
        if view.parsed().total_len > usize::from(VN_MTU) - translation_overhead {
            return Err(invalid_packet("LAN packet exceeds the inner MTU"));
        }
        if !binding.subnet.contains_unicast_host(meta.dst_ipv4)
            || !is_lan_ip(meta.dst_ipv4)
            || !is_lan_ip(binding.local_ip)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "destination or source is outside the scoped LAN binding",
            ));
        }
        if let Some(ip) = meta.via6_peer_src
            && (meta.site_id == 0
                || ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || ip.is_unicast_link_local()
                || ip.to_ipv4_mapped().is_some())
        {
            return Err(invalid_packet("invalid 4via6 reply endpoint"));
        }

        let parsed = view.parsed();
        if parsed.proto != meta.proto || parsed.dst_port != meta.dst_port {
            return Err(invalid_packet(
                "inner packet disagrees with authorized LAN destination",
            ));
        }
        let segment = view.transport();
        let (transport, outbound) = match parsed.proto {
            VnProto::Tcp | VnProto::Udp => {
                let src = parsed
                    .src_port
                    .filter(|&port| port != 0)
                    .ok_or_else(|| invalid_packet("missing source port"))?;
                let dst = parsed
                    .dst_port
                    .filter(|&port| port != 0)
                    .ok_or_else(|| invalid_packet("missing destination port"))?;
                if parsed.proto == VnProto::Tcp {
                    (
                        TransportKey::Tcp { src, dst },
                        Outbound::Tcp(TcpSegment::parse(segment)),
                    )
                } else {
                    (
                        TransportKey::Udp { src, dst },
                        Outbound::Udp(segment[UDP_HEADER..].to_vec()),
                    )
                }
            }
            VnProto::Icmp if parsed.is_echo_request() => (
                TransportKey::Echo {
                    id: read_u16(segment, 4),
                },
                Outbound::Echo(segment.to_vec()),
            ),
            VnProto::Icmp => return Err(invalid_packet("SNAT only forwards ICMP echo requests")),
        };
        Ok((
            FlowKey {
                peer: meta.peer,
                offer_id: meta.offer_id,
                via6_peer_src: meta.via6_peer_src,
                src,
                dst: meta.dst_ipv4,
                transport,
            },
            outbound,
        ))
    }

    /// Cancel OS work and forbid further reply publication for matching flows.
    /// Replies handed to the caller earlier remain tagged for its epoch check.
    pub fn revoke_flows(&self, predicate: impl Fn(&SnatFlowMeta) -> bool) -> usize {
        self.state.write().unwrap().revoke(predicate)
    }

    /// Revalidate active sockets and tag subsequent replies with the current
    /// session. Replies already in the handoff queue keep their old generation.
    pub fn reconcile_sessions(&self, generation: impl Fn(&SnatFlowMeta) -> Option<u64>) -> usize {
        let mut state = self.state.write().unwrap();
        let mut retired = 0;
        state.flows.retain(|_, flows| {
            let before = flows.len();
            flows.retain(|_, flow| flow.reconcile(generation(&flow.meta)));
            retired += before - flows.len();
            !flows.is_empty()
        });
        retired
    }

    pub(super) fn reconcile_peer(
        &self,
        peer: VerifyingKey,
        generation: impl Fn(&SnatFlowMeta) -> Option<u64>,
    ) -> usize {
        let mut state = self.state.write().unwrap();
        let Some(flows) = state.flows.get_mut(&peer) else {
            return 0;
        };
        let before = flows.len();
        flows.retain(|_, flow| flow.reconcile(generation(&flow.meta)));
        let retired = before - flows.len();
        if flows.is_empty() {
            state.flows.remove(&peer);
        }
        retired
    }

    pub fn update_pool(&self, pool: VirtualNetworkPool) {
        let mut state = self.state.write().unwrap();
        if state.pool != pool {
            state.revoke(|_| true);
            state.pool = pool;
        }
    }

    pub fn active_flow_count(&self) -> usize {
        self.state
            .read()
            .unwrap()
            .flows
            .values()
            .map(HashMap::len)
            .sum()
    }

    pub fn shutdown(&self) {
        let mut state = self.state.write().unwrap();
        state.stopped = true;
        state.revoke(|_| true);
    }
}

impl Drop for LanForwarder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum Outbound {
    Udp(Vec<u8>),
    Tcp(TcpSegment),
    Echo(Vec<u8>),
}

struct FlowContext {
    gate: Gate,
    downstream: Option<Arc<dyn TcpDownstream>>,
    #[cfg(target_os = "android")]
    vpn: u64,
    #[cfg(target_os = "android")]
    permits: Option<Arc<(OwnedSemaphorePermit, OwnedSemaphorePermit)>>,
    clock: FlowClock,
    key: FlowKey,
    generation: u64,
    state: Weak<RwLock<State>>,
    meta: SnatFlowMeta,
    binding: LanInterfaceBinding,
    pool: VirtualNetworkPool,
    reply_tx: mpsc::Sender<LanReplyPacket>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    allow_loopback_lan: bool,
    #[cfg(test)]
    echo_target: Option<SocketAddrV4>,
}

impl Drop for FlowContext {
    fn drop(&mut self) {
        *self.gate.lock().unwrap() = None;
        if let Some(state) = self.state.upgrade() {
            let mut state = state.write().unwrap();
            if let Some(flows) = state.flows.get_mut(&self.key.peer)
                && flows
                    .get(&self.key)
                    .is_some_and(|flow| flow.generation == self.generation)
            {
                flows.remove(&self.key);
                if flows.is_empty() {
                    state.flows.remove(&self.key.peer);
                }
            }
        }
    }
}

impl FlowContext {
    // Revoke and a single nonblocking OS submission share one linearization
    // point. Never hold the flow table across readiness waits or reply().
    async fn submit<T>(&self, operation: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        self.submit_while(operation, |_| true)
            .await
            .map(|result| result.expect("unconditional submission"))
    }

    async fn submit_while<T>(
        &self,
        operation: impl Future<Output = io::Result<T>>,
        current: impl Fn(u64) -> bool,
    ) -> io::Result<Option<T>> {
        let mut operation = std::pin::pin!(operation);
        std::future::poll_fn(|cx| {
            let gate = self.gate.lock().unwrap();
            let Some(session) = *gate else {
                return std::task::Poll::Ready(Err(io::ErrorKind::PermissionDenied.into()));
            };
            if !current(session) {
                return std::task::Poll::Ready(Ok(None));
            }
            let mut poll = || operation.as_mut().poll(cx).map(|result| result.map(Some));
            #[cfg(target_os = "android")]
            return super::tun::android::with_binding(&self.binding, Some(self.key.dst), |lease| {
                if lease == self.vpn {
                    poll()
                } else {
                    std::task::Poll::Ready(Err(io::ErrorKind::NotConnected.into()))
                }
            })
            .unwrap_or_else(|| std::task::Poll::Ready(Err(io::ErrorKind::NotConnected.into())));
            #[cfg(not(target_os = "android"))]
            poll()
        })
        .await
    }

    async fn next(&self, inbox: &mut Inbox) -> Option<Outbound> {
        loop {
            let (generation, packet, _charge) = inbox.recv().await?;
            if *self.gate.lock().unwrap() == Some(generation) {
                return Some(packet);
            }
        }
    }

    async fn run(&self, first: Outbound, inbox: Inbox) -> io::Result<()> {
        match first {
            Outbound::Udp(payload) => self.run_udp(payload, inbox).await,
            Outbound::Tcp(syn) => self.run_tcp(syn, inbox).await,
            Outbound::Echo(request) => self.run_echo(request, inbox).await,
        }
    }

    async fn transport_socket(
        &self,
        kind: Type,
        proto: Protocol,
    ) -> io::Result<(Socket, SocketAddrV4)> {
        let port = self
            .meta
            .dst_port
            .expect("TCP/UDP requires a destination port");
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if self.allow_loopback_lan && self.key.dst.octets()[..3] == [198, 18, 0] {
            // The benchmark subnet exists only inside the test TUN. Map both
            // OS endpoints without changing the authorized flow or its packets.
            let socket = nonblocking_ipv4_socket(kind, proto)?;
            socket.bind(&SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())?;
            return Ok((socket, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)));
        }
        let socket = self.open_socket(kind, proto).await?;
        Ok((socket, SocketAddrV4::new(self.key.dst, port)))
    }

    #[cfg(target_os = "android")]
    fn report_binding_failure(&self, error: &io::Error) {
        // A surviving flow can have a newer session after an ACL edit.
        // Never call the owner while holding the forwarder's lock.
        if let Some(meta) = self.live_meta() {
            super::tun::android::binding_failed(&self.binding, &meta, error);
        }
    }

    fn live_meta(&self) -> Option<SnatFlowMeta> {
        let session_generation = (*self.gate.lock().unwrap())?;
        Some(SnatFlowMeta {
            session_generation,
            ..self.meta.clone()
        })
    }

    async fn open_socket(&self, kind: Type, proto: Protocol) -> io::Result<Socket> {
        #[cfg(not(target_os = "android"))]
        return scoped_socket(&self.binding, kind, proto);
        #[cfg(target_os = "android")]
        {
            static SETUP: Semaphore = Semaphore::const_new(8);
            let permit = SETUP.acquire().await.map_err(io::Error::other)?;
            let binding = self.binding.clone();
            let slots = self.permits.clone();
            let gate = self.gate.clone();
            let result = tokio::task::spawn_blocking(move || {
                // A cancelled waiter cannot release capacity while JNI owns the fd.
                let guard = (slots, permit);
                if gate.lock().unwrap().is_none() {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                scoped_socket(&binding, kind, proto).map(|socket| (socket, guard))
            })
            .await
            .map_err(io::Error::other)?;
            if let Err(error) = &result {
                self.report_binding_failure(error);
            }
            let (socket, _guard) = result?;
            if self.gate.lock().unwrap().is_none()
                || super::tun::android::with_binding(&self.binding, Some(self.key.dst), |id| id)
                    != Some(self.vpn)
            {
                return Err(io::ErrorKind::NotConnected.into());
            }
            Ok(socket)
        }
    }

    fn reply_ip_header_len(&self) -> usize {
        if self.meta.via6_peer_src.is_some() {
            IPV6_HEADER
        } else {
            IPV4_HEADER
        }
    }

    fn member_mss(&self) -> u16 {
        if self.meta.via6_peer_src.is_some() {
            TCP_MSS_VIA6
        } else {
            TCP_MSS_V4
        }
    }

    fn record_oversize_reply(&self) {
        if let Some(state) = self.state.upgrade() {
            let count = {
                let mut state = state.write().unwrap();
                state.oversized_lan_replies = state.oversized_lan_replies.saturating_add(1);
                state.oversized_lan_replies
            };
            if count.is_power_of_two() {
                tracing::debug!(
                    count,
                    mtu = VN_MTU,
                    "discarded oversized LAN return packets"
                );
            }
        }
    }

    fn reply_flow(&self) -> FlowTuple {
        let (local_ip, remote_ip) = match self.meta.via6_peer_src {
            Some(peer) => (
                IpAddr::V6(encode_via6(&self.pool, self.meta.site_id, self.key.dst)),
                IpAddr::V6(peer),
            ),
            None => (IpAddr::V4(self.key.dst), IpAddr::V4(self.key.src)),
        };
        let (local_port, remote_port, icmp_id) = match self.key.transport {
            TransportKey::Echo { id } => (None, None, Some(id)),
            TransportKey::Tcp { src, dst } | TransportKey::Udp { src, dst } => {
                (Some(dst), Some(src), None)
            }
        };
        FlowTuple {
            local_ip,
            remote_ip,
            local_port,
            remote_port,
            icmp_id,
            proto: self.meta.proto,
        }
    }

    fn transport_reply(&self, header: &[u8], payload: &[u8], credit: ReplyCredit<'_>) -> Admission {
        let flow = self.reply_flow();
        let Ok(packet) =
            build_transport_reply(flow.local_ip, flow.remote_ip, flow.proto, header, payload)
        else {
            return Admission::Revoked;
        };
        self.publish(packet, flow, None, credit)
    }

    fn publish(
        &self,
        packet: Vec<u8>,
        flow: FlowTuple,
        session: Option<u64>,
        credit: ReplyCredit<'_>,
    ) -> Admission {
        let gate = self.gate.lock().unwrap();
        let Some(live) = *gate else {
            return Admission::Revoked;
        };
        if session.is_some_and(|id| id != live) {
            return Admission::Revoked;
        }
        let reply = LanReplyPacket {
            meta: SnatFlowMeta {
                session_generation: live,
                ..self.meta.clone()
            },
            inner_ip_packet: packet,
            flow,
            gate: self.gate.clone(),
        };
        if self.meta.proto == VnProto::Tcp
            && let Some(sink) = &self.downstream
        {
            drop(gate);
            return sink.try_enqueue(&reply);
        }
        if let Some(permit) = credit {
            permit.send(reply);
            return Admission::Accepted;
        }
        match self.reply_tx.try_send(reply) {
            Ok(()) => Admission::Accepted,
            Err(mpsc::error::TrySendError::Full(_)) => Admission::Backpressured,
            Err(mpsc::error::TrySendError::Closed(_)) => Admission::Revoked,
        }
    }

    fn publish_reply(&self, segment: Vec<u8>, session: Option<u64>) -> bool {
        if self.reply_ip_header_len() + segment.len() > usize::from(VN_MTU) {
            self.record_oversize_reply();
            return false;
        }
        let mut packet = ipv4_packet(self.key.dst, self.key.src, self.meta.proto, segment);
        if let Some(peer_v6) = self.meta.via6_peer_src {
            let Ok(translated) =
                translate_ipv4_to_via6(&packet, &self.pool, self.meta.site_id, peer_v6)
            else {
                return false;
            };
            packet = translated;
        }
        self.publish(packet, self.reply_flow(), session, None) == Admission::Accepted
    }

    fn reply_ports(&self) -> (u16, u16) {
        match self.key.transport {
            TransportKey::Tcp { src, dst } | TransportKey::Udp { src, dst } => (dst, src),
            TransportKey::Echo { .. } => unreachable!("TCP/UDP reply requires ports"),
        }
    }

    async fn run_udp(&self, first: Vec<u8>, inbox: Inbox) -> io::Result<()> {
        let (socket, dst) = self.transport_socket(Type::DGRAM, Protocol::UDP).await?;
        let socket = UdpSocket::from_std(socket.into())?;
        self.submit(socket.connect(dst)).await?;
        self.udp_loop(
            socket,
            first,
            inbox,
            #[cfg(test)]
            None,
        )
        .await
    }

    async fn udp_loop(
        &self,
        socket: UdpSocket,
        first: Vec<u8>,
        mut inbox: Inbox,
        #[cfg(test)] stall_after_first: Option<(&tokio::sync::Notify, &tokio::sync::Notify)>,
    ) -> io::Result<()> {
        let mut idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
        let mut pending = Some((self.meta.session_generation, first));
        let mut expires = Instant::now() + UDP_SEND_LIMIT;
        let mut sent_once = false;
        let mut header = [0; UDP_HEADER];
        let (src, dst) = self.reply_ports();
        put_u16(&mut header, 0, src);
        put_u16(&mut header, 2, dst);
        let max_payload = usize::from(VN_MTU) - self.reply_ip_header_len() - UDP_HEADER;
        // The extra byte detects truncation on Unix. Winsock instead reports
        // WSAEMSGSIZE for any datagram that overflows the receive buffer.
        let mut buffer = vec![0; max_payload + 1];
        loop {
            tokio::select! {
                _ = sleep_until(idle) => return Ok(()),
                next = inbox.recv(), if pending.is_none() => {
                    let Some((session, Outbound::Udp(payload), _)) = next else { return Ok(()) };
                    pending = Some((session, payload));
                    expires = Instant::now() + UDP_SEND_LIMIT;
                }
                _ = sleep_until(expires), if pending.is_some() => pending = None,
                result = async {
                    let (session, data) = pending.as_ref().unwrap();
                    let send = socket.send(data);
                    #[cfg(test)]
                    let send = async {
                        if sent_once && let Some((stalled, release)) = stall_after_first {
                            stalled.notify_one();
                            release.notified().await;
                        }
                        send.await
                    };
                    self.submit_while(send, |live| {
                        *session == live && Instant::now() < expires.min(idle)
                    }).await
                }, if pending.is_some() => {
                    pending = None;
                    if result?.is_some() {
                        sent_once = true;
                        idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
                    }
                }
                recv = socket.recv(&mut buffer), if sent_once => {
                    match recv {
                        Ok(len) if len <= max_payload => {
                            idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
                            self.transport_reply(&header, &buffer[..len], None);
                        }
                        Ok(_) => self.record_oversize_reply(),
                        #[cfg(windows)]
                        Err(error) if error.raw_os_error() == Some(10040) => self.record_oversize_reply(),
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }

    async fn run_echo(&self, request: Vec<u8>, inbox: Inbox) -> io::Result<()> {
        #[cfg(test)]
        if let Some(target) = self.echo_target {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            return self
                .echo_loop(EchoSocket::Direct(socket), target, 0xabcd, request, inbox)
                .await;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let socket = self.open_socket(Type::DGRAM, Protocol::ICMPV4).await?;
            let socket = UdpSocket::from_std(socket.into())?;
            let wire_id = socket.local_addr()?.port();
            let target = SocketAddrV4::new(self.key.dst, 0);
            self.echo_loop(EchoSocket::Direct(socket), target, wire_id, request, inbox)
                .await
        }
        #[cfg(windows)]
        {
            let subscription = EchoSubscription::open(&self.binding, self.key.dst)?;
            let wire_id = subscription.id.0;
            let target = SocketAddrV4::new(self.key.dst, 0);
            self.echo_loop(
                EchoSocket::Shared(subscription),
                target,
                wire_id,
                request,
                inbox,
            )
            .await
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        {
            let _ = (request, inbox);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "scoped ICMP is unavailable on this platform",
            ))
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", windows, test))]
    async fn echo_loop(
        &self,
        mut endpoint: EchoSocket,
        target: SocketAddrV4,
        wire_id: u16,
        first: Vec<u8>,
        mut inbox: Inbox,
    ) -> io::Result<()> {
        let (socket, mut replies) = endpoint.parts();
        let mut idle = self.clock.now() + ICMP_SNAT_IDLE_TIMEOUT;
        let mut response_limit = Duration::from_secs(2);
        let mut window = VecDeque::<EchoProbe>::with_capacity(ECHO_WINDOW);
        let mut pending = Some((self.meta.session_generation, echo_on_wire(first, wire_id)));
        let mut buffer = [0; VN_MTU as usize + 60];
        loop {
            let now = self.clock.now();
            if now >= idle {
                return Ok(());
            }
            window.retain(|probe| now < probe.deadline);
            let deadline = window
                .iter()
                .map(|probe| probe.deadline)
                .fold(idle, Instant::min);
            tokio::select! {
                _ = self.clock.wait_until(deadline) => continue,
                next = inbox.recv(), if pending.is_none() => {
                    let Some((session, Outbound::Echo(request), _)) = next else { return Ok(()) };
                    // Never let an old generation or an already-expired probe
                    // occupy the window when `inbox.recv()` wins `select!` on
                    // the same wakeup tick as `clock.wait_until(deadline)`.
                    let now = self.clock.now();
                    window.retain(|probe| probe.session == session && now < probe.deadline);
                    if window.len() < ECHO_WINDOW
                        && !window.iter().any(|probe| probe.request[6..] == request[6..])
                    {
                        pending = Some((session, echo_on_wire(request, wire_id)));
                    }
                }
                sent = async {
                    let (session, request) = pending.as_ref().unwrap();
                    self.submit_while(socket.send_to(request, target), |live| {
                        live == *session && self.clock.now() < idle
                    }).await
                }, if pending.is_some() => {
                    let (session, mut request) = pending.take().unwrap();
                    if sent?.is_none() {
                        continue;
                    }
                    let TransportKey::Echo { id } = self.key.transport else { unreachable!() };
                    put_u16(&mut request, 4, id);
                    let sent = self.clock.now();
                    idle = sent + ICMP_SNAT_IDLE_TIMEOUT;
                    window.push_back(EchoProbe { session, request, sent, deadline: sent + response_limit });
                }
                received = async {
                    if let Some(rx) = &mut replies {
                        let bytes = rx.recv().await.ok_or(io::ErrorKind::BrokenPipe)?;
                        buffer[..bytes.len()].copy_from_slice(&bytes);
                        Ok((bytes.len(), target.into()))
                    } else {
                        socket.recv_from(&mut buffer).await
                    }
                } => {
                    let (len, from) = match received {
                        #[cfg(windows)]
                        Err(error) if error.raw_os_error() == Some(10040) => continue,
                        result => result?,
                    };
                    if from.ip() != IpAddr::V4(*target.ip()) {
                        continue;
                    }
                    let reply = &buffer[..len];
                    #[cfg(windows)]
                    let Some(reply) = raw_icmp_payload(reply, self.key.dst, self.binding.local_ip) else {
                        continue;
                    };
                    if reply.len() < 8 || read_u16(reply, 4) != wire_id {
                        continue;
                    }
                    let now = self.clock.now();
                    let Some(index) = window.iter().position(|probe| {
                        now < probe.deadline && reply.get(6..) == Some(&probe.request[6..])
                    }) else { continue };
                    let probe = &window[index];
                    let Ok(reply) = matching_echo_reply(&probe.request, reply, wire_id) else {
                        continue;
                    };
                    if self.publish_reply(reply, Some(probe.session)) {
                        idle = now + ICMP_SNAT_IDLE_TIMEOUT;
                        // Smooth four RTTs, with room for a slow or reordered LAN reply.
                        let sample = now.saturating_duration_since(probe.sent);
                        response_limit = (response_limit * 3 / 4 + sample)
                            .clamp(Duration::from_millis(500), Duration::from_secs(3));
                    }
                    window.remove(index);
                }
            }
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    windows,
    test,
    feature = "miocube-test-hooks"
))]
fn nonblocking_ipv4_socket(kind: Type, proto: Protocol) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, kind, Some(proto))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Validate the same device and source binding used by per-flow sockets,
/// without sending a packet or leaving a listening port behind.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
pub(super) fn probe_binding(binding: &LanInterfaceBinding) -> io::Result<()> {
    scoped_socket(binding, Type::DGRAM, Protocol::UDP)?;
    #[cfg(target_os = "android")]
    {
        scoped_socket(binding, Type::STREAM, Protocol::TCP)?;
        // Offers do not negotiate a protocol subset. Fail closed if ping
        // sockets are restricted, even when TCP/UDP selection succeeded.
        scoped_socket(binding, Type::DGRAM, Protocol::ICMPV4)
            .map_err(|e| io::Error::new(e.kind(), format!("Android ICMP Echo 不可用：{e}")))?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
fn scoped_socket(_: &LanInterfaceBinding, _: Type, _: Protocol) -> io::Result<Socket> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
fn scoped_socket(binding: &LanInterfaceBinding, kind: Type, proto: Protocol) -> io::Result<Socket> {
    let socket = nonblocking_ipv4_socket(kind, proto)?;
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsFd;
        super::tun::android::bind_socket(socket.as_fd(), binding)?;
    }
    #[cfg(target_os = "linux")]
    {
        let name = std::ffi::CString::new(binding.interface_name.as_str())?;
        // SAFETY: name is NUL-terminated and lives through the call.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = std::num::NonZeroU32::new(index)
            .filter(|index| index.get() == binding.interface_index)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "pinned LAN interface changed",
                )
            })?;
        socket.bind_device_by_index_v4(Some(index))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            IP_UNICAST_IF, IPPROTO_IP, SOCKET_ERROR, WSAGetLastError, setsockopt,
        };
        let index = std::num::NonZeroU32::new(binding.interface_index)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "missing LAN interface index",
                )
            })?
            .get()
            .to_be_bytes();
        // SAFETY: socket is alive and index is the four-byte IP_UNICAST_IF value.
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_UNICAST_IF,
                index.as_ptr(),
                index.len() as i32,
            )
        };
        if result == SOCKET_ERROR {
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
    }
    socket.bind(&SocketAddrV4::new(binding.local_ip, 0).into())?;
    Ok(socket)
}

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
fn echo_on_wire(mut request: Vec<u8>, wire_id: u16) -> Vec<u8> {
    put_u16(&mut request, 4, wire_id);
    put_u16(&mut request, 2, 0);
    let sum = ipv4_header_checksum(&request);
    put_u16(&mut request, 2, sum);
    request
}

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
enum EchoSocket {
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    Direct(UdpSocket),
    #[cfg(windows)]
    Shared(EchoSubscription),
}

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
impl EchoSocket {
    fn parts(&mut self) -> (&UdpSocket, Option<&mut mpsc::Receiver<Vec<u8>>>) {
        match self {
            #[cfg(any(target_os = "linux", target_os = "android", test))]
            Self::Direct(socket) => (socket, None),
            #[cfg(windows)]
            Self::Shared(sub) => (&sub.hub.socket, Some(&mut sub.rx)),
        }
    }
}

#[cfg(windows)]
struct EchoHub {
    socket: Arc<UdpSocket>,
    members: Mutex<HashMap<u16, (Ipv4Addr, mpsc::Sender<Vec<u8>>)>>,
    stop: CancellationToken,
}

#[cfg(windows)]
impl Drop for EchoHub {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(windows)]
struct EchoSubscription {
    id: EchoId,
    hub: Arc<EchoHub>,
    rx: mpsc::Receiver<Vec<u8>>,
}

#[cfg(windows)]
impl Drop for EchoSubscription {
    fn drop(&mut self) {
        self.hub.members.lock().unwrap().remove(&self.id.0);
    }
}

#[cfg(windows)]
impl EchoSubscription {
    fn open(pin: &LanInterfaceBinding, target: Ipv4Addr) -> io::Result<Self> {
        type Key = (u32, String, Ipv4Addr);
        static HUBS: std::sync::LazyLock<Mutex<HashMap<Key, Weak<EchoHub>>>> =
            std::sync::LazyLock::new(Default::default);
        let id = EchoId::reserve()?;
        let key = (
            pin.interface_index,
            pin.interface_name.clone(),
            pin.local_ip,
        );
        let mut hubs = HUBS.lock().unwrap();
        let hub = if let Some(hub) = hubs
            .get(&key)
            .and_then(Weak::upgrade)
            .filter(|hub| !hub.stop.is_cancelled())
        {
            hub
        } else {
            let socket = scoped_socket(pin, Type::RAW, Protocol::ICMPV4)?;
            let socket = Arc::new(UdpSocket::from_std(socket.into())?);
            let hub = Arc::new(EchoHub {
                socket: socket.clone(),
                members: Mutex::default(),
                stop: CancellationToken::new(),
            });
            hubs.retain(|_, hub| hub.strong_count() != 0);
            hubs.insert(key, Arc::downgrade(&hub));
            tokio::spawn(Self::dispatch(
                socket,
                Arc::downgrade(&hub),
                pin.local_ip,
                hub.stop.clone(),
            ));
            hub
        };
        let (tx, rx) = mpsc::channel(ECHO_WINDOW);
        {
            let mut members = hub.members.lock().unwrap();
            if hub.stop.is_cancelled() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            members.insert(id.0, (target, tx));
        }
        Ok(Self { id, hub, rx })
    }

    async fn dispatch(
        socket: Arc<UdpSocket>,
        hub: Weak<EchoHub>,
        local: Ipv4Addr,
        stop: CancellationToken,
    ) {
        let mut buf = [0; VN_MTU as usize + 60];
        loop {
            let received = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = socket.recv_from(&mut buf) => result,
            };
            let Some(hub) = hub.upgrade() else { return };
            let (len, source) = match received {
                Ok(pair) => pair,
                Err(error) if error.raw_os_error() == Some(10040) => continue,
                Err(_) => {
                    hub.stop.cancel();
                    hub.members.lock().unwrap().clear();
                    return;
                }
            };
            let IpAddr::V4(src) = source.ip() else {
                continue;
            };
            let Some(reply) = raw_icmp_payload(&buf[..len], src, local) else {
                continue;
            };
            if reply.len() < 8 || reply[..2] != [0, 0] {
                continue;
            }
            let members = hub.members.lock().unwrap();
            if let Some((expected, tx)) = members.get(&read_u16(reply, 4))
                && *expected == src
                && let Ok(permit) = tx.try_reserve()
            {
                permit.send(buf[..len].to_vec());
            }
        }
    }
}

// Winsock raw sockets see each other's replies. Reserve IDs across all local
// VN instances for the entire socket lifetime rather than guessing per echo.
#[cfg(windows)]
struct EchoId(u16);

#[cfg(windows)]
impl EchoId {
    fn ids() -> &'static Mutex<BTreeSet<u16>> {
        static IDS: std::sync::OnceLock<Mutex<BTreeSet<u16>>> = std::sync::OnceLock::new();
        IDS.get_or_init(Default::default)
    }

    fn reserve() -> io::Result<Self> {
        let start = rand::random::<u16>();
        let mut ids = Self::ids().lock().unwrap();
        (0..=u16::MAX)
            .map(|offset| start.wrapping_add(offset))
            .find(|id| ids.insert(*id))
            .map(Self)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "no free LAN echo identifier"))
    }
}

#[cfg(windows)]
impl Drop for EchoId {
    fn drop(&mut self) {
        Self::ids().lock().unwrap().remove(&self.0);
    }
}

#[cfg(windows)]
fn raw_icmp_payload(packet: &[u8], src: Ipv4Addr, dst: Ipv4Addr) -> Option<&[u8]> {
    if packet.len() < IPV4_HEADER
        || packet[0] >> 4 != 4
        || packet[9] != VnProto::Icmp as u8
        || packet[12..16] != src.octets()
        || packet[16..20] != dst.octets()
        || usize::from(read_u16(packet, 2)) != packet.len()
        || read_u16(packet, 6) & !0x4000 != 0
    {
        return None;
    }
    let header = usize::from(packet[0] & 15) * 4;
    (header >= IPV4_HEADER)
        .then(|| packet.get(header..))
        .flatten()
}

#[cfg(any(target_os = "linux", target_os = "android", windows, test))]
fn matching_echo_reply(request: &[u8], reply: &[u8], wire_id: u16) -> io::Result<Vec<u8>> {
    if reply.len() != request.len()
        || reply[..2] != [0, 0]
        || read_u16(reply, 4) != wire_id
        || reply[6..] != request[6..]
        || ipv4_header_checksum(reply) != 0
    {
        return Err(invalid_packet("unmatched ICMP echo reply"));
    }
    let mut reply = reply.to_vec();
    reply[4..6].copy_from_slice(&request[4..6]);
    Ok(reply) // The IPv4 packet builder recomputes the checksum after ID restoration.
}

fn invalid_packet(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn is_lan_ip(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

fn read_u16(buf: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(buf[offset..offset + 2].try_into().unwrap())
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(buf[offset..offset + 4].try_into().unwrap())
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn checksum_offset(proto: VnProto) -> usize {
    match proto {
        VnProto::Icmp => 2,
        VnProto::Tcp => 16,
        VnProto::Udp => 6,
    }
}

fn wire_checksum(proto: VnProto, sum: u16) -> u16 {
    if proto == VnProto::Udp && sum == 0 {
        u16::MAX
    } else {
        sum
    }
}

pub(super) fn ipv4_packet(
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: VnProto,
    mut segment: Vec<u8>,
) -> Vec<u8> {
    let offset = checksum_offset(proto);
    put_u16(&mut segment, offset, 0);
    let sum = if proto == VnProto::Icmp {
        ipv4_header_checksum(&segment)
    } else {
        transport_checksum_v4(src, dst, proto as u8, &segment)
    };
    put_u16(&mut segment, offset, wire_checksum(proto, sum));

    let mut packet = vec![0; IPV4_HEADER];
    packet[0] = 0x45;
    put_u16(
        &mut packet,
        2,
        (IPV4_HEADER + segment.len()).try_into().unwrap(),
    );
    put_u16(&mut packet, 6, 0x4000); // DF
    packet[8] = 64;
    packet[9] = proto as u8;
    packet[12..16].copy_from_slice(&src.octets());
    packet[16..20].copy_from_slice(&dst.octets());
    let sum = ipv4_header_checksum(&packet);
    put_u16(&mut packet, 10, sum);
    packet.extend_from_slice(&segment);
    packet
}

pub(super) fn udp_segment(ports: (u16, u16), payload: &[u8]) -> Vec<u8> {
    let mut segment = vec![0; UDP_HEADER];
    put_u16(&mut segment, 0, ports.0);
    put_u16(&mut segment, 2, ports.1);
    put_u16(
        &mut segment,
        4,
        (UDP_HEADER + payload.len()).try_into().unwrap(),
    );
    segment.extend_from_slice(payload);
    segment
}

struct TcpSegment {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: Vec<u8>,
}

impl TcpSegment {
    fn parse(segment: &[u8]) -> Self {
        let header_len = usize::from(segment[12] >> 4) * 4;
        Self {
            seq: read_u32(segment, 4),
            ack: read_u32(segment, 8),
            flags: segment[13],
            window: read_u16(segment, 14),
            mss: tcp_mss_option(&segment[TCP_HEADER..header_len]),
            payload: segment[header_len..].to_vec(),
        }
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    fn is_initial_syn(&self) -> bool {
        self.flags & (TCP_SYN | TCP_ACK | TCP_RST | TCP_FIN) == TCP_SYN
    }
}

fn tcp_mss_option(mut options: &[u8]) -> Option<u16> {
    while let Some(&kind) = options.first() {
        match kind {
            0 => return None,
            1 => options = &options[1..],
            _ => {
                let len = usize::from(*options.get(1)?);
                if len < 2 || len > options.len() {
                    return None;
                }
                if kind == 2 && len == 4 {
                    return Some(read_u16(options, 2)).filter(|&mss| mss != 0);
                }
                options = &options[len..];
            }
        }
    }
    None
}

struct TcpHeader {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
}

impl TcpHeader {
    fn write(self, ports: (u16, u16), out: &mut [u8; TCP_HEADER + 4]) -> &[u8] {
        let header_len = TCP_HEADER + if self.mss.is_some() { 4 } else { 0 };
        let segment = &mut out[..header_len];
        put_u16(segment, 0, ports.0);
        put_u16(segment, 2, ports.1);
        put_u32(segment, 4, self.seq);
        put_u32(segment, 8, self.ack);
        segment[12] = (header_len as u8 / 4) << 4;
        segment[13] = self.flags;
        put_u16(segment, 14, self.window);
        if let Some(mss) = self.mss {
            segment[20..22].copy_from_slice(&[2, 4]);
            put_u16(segment, 22, mss);
        }
        segment
    }

    #[cfg(test)]
    fn encode(self, ports: (u16, u16), payload: &[u8]) -> Vec<u8> {
        let mut segment = self.write(ports, &mut [0; TCP_HEADER + 4]).to_vec();
        segment.extend_from_slice(payload);
        segment
    }
}

#[derive(Default)]
struct Rtt {
    estimate: Option<(Duration, Duration)>,
}

impl Rtt {
    fn observe(&mut self, sample: Duration) {
        self.estimate = Some(match self.estimate {
            None => (sample, sample / 2),
            Some((mean, deviation)) => (
                (mean * 7 + sample) / 8,
                (deviation * 3 + mean.abs_diff(sample)) / 4,
            ),
        });
    }

    fn timeout(&self) -> Duration {
        self.estimate.map_or(TCP_RETRY, |(mean, deviation)| {
            (mean + deviation * 4).clamp(Duration::from_millis(100), TCP_RETRY * 8)
        })
    }
}

struct Flight {
    seq: u32,
    flags: u8,
    payload: Vec<u8>,
    deadline: Instant,
    retries: u8,
    sample_from: Option<Instant>,
}

struct TcpBridge<'a> {
    flow: &'a FlowContext,
    peer_iss: u32,
    peer_window: u16,
    send_mss: usize,
    rcv_nxt: u32,
    snd_una: u32,
    snd_nxt: u32,
    duplicate_acks: u8,
    data_acked: u16,
    gap_end: Option<u32>,
    rtt: Rtt,
    unsent: Option<(u8, Vec<u8>)>,
    ack_pending: bool,
    local_retry: Option<Instant>,
    local_delay: Duration,
    trim_at: Option<Instant>,
    established: bool,
    member_fin: bool,
    lan_fin: bool,
    flights: VecDeque<Flight>,
    to_lan: VecDeque<u8>,
    lan_write_closed: bool,
    reset: bool,
    idle: Instant,
}

impl<'a> TcpBridge<'a> {
    fn new(flow: &'a FlowContext, syn: &TcpSegment, iss: u32) -> Self {
        let mss = flow.member_mss();
        Self {
            flow,
            peer_iss: syn.seq,
            peer_window: syn.window,
            // No MSS option on an IPv4 SYN means the default MSS is 536.
            send_mss: usize::from(mss.min(syn.mss.unwrap_or(536))),
            rcv_nxt: syn.seq.wrapping_add(1),
            snd_una: iss,
            snd_nxt: iss,
            duplicate_acks: 0,
            data_acked: 0,
            gap_end: None,
            rtt: Rtt::default(),
            unsent: None,
            ack_pending: false,
            local_retry: None,
            local_delay: LOCAL_RETRY,
            trim_at: None,
            established: false,
            member_fin: false,
            lan_fin: false,
            flights: VecDeque::new(),
            to_lan: VecDeque::new(),
            lan_write_closed: false,
            reset: false,
            idle: flow.clock.now() + L3_TCP_HANDSHAKE,
        }
    }

    fn emit(&self, seq: u32, flags: u8, data: &[u8]) -> Admission {
        self.emit_with_credit(seq, flags, data, None)
    }

    fn emit_with_credit(
        &self,
        seq: u32,
        flags: u8,
        data: &[u8],
        credit: ReplyCredit<'_>,
    ) -> Admission {
        self.flow.reply_tcp(
            TcpHeader {
                seq,
                ack: self.rcv_nxt,
                flags,
                window: self.window(),
                mss: (flags & TCP_SYN != 0).then(|| self.flow.member_mss()),
            },
            data,
            credit,
        )
    }

    fn retry_local(&mut self) {
        if self.local_retry.is_none() {
            self.local_retry = Some(Instant::now() + self.local_delay);
            self.local_delay = (self.local_delay * 2).min(Duration::from_millis(100));
        }
    }

    fn ack(&mut self) {
        if self.ack_pending {
            return;
        }
        match self.emit(self.snd_nxt, TCP_ACK, &[]) {
            Admission::Accepted => self.local_delay = LOCAL_RETRY,
            Admission::Revoked => self.reset = true,
            Admission::Backpressured | Admission::Reconfirm => {
                self.ack_pending = true;
                self.retry_local();
            }
        }
    }

    fn window(&self) -> u16 {
        if self.member_fin {
            0
        } else {
            (TCP_BUFFER - self.to_lan.len()) as u16
        }
    }

    fn send_new(&mut self, flags: u8, payload: Vec<u8>) {
        self.send_with_credit(flags, payload, None);
    }

    fn send_with_credit(&mut self, flags: u8, payload: Vec<u8>, credit: ReplyCredit<'_>) {
        let seq = self.snd_nxt;
        match self.emit_with_credit(seq, flags, &payload, credit) {
            Admission::Revoked => {
                self.reset = true;
                return;
            }
            Admission::Backpressured | Admission::Reconfirm => {
                self.unsent = Some((flags, payload));
                self.retry_local();
                return;
            }
            Admission::Accepted => {}
        }
        self.ack_pending = false;
        self.local_delay = LOCAL_RETRY;
        let advance = payload.len() as u32 + u32::from(flags & (TCP_SYN | TCP_FIN) != 0);
        self.snd_nxt = seq.wrapping_add(advance);
        let now = Instant::now();
        self.flights.push_back(Flight {
            seq,
            flags,
            payload,
            deadline: now + self.rtt.timeout(),
            retries: 0,
            sample_from: Some(now),
        });
    }

    fn flush_local(&mut self) {
        self.local_retry = None;
        if self.ack_pending {
            self.ack_pending = false;
            self.ack();
        }
        if self.ack_pending || self.reset {
            return;
        }
        if let Some((flags, mut payload)) = self.unsent.take() {
            // A member window can shrink while waiting for downstream credit.
            let credit = self.credit();
            if flags & TCP_SYN == 0 && (credit == 0 || self.flights.len() >= MAX_FLIGHTS) {
                self.unsent = Some((flags, payload));
                return;
            }
            if payload.len() > credit {
                let tail = payload.split_off(credit);
                self.send_new(flags, payload);
                if let Some((_, head)) = &mut self.unsent {
                    head.extend(tail);
                } else {
                    self.unsent = Some((flags, tail));
                }
            } else {
                self.send_new(flags, payload);
            }
        }
    }

    fn retransmit(&mut self) -> io::Result<()> {
        let Some(flight) = self.flights.front() else {
            // A duplicate SYN while its first reply still awaits local credit.
            return Ok(());
        };
        if flight.retries >= TCP_MAX_RETRIES {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "member did not ACK TCP segment",
            ));
        }
        let status = self.emit(flight.seq, flight.flags, &flight.payload);
        let flight = self.flights.front_mut().unwrap();
        match status {
            Admission::Accepted => {
                self.local_delay = LOCAL_RETRY;
                flight.sample_from = None;
                flight.retries += 1;
                let delay = self.rtt.timeout() * (1 << flight.retries.min(3));
                flight.deadline = Instant::now() + delay.min(TCP_RETRY * 8);
                self.ack_pending = false;
            }
            Admission::Backpressured | Admission::Reconfirm => {
                flight.deadline = Instant::now() + self.local_delay;
                self.local_delay = (self.local_delay * 2).min(Duration::from_millis(100));
            }
            Admission::Revoked => self.reset = true,
        }
        Ok(())
    }

    fn slide(&mut self, ack: u32) {
        let mut bytes = ack.wrapping_sub(self.snd_una) as usize;
        let mut sample = None;
        let mut ambiguous = false;
        while bytes != 0 {
            let flight = self.flights.front_mut().unwrap();
            let span = flight.payload.len() + usize::from(flight.flags & (TCP_SYN | TCP_FIN) != 0);
            self.data_acked = self
                .data_acked
                .saturating_add(bytes.min(flight.payload.len()) as u16);
            ambiguous |= flight.sample_from.is_none();
            sample = flight.sample_from.take();
            if bytes < span {
                // SYN and FIN always occupy their own segment.
                flight.payload.drain(..bytes);
                flight.seq = ack;
                break;
            }
            bytes -= span;
            self.flights.pop_front();
        }
        if !ambiguous && let Some(sent) = sample {
            self.rtt.observe(sent.elapsed());
        }
        if let Some(head) = self.flights.front_mut() {
            head.deadline = Instant::now() + self.rtt.timeout();
            head.retries = 0;
        }
        self.snd_una = ack;
        self.duplicate_acks = 0;
    }

    fn wrote_to_lan(&mut self, written: usize) {
        let reopen = self.window() == 0 && !self.member_fin;
        self.to_lan.drain(..written);
        if self.to_lan.len() <= TRIM_THRESHOLD && self.to_lan.capacity() > LARGE_QUEUE {
            self.trim_at
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
        }
        if reopen {
            self.ack();
        }
    }

    fn trim_queue(&mut self) {
        self.trim_at = None;
        let small = self.to_lan.drain(..).collect();
        let large = std::mem::replace(&mut self.to_lan, small);
        let mut pool = LAN_BUFFERS.lock().unwrap();
        if pool.len() < 8 && large.capacity() <= TCP_BUFFER + 1 {
            pool.push(large);
        }
    }

    fn credit(&self) -> usize {
        let outstanding = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        usize::from(self.peer_window).saturating_sub(outstanding)
    }

    fn read_credit(&self) -> usize {
        if !self.established
            || self.lan_fin
            || self.flights.len() >= MAX_FLIGHTS
            || self.unsent.is_some()
            || self.ack_pending
        {
            return 0;
        }
        self.credit().min(self.send_mss)
    }

    fn read_limit(&self) -> usize {
        let limit = self.read_credit();
        if limit == 0 {
            return 0;
        }
        let Some(sink) = &self.flow.downstream else {
            return limit;
        };
        let Some(meta) = self.flow.live_meta() else {
            return 0;
        };
        let budget = sink.datagram_budget(&meta);
        tcp_read_cap(limit, budget, self.flow.meta.via6_peer_src.is_some())
    }

    fn activity(&mut self, was_closing: bool) {
        if !was_closing {
            let limit = if self.member_fin && self.lan_fin {
                L3_TCP_CLOSING
            } else {
                TCP_SNAT_IDLE_TIMEOUT
            };
            self.idle = self.flow.clock.now() + limit;
        }
    }

    fn receive(&mut self, segment: TcpSegment) -> io::Result<()> {
        if segment.has(TCP_SYN) {
            if !self.established && segment.is_initial_syn() && segment.seq == self.peer_iss {
                self.retransmit()?;
            }
            return Ok(());
        }
        let acked = segment.ack.wrapping_sub(self.snd_una);
        let outstanding = self.snd_nxt.wrapping_sub(self.snd_una);
        if segment.has(TCP_RST) {
            self.reset = !segment.has(TCP_FIN)
                && segment.seq == self.rcv_nxt
                && (!segment.has(TCP_ACK) || acked <= outstanding);
            return Ok(());
        }
        let closing = self.member_fin && self.lan_fin;
        if !segment.has(TCP_ACK) || (!self.established && outstanding == 0) {
            return Ok(());
        }
        let stale = acked > outstanding;
        if stale {
            // A later in-window segment advanced the opposite ACK first.
            // Only a contiguous fill inside that observed gap is eligible.
            let behind = self.snd_una.wrapping_sub(segment.ack);
            if !self.established
                || self.member_fin
                || self.lan_fin
                || segment.flags & !(TCP_ACK | TCP_PSH) != 0
                || segment.payload.is_empty()
                || segment.seq != self.rcv_nxt
                || !(1..=u32::from(self.data_acked)).contains(&behind)
                || !self.gap_end.is_some_and(|end| {
                    segment.payload.len() <= end.wrapping_sub(self.rcv_nxt) as usize
                })
            {
                return Ok(());
            }
        }
        if self.established
            && segment.seq == self.rcv_nxt.wrapping_sub(1)
            && !segment.has(TCP_FIN)
            && segment.payload.len() <= 1
        {
            if acked != 0 {
                self.slide(segment.ack);
            }
            self.peer_window = segment.window;
            self.ack();
            self.activity(closing);
            return Ok(());
        }
        let fin = segment.has(TCP_FIN);
        // Retransmission boundaries may change. Skip an already accepted prefix,
        // never append it twice; gaps and fully old segments only elicit an ACK.
        let skip = self.rcv_nxt.wrapping_sub(segment.seq) as usize;
        let span = segment.payload.len() + usize::from(fin);
        let ahead = segment.seq.wrapping_sub(self.rcv_nxt) as usize;
        if self.established
            && !self.member_fin
            && !self.lan_fin
            && !stale
            && segment.flags & !(TCP_ACK | TCP_PSH) == 0
            && span != 0
            && ahead > 0
            && ahead.saturating_add(span) <= usize::from(self.window())
        {
            // Record the hole, not the suffix: the spec still requires
            // in-order upload acceptance and cumulative confirmation only.
            if self
                .gap_end
                .is_none_or(|end| ahead > end.wrapping_sub(self.rcv_nxt) as usize)
            {
                self.gap_end = Some(segment.seq);
            }
            if acked != 0 {
                self.slide(segment.ack);
                self.peer_window = segment.window;
            }
            self.ack();
            return Ok(());
        }
        if skip > span || (span != 0 && skip == span) || span - skip > usize::from(self.window()) {
            self.ack();
            return Ok(());
        }
        if !self.established && acked != outstanding {
            return Ok(());
        }

        self.established = true;
        if !stale {
            self.peer_window_update(&segment, acked, outstanding, span)?;
        }
        if span != 0 {
            let data = &segment.payload[skip..];
            if self.to_lan.capacity() <= LARGE_QUEUE
                && self.to_lan.len() + data.len() > LARGE_QUEUE
                && let Some(mut large) = LAN_BUFFERS.lock().unwrap().pop()
            {
                large.append(&mut self.to_lan);
                self.to_lan = large;
            }
            self.to_lan.extend(data);
            if self.to_lan.len() > TRIM_THRESHOLD {
                self.trim_at = None;
            }
            let advance = (span - skip) as u32;
            if self
                .gap_end
                .is_some_and(|end| advance >= end.wrapping_sub(self.rcv_nxt))
            {
                self.gap_end = None;
            }
            self.rcv_nxt = self.rcv_nxt.wrapping_add(advance);
            self.member_fin |= fin;
            self.ack();
        }
        if !stale {
            self.activity(closing);
        }
        Ok(())
    }

    fn peer_window_update(
        &mut self,
        segment: &TcpSegment,
        acked: u32,
        outstanding: u32,
        span: usize,
    ) -> io::Result<()> {
        if acked != 0 {
            self.slide(segment.ack);
        } else if outstanding != 0 && span == 0 && segment.window == self.peer_window {
            self.duplicate_acks = self.duplicate_acks.saturating_add(1);
            if self.duplicate_acks == 3 {
                self.retransmit()?;
            }
        } else {
            self.duplicate_acks = 0;
        }
        self.peer_window = segment.window;
        Ok(())
    }

    async fn run(&mut self, stream: TcpStream, mut inbox: Inbox) -> io::Result<()> {
        let (read, mut write) = stream.into_split();
        let flow = self.flow;
        let mut probe_at = None;
        let mut probe_delay = TCP_RETRY;
        let mut peek = [0; 1];
        self.idle = self.flow.clock.now() + L3_TCP_HANDSHAKE;
        self.send_new(TCP_SYN | TCP_ACK, Vec::new());
        loop {
            if self.reset || self.flow.clock.now() >= self.idle {
                return Ok(());
            }
            if self.member_fin && self.to_lan.is_empty() && !self.lan_write_closed {
                self.flow.submit(write.shutdown()).await?;
                self.lan_write_closed = true;
            }
            if self.unsent.is_some()
                && self.local_retry.is_none()
                && self.credit() != 0
                && self.flights.len() < MAX_FLIGHTS
            {
                self.flush_local();
                continue;
            }
            if self.lan_write_closed
                && self.lan_fin
                && self.flights.is_empty()
                && self.unsent.is_none()
                && !self.ack_pending
            {
                return Ok(());
            }
            let can_read = self.read_credit() != 0;
            let pending = self.to_lan.as_slices().0;
            let deadline = self.flights.front().map(|flight| flight.deadline);
            let probing = self.established
                && (!self.lan_fin || self.unsent.is_some())
                && deadline.is_none()
                && self.peer_window == 0;
            if !probing {
                probe_at = None;
                probe_delay = TCP_RETRY;
            } else if self.unsent.is_some() && probe_at.is_none() {
                probe_at = Some(Instant::now() + probe_delay);
            }
            let wake = [deadline, probe_at, self.local_retry, self.trim_at]
                .into_iter()
                .flatten()
                .min();
            tokio::select! {
                _ = self.flow.clock.wait_until(self.idle) => return Ok(()),
                _ = sleep_until(wake.unwrap_or(self.idle)), if wake.is_some() => {
                    let now = Instant::now();
                    if self.trim_at.is_some_and(|at| at <= now) {
                        self.trim_queue();
                    }
                    if deadline.is_some_and(|at| at <= now) {
                        self.retransmit()?;
                    }
                    if self.local_retry.is_some_and(|at| at <= now) {
                        self.flush_local();
                    }
                    if probe_at.is_some_and(|at| at <= now) && self.flights.is_empty() {
                        self.emit(self.snd_nxt.wrapping_sub(1), TCP_ACK, &[]);
                        probe_delay = (probe_delay * 2).min(Duration::from_secs(30));
                        probe_at = Some(now + probe_delay);
                    }
                }
                demand = read.as_ref().peek(&mut peek), if probing && probe_at.is_none() => {
                    demand?; // Both data and EOF need send credit.
                    probe_at = Some(Instant::now() + probe_delay);
                }
                next = self.flow.next(&mut inbox) => {
                    let Some(Outbound::Tcp(segment)) = next else { return Ok(()) };
                    if self.flow.clock.now() >= self.idle { return Ok(()); }
                    self.receive(segment)?;
                }
                result = self.flow.submit(write.write(pending)), if !pending.is_empty() => {
                    let written = result?;
                    if written == 0 {
                        return Err(io::Error::new(io::ErrorKind::WriteZero, "LAN TCP write returned zero"));
                    }
                    self.wrote_to_lan(written);
                }
                result = async {
                    read.readable().await?;
                    let limit = self.read_limit();
                    if limit == 0 {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    // Reserve only after readiness, and keep the permit until
                    // publication. A false positive returns it without a read.
                    let credit = if flow.downstream.is_none() {
                        Some(flow.reply_tx.reserve().await.map_err(|_| io::ErrorKind::BrokenPipe)?)
                    } else {
                        None
                    };
                    let mut payload = vec![0; limit];
                    let len = read.try_read(&mut payload)?;
                    payload.truncate(len);
                    Ok::<_, io::Error>((payload, credit))
                }, if can_read => {
                    let (payload, credit) = match result {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                        result => result?,
                    };
                    if self.flow.clock.now() >= self.idle { return Ok(()); }
                    let flags = if payload.is_empty() {
                        self.lan_fin = true;
                        TCP_FIN | TCP_ACK
                    } else {
                        TCP_PSH | TCP_ACK
                    };
                    self.send_with_credit(flags, payload, credit);
                    self.activity(false);
                }
            }
        }
    }
}

impl FlowContext {
    fn reply_tcp(&self, header: TcpHeader, payload: &[u8], credit: ReplyCredit<'_>) -> Admission {
        let mut buf = [0; TCP_HEADER + 4];
        self.transport_reply(header.write(self.reply_ports(), &mut buf), payload, credit)
    }

    async fn run_tcp(&self, syn: TcpSegment, mut inbox: Inbox) -> io::Result<()> {
        let iss = rand::random();
        let mut bridge = TcpBridge::new(self, &syn, iss);
        let connect = timeout(TCP_CONNECT_TIMEOUT, async {
            let (socket, dst) = self.transport_socket(Type::STREAM, Protocol::TCP).await?;
            socket.set_tcp_nodelay(true)?;
            self.submit(TcpSocket::from_std_stream(socket.into()).connect(dst.into()))
                .await
        });
        tokio::pin!(connect);
        let result = loop {
            tokio::select! {
                result = &mut connect => break result,
                next = self.next(&mut inbox) => match next {
                    Some(Outbound::Tcp(seg)) if seg.seq == bridge.rcv_nxt
                        && seg.flags & (TCP_SYN | TCP_FIN | TCP_RST | TCP_ACK) == TCP_RST =>
                        return Ok(()),
                    Some(_) => {} // No SYN-ACK has been sent yet.
                    None => return Ok(()),
                }
            }
        };
        let stream = match result.map_err(io::Error::from).and_then(|stream| stream) {
            Ok(stream) => stream,
            Err(error) => {
                self.reply_tcp(
                    TcpHeader {
                        seq: 0,
                        ack: bridge.rcv_nxt,
                        flags: TCP_RST | TCP_ACK,
                        window: 0,
                        mss: None,
                    },
                    &[],
                    None,
                );
                return Err(error);
            }
        };
        let result = bridge.run(stream, inbox).await;
        if result.is_err() {
            let seq = if bridge.established {
                bridge.snd_una
            } else {
                bridge.snd_nxt
            };
            bridge.emit(seq, TCP_RST | TCP_ACK, &[]);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_core::virtual_network::{
        ip_pool::decode_via6,
        packet::{parse_unicast_l3_packet, transport_checksum_v6},
    };
    use p2panda_core::SigningKey;
    use tokio::{io::AsyncReadExt, net::TcpListener, task::yield_now};

    const WAIT: Duration = Duration::from_secs(3);
    const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
    const LAN: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 10);
    const LAN_SOURCE: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 20);
    const VIP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 5);
    const MEMBER_PORT: u16 = 12345;
    const MEMBER_ISS: u32 = u32::MAX - 2; // The first data packet crosses the wrap.

    fn pool() -> VirtualNetworkPool {
        VirtualNetworkPool {
            ipv4: "100.64.0.0/10".parse().unwrap(),
            ipv6_ula: "fd12:3456:789a::/48".parse().unwrap(),
        }
    }

    fn binding() -> LanInterfaceBinding {
        LanInterfaceBinding {
            local_ip: LAN_SOURCE,
            interface_name: "test-lan".into(),
            interface_index: 42,
            subnet: "198.18.0.0/24".parse().unwrap(),
            android: None,
        }
    }

    fn meta(proto: VnProto, dst_port: Option<u16>) -> SnatFlowMeta {
        SnatFlowMeta {
            peer: SigningKey::generate().verifying_key(),
            route_id: "office".into(),
            site_id: 7,
            via6_peer_src: None,
            dst_ipv4: LAN,
            proto,
            dst_port,
            offer_id: Hash::digest(b"office offer"),
            session_generation: 17,
        }
    }

    fn forwarder() -> (LanForwarder, mpsc::Receiver<LanReplyPacket>) {
        let (send, receive) = mpsc::channel(16);
        (LanForwarder::new(send, pool(), true), receive)
    }

    async fn receive_reply(
        receiver: &mut mpsc::Receiver<LanReplyPacket>,
        meta: &SnatFlowMeta,
    ) -> Vec<u8> {
        let reply = timeout(WAIT, receiver.recv())
            .await
            .expect("no forwarded reply")
            .unwrap();
        assert_eq!(&reply.meta, meta);
        reply.inner_ip_packet
    }

    fn check_v4(packet: &[u8], proto: VnProto) {
        assert_eq!(&packet[12..16], &LAN.octets());
        assert_eq!(&packet[16..20], &VIP.octets());
        assert_eq!(usize::from(read_u16(packet, 2)), packet.len());
        assert_eq!(packet[9], proto as u8);
        assert_eq!(ipv4_header_checksum(&packet[..IPV4_HEADER]), 0);
        let segment = &packet[IPV4_HEADER..];
        let checksum = if proto == VnProto::Icmp {
            ipv4_header_checksum(segment)
        } else {
            transport_checksum_v4(LAN, VIP, proto as u8, segment)
        };
        assert_eq!(checksum, 0);
    }

    fn check_via6(packet: &[u8], meta: &SnatFlowMeta, next: u8) {
        let parsed = parse_unicast_l3_packet(packet).unwrap();
        let IpAddr::V6(src) = parsed.src else {
            panic!("IPv6 reply expected")
        };
        let dst = meta.via6_peer_src.unwrap();
        assert_eq!(decode_via6(&pool(), src), Some((meta.site_id, LAN)));
        assert_eq!(parsed.dst, IpAddr::V6(dst));
        assert_eq!(packet[6], next);
        assert_eq!(
            transport_checksum_v6(src, dst, next, &packet[IPV6_HEADER..]),
            0
        );
    }

    fn outbound_udp(
        forwarder: &LanForwarder,
        meta: &SnatFlowMeta,
        payload: &[u8],
    ) -> io::Result<()> {
        let packet = ipv4_packet(
            VIP,
            LAN,
            VnProto::Udp,
            udp_segment((MEMBER_PORT, meta.dst_port.unwrap()), payload),
        );
        forwarder.handle_outbound_from_member(meta.clone(), &packet, &binding(), &BTreeSet::new())
    }

    fn outbound_tcp(
        forwarder: &LanForwarder,
        meta: &SnatFlowMeta,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) {
        let segment = TcpHeader {
            seq,
            ack,
            flags,
            window: u16::MAX,
            mss: (flags == TCP_SYN).then_some(1200),
        }
        .encode((MEMBER_PORT, meta.dst_port.unwrap()), data);
        let packet = ipv4_packet(VIP, LAN, VnProto::Tcp, segment);
        forwarder
            .handle_outbound_from_member(meta.clone(), &packet, &binding(), &BTreeSet::new())
            .unwrap();
    }

    async fn receive_tcp(
        receiver: &mut mpsc::Receiver<LanReplyPacket>,
        meta: &SnatFlowMeta,
    ) -> TcpSegment {
        let packet = receive_reply(receiver, meta).await;
        check_v4(&packet, VnProto::Tcp);
        assert_eq!(read_u16(&packet, IPV4_HEADER), meta.dst_port.unwrap());
        assert_eq!(read_u16(&packet, IPV4_HEADER + 2), MEMBER_PORT);
        TcpSegment::parse(&packet[IPV4_HEADER..])
    }

    async fn establish_tcp(
        forwarder: &LanForwarder,
        receiver: &mut mpsc::Receiver<LanReplyPacket>,
        listener: &TcpListener,
        meta: &SnatFlowMeta,
    ) -> (TcpStream, u32, u32) {
        outbound_tcp(forwarder, meta, MEMBER_ISS, 0, TCP_SYN, &[]);
        let (lan, from) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert_eq!(from.ip(), IpAddr::V4(LOOPBACK));
        let reply = receive_tcp(receiver, meta).await;
        let member_next = MEMBER_ISS.wrapping_add(1);
        assert_eq!(reply.flags, TCP_SYN | TCP_ACK);
        assert_eq!(reply.ack, member_next);
        assert_eq!(reply.mss, Some(TCP_MSS_V4));
        let provider_next = reply.seq.wrapping_add(1);
        outbound_tcp(forwarder, meta, member_next, provider_next, TCP_ACK, &[]);
        (lan, member_next, provider_next)
    }

    fn test_segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> TcpSegment {
        TcpSegment {
            seq,
            ack,
            flags,
            window: u16::MAX,
            mss: Some(TCP_MSS_V4),
            payload: payload.to_vec(),
        }
    }

    fn bridge_context(forwarder: &LanForwarder) -> FlowContext {
        let binding = binding();
        let meta = meta(VnProto::Tcp, Some(445));
        let key = FlowKey {
            peer: meta.peer,
            offer_id: meta.offer_id,
            via6_peer_src: None,
            src: VIP,
            dst: LAN,
            transport: TransportKey::Tcp {
                src: MEMBER_PORT,
                dst: 445,
            },
        };
        let gate = Arc::new(Mutex::new(Some(meta.session_generation)));
        forwarder
            .state
            .write()
            .unwrap()
            .flows
            .entry(key.peer)
            .or_default()
            .insert(
                key.clone(),
                Flow {
                    generation: 1,
                    meta: meta.clone(),
                    binding: binding.clone(),
                    gate: gate.clone(),
                    bytes: None,
                    cancel: CancellationToken::new(),
                    inbox: mpsc::channel(1).0,
                },
            );
        FlowContext {
            gate,
            downstream: forwarder.downstream.clone(),
            #[cfg(target_os = "android")]
            vpn: 0,
            #[cfg(target_os = "android")]
            permits: None,
            clock: forwarder.clock.clone(),
            key,
            generation: 1,
            state: Arc::downgrade(&forwarder.state),
            meta,
            binding,
            pool: pool(),
            reply_tx: forwarder.reply_tx.clone(),
            allow_loopback_lan: true,
            echo_target: None,
        }
    }

    #[tokio::test]
    async fn refused_handoff_charges_nothing_and_retries_the_current_ack_only() {
        let (tx, mut rx) = mpsc::channel(1);
        let forwarder = LanForwarder::new(tx, pool(), true);
        let ctx = bridge_context(&forwarder);
        let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
        let mut bridge = TcpBridge::new(&ctx, &syn, 42);
        let blocked = ctx.reply_tx.reserve().await.unwrap();
        bridge.send_new(TCP_SYN | TCP_ACK, Vec::new());
        assert!(bridge.flights.is_empty());
        assert_eq!(bridge.snd_nxt, 42);
        bridge
            .receive(test_segment(bridge.rcv_nxt, 42, TCP_ACK, &[]))
            .unwrap();
        assert!(!bridge.established);
        drop(blocked);
        bridge.flush_local();
        assert_eq!(bridge.snd_nxt, 43);
        let member = bridge.rcv_nxt;
        bridge
            .receive(test_segment(member, 43, TCP_ACK, &[]))
            .unwrap();
        bridge.send_new(TCP_PSH | TCP_ACK, b"retained".to_vec());
        assert!(bridge.flights.is_empty());
        assert_eq!(bridge.snd_nxt, 43);
        assert_eq!(bridge.read_limit(), 0);
        for data in [b"a", b"b"] {
            bridge
                .receive(test_segment(bridge.rcv_nxt, 43, TCP_ACK, data))
                .unwrap();
        }
        assert!(bridge.ack_pending);
        assert_eq!(
            receive_tcp(&mut rx, &ctx.meta).await.flags,
            TCP_SYN | TCP_ACK
        );
        bridge.flush_local();
        assert_eq!(
            receive_tcp(&mut rx, &ctx.meta).await.ack,
            member.wrapping_add(2)
        );
        assert!(bridge.flights.is_empty());
        bridge.flush_local();
        assert_eq!(bridge.flights.len(), 1);
        bridge.retransmit().unwrap();
        assert_eq!(bridge.flights[0].retries, 0);
        assert_eq!(receive_tcp(&mut rx, &ctx.meta).await.payload, b"retained");
        assert_eq!(forwarder.revoke_flows(|_| true), 1);
        bridge.retransmit().unwrap();
        assert!(bridge.reset);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn budget_caps_only_new_data_and_scheduler_refusal_keeps_sequence_space_free() {
        struct Sink(usize);
        impl TcpDownstream for Sink {
            fn datagram_budget(&self, _: &SnatFlowMeta) -> usize {
                self.0
            }
            fn try_enqueue(&self, _: &LanReplyPacket) -> Admission {
                Admission::Backpressured
            }
        }
        for (budget, v4, v6) in [(1200, 1148, 1128), (1272, 1220, 1200)] {
            for (via6, expected) in [(false, v4), (true, v6)] {
                let (mut forwarder, _rx) = forwarder();
                forwarder.downstream = Some(Arc::new(Sink(budget)));
                let mut ctx = bridge_context(&forwarder);
                if via6 {
                    ctx.meta.via6_peer_src = Some("fd12:3456:789a:1::5".parse().unwrap());
                }
                let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
                let mut b = TcpBridge::new(&ctx, &syn, 42);
                b.established = true;
                assert_eq!(b.read_limit(), expected);
                b.send_new(TCP_PSH | TCP_ACK, vec![1; expected]);
                assert_eq!(b.snd_nxt, 42);
                assert!(b.flights.is_empty());
                assert_eq!(b.unsent.as_ref().unwrap().1.len(), expected);
            }
        }
    }

    #[test]
    fn stale_ack_only_fills_an_observed_gap_without_moving_credit_or_idle() {
        for reordered in [false, true] {
            let (forwarder, _rx) = forwarder();
            let ctx = bridge_context(&forwarder);
            ctx.clock.advance(Duration::ZERO);
            let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
            let mut b = TcpBridge::new(&ctx, &syn, u32::MAX - 2);
            b.send_new(TCP_SYN | TCP_ACK, Vec::new());
            let start = b.rcv_nxt;
            let old = b.snd_nxt;
            b.receive(test_segment(start, old, TCP_ACK, &[])).unwrap();
            b.send_new(TCP_ACK, b"wire".to_vec());
            let end = b.snd_nxt;
            let later = || {
                let mut data = test_segment(start.wrapping_add(4), end, TCP_ACK, b"B");
                data.window = 71;
                data
            };
            let deadline = b.idle;
            ctx.clock.advance(Duration::from_secs(1));
            if reordered {
                b.receive(later()).unwrap();
                assert!(b.to_lan.is_empty());
                assert_eq!((b.snd_una, b.peer_window), (end, 71));
                for ack in [end.wrapping_add(1), old.wrapping_sub(1)] {
                    b.receive(test_segment(start, ack, TCP_ACK, b"fake"))
                        .unwrap();
                }
                b.receive(test_segment(start, old, TCP_FIN | TCP_ACK, &[]))
                    .unwrap();
                assert!(!b.member_fin && b.to_lan.is_empty());
            }
            b.receive(test_segment(start, old, TCP_PSH | TCP_ACK, b"fill"))
                .unwrap();
            if reordered {
                assert_eq!((b.snd_una, b.peer_window, b.idle), (end, 71, deadline));
            }
            b.receive(later()).unwrap();
            assert!(b.to_lan.iter().copied().eq(b"fillB".iter().copied()));
            assert_eq!(b.snd_una, end);
        }
    }

    #[tokio::test]
    async fn abort_at_confirmed_upload_edge_releases_silent_socket_and_permits() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut rx) = forwarder();
        let meta = meta(VnProto::Tcp, Some(listener.local_addr().unwrap().port()));
        let (mut lan, member, ack) = establish_tcp(&forwarder, &mut rx, &listener, &meta).await;
        outbound_tcp(&forwarder, &meta, member, ack, TCP_ACK, b"data");
        let edge = member.wrapping_add(4);
        outbound_tcp(
            &forwarder,
            &meta,
            edge.wrapping_add(1),
            ack,
            TCP_RST | TCP_ACK,
            &[],
        );
        let mut bytes = [0; 4];
        timeout(WAIT, lan.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"data");
        assert_eq!(receive_tcp(&mut rx, &meta).await.ack, edge);
        outbound_tcp(&forwarder, &meta, edge, ack, TCP_RST | TCP_ACK, &[]);
        let _slots = timeout(WAIT, forwarder.slots.acquire_many(MAX_SNAT_FLOWS as u32))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(forwarder.active_flow_count(), 0);
        assert_eq!(
            timeout(WAIT, lan.read(&mut bytes)).await.unwrap().unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn persist_waits_for_lan_demand_then_recovers_without_consuming_the_probe_byte() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut rx) = forwarder();
        let meta = meta(VnProto::Tcp, Some(listener.local_addr().unwrap().port()));
        let (mut lan, member, ack) = establish_tcp(&forwarder, &mut rx, &listener, &meta).await;
        let closed = TcpHeader {
            seq: member,
            ack,
            flags: TCP_ACK,
            window: 0,
            mss: None,
        }
        .encode((MEMBER_PORT, meta.dst_port.unwrap()), &[]);
        let packet = ipv4_packet(VIP, LAN, VnProto::Tcp, closed);
        forwarder
            .handle_outbound_from_member(meta.clone(), &packet, &binding(), &BTreeSet::new())
            .unwrap();
        assert!(timeout(TCP_RETRY * 2, rx.recv()).await.is_err());
        lan.write_all(b"x").await.unwrap();
        let probe = receive_tcp(&mut rx, &meta).await;
        assert_eq!(probe.seq, ack.wrapping_sub(1));
        assert!(probe.payload.is_empty());
        outbound_tcp(&forwarder, &meta, member, ack, TCP_ACK, &[]);
        assert_eq!(receive_tcp(&mut rx, &meta).await.payload, b"x");
    }

    #[tokio::test]
    async fn cumulative_ack_slides_across_segments_and_retransmits_only_the_missing_suffix() {
        let (forwarder, mut rx) = forwarder();
        let ctx = bridge_context(&forwarder);
        let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
        let mut b = TcpBridge::new(&ctx, &syn, u32::MAX - 4000);
        b.send_new(TCP_SYN | TCP_ACK, Vec::new());
        let reply = receive_tcp(&mut rx, &ctx.meta).await;
        assert_eq!(reply.window, u16::MAX);
        let start = b.snd_nxt;
        let member = b.rcv_nxt;
        b.receive(test_segment(member, start, TCP_ACK, &[]))
            .unwrap();

        let mss = usize::from(TCP_MSS_V4);
        let bytes: Vec<_> = (0..8 * mss).map(|i| (i % 251) as u8).collect();
        let mut received = Vec::new();
        for data in bytes.chunks(mss) {
            assert_eq!(b.read_limit(), mss);
            b.send_new(TCP_PSH | TCP_ACK, data.to_vec());
            let segment = receive_tcp(&mut rx, &ctx.meta).await;
            assert_eq!(segment.seq, start.wrapping_add(received.len() as u32));
            received.extend(segment.payload);
        }
        assert_eq!(received, bytes);
        assert_eq!(b.flights.len(), 8);
        let offset = 3 * mss + 17;
        let ack = start.wrapping_add(offset as u32);
        b.receive(test_segment(member, ack, TCP_ACK, &[])).unwrap();
        assert_eq!(b.flights.len(), 5);
        // Neither a reordered older ACK nor a future ACK releases any bytes.
        for invalid in [start, b.snd_nxt.wrapping_add(1)] {
            b.receive(test_segment(member, invalid, TCP_ACK, &[]))
                .unwrap();
        }
        for _ in 0..3 {
            b.receive(test_segment(member, ack, TCP_ACK, &[])).unwrap();
        }
        let retry = receive_tcp(&mut rx, &ctx.meta).await;
        assert_eq!(retry.seq, ack);
        assert_eq!(retry.payload, bytes[offset..4 * mss]);
        let mut shut = test_segment(member, b.snd_nxt, TCP_ACK, &[]);
        shut.window = 0;
        b.receive(shut).unwrap();
        assert!(b.flights.is_empty());
        assert_eq!(b.read_limit(), 0);
        let mut open = test_segment(member, b.snd_nxt, TCP_ACK, &[]);
        open.window = 9;
        b.receive(open).unwrap();
        assert_eq!(b.read_limit(), 9);
        b.send_new(TCP_ACK, vec![7; 6]);
        assert_eq!(b.read_limit(), 3);
    }

    #[tokio::test]
    async fn receive_queue_advertises_remaining_bytes_and_rejects_reordered_or_excess_data() {
        let (forwarder, mut rx) = forwarder();
        let ctx = bridge_context(&forwarder);
        let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
        let mut b = TcpBridge::new(&ctx, &syn, 42);
        b.send_new(TCP_SYN | TCP_ACK, Vec::new());
        receive_tcp(&mut rx, &ctx.meta).await;
        b.receive(test_segment(b.rcv_nxt, 43, TCP_ACK, &[]))
            .unwrap();
        b.receive(test_segment(b.rcv_nxt.wrapping_add(1), 43, TCP_ACK, b"gap"))
            .unwrap();
        assert_eq!(receive_tcp(&mut rx, &ctx.meta).await.ack, b.rcv_nxt);
        assert!(b.to_lan.is_empty());
        let expected: Vec<_> = (0..TCP_BUFFER).map(|i| (i % 241) as u8).collect();
        let mut accepted = 0;
        while accepted < expected.len() {
            // Overlapping retransmissions must contribute only the new suffix.
            let prefix = accepted.min(5);
            let start = accepted - prefix;
            accepted = (start + usize::from(TCP_MSS_V4)).min(expected.len());
            b.receive(test_segment(
                b.rcv_nxt.wrapping_sub(prefix as u32),
                43,
                TCP_ACK,
                &expected[start..accepted],
            ))
            .unwrap();
            let reply = receive_tcp(&mut rx, &ctx.meta).await;
            assert_eq!(reply.ack, b.rcv_nxt);
            assert_eq!(usize::from(reply.window), TCP_BUFFER - b.to_lan.len());
        }
        b.receive(test_segment(b.rcv_nxt, 43, TCP_ACK, b"excess"))
            .unwrap();
        assert_eq!(receive_tcp(&mut rx, &ctx.meta).await.window, 0);
        assert!(b.to_lan.iter().copied().eq(expected));
        b.wrote_to_lan(137);
        let reopened = receive_tcp(&mut rx, &ctx.meta).await;
        assert_eq!((reopened.ack, reopened.window), (b.rcv_nxt, 137));
        b.wrote_to_lan(b.to_lan.len() - 3);
        assert!(b.trim_at.is_some());
        let tail = b.to_lan.clone();
        b.trim_queue();
        assert_eq!(b.to_lan, tail);
        assert!(b.to_lan.capacity() <= TRIM_THRESHOLD);
    }

    #[test]
    fn only_valid_endpoint_activity_moves_the_bridge_deadline() {
        let (forwarder, _rx) = forwarder();
        let ctx = bridge_context(&forwarder);
        ctx.clock.advance(Duration::ZERO);
        let start = ctx.clock.now();
        let syn = test_segment(MEMBER_ISS, 0, TCP_SYN, &[]);
        let mut b = TcpBridge::new(&ctx, &syn, 42);
        b.send_new(TCP_SYN | TCP_ACK, Vec::new());
        ctx.clock.advance(Duration::from_secs(20));
        b.receive(test_segment(MEMBER_ISS, 0, TCP_SYN, &[]))
            .unwrap();
        assert_eq!(b.idle, start + Duration::from_secs(30));
        b.receive(test_segment(b.rcv_nxt, 43, TCP_ACK, &[]))
            .unwrap();
        let deadline = b.idle;
        ctx.clock.advance(Duration::from_secs(301));
        b.send_new(TCP_ACK, b"lost".to_vec());
        b.retransmit().unwrap();
        b.receive(test_segment(b.rcv_nxt.wrapping_add(1), 43, TCP_ACK, &[]))
            .unwrap();
        b.receive(test_segment(b.rcv_nxt, 90, TCP_ACK, &[]))
            .unwrap();
        b.receive(test_segment(b.rcv_nxt.wrapping_add(1), 43, TCP_RST, &[]))
            .unwrap();
        assert!(!b.reset);
        assert_eq!(b.idle, deadline);
        b.receive(test_segment(b.rcv_nxt.wrapping_sub(1), 43, TCP_ACK, b"x"))
            .unwrap();
        assert_eq!(b.idle, ctx.clock.now() + Duration::from_secs(7440));
        b.receive(test_segment(b.rcv_nxt, 47, TCP_FIN | TCP_ACK, &[]))
            .unwrap();
        assert_eq!(b.idle, ctx.clock.now() + Duration::from_secs(7440));
        ctx.clock.advance(Duration::from_secs(301));
        b.lan_fin = true;
        b.send_new(TCP_FIN | TCP_ACK, Vec::new());
        b.activity(false);
        let close = ctx.clock.now() + Duration::from_secs(15);
        ctx.clock.advance(Duration::from_secs(14));
        b.receive(test_segment(b.rcv_nxt, 47, TCP_ACK, &[]))
            .unwrap();
        assert_eq!(b.idle, close);
    }

    #[test]
    fn rejects_destinations_on_any_provider_interface_even_with_loopback_test_hook() {
        let (forwarder, _receiver) = forwarder();
        let meta = meta(VnProto::Udp, Some(445));
        for local_ip in [LAN_SOURCE, LAN] {
            let mut meta = meta.clone();
            meta.dst_ipv4 = local_ip;
            let packet = ipv4_packet(
                VIP,
                local_ip,
                VnProto::Udp,
                udp_segment((MEMBER_PORT, 445), b"blocked"),
            );
            // On the pinned NIC it's rejected even if the inventory is empty;
            // otherwise the address could belong to a second provider interface.
            let inventory = if local_ip == LAN_SOURCE {
                BTreeSet::new()
            } else {
                BTreeSet::from([IpAddr::V4(LAN)])
            };
            let error = forwarder
                .handle_outbound_from_member(meta, &packet, &binding(), &inventory)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(forwarder.active_flow_count(), 0);
        }
    }

    #[tokio::test]
    async fn snat_capacity_rejects_new_tuples_without_evicting_any_member() {
        let (forwarder, _rx) = forwarder();
        let first = meta(VnProto::Udp, Some(445));
        for group in 0..MAX_SNAT_FLOWS / MAX_SNAT_FLOWS_PER_PEER {
            let mut member = if group == 0 {
                first.clone()
            } else {
                meta(VnProto::Udp, Some(445))
            };
            for i in 0..MAX_SNAT_FLOWS_PER_PEER {
                member.dst_port = Some(445 + i as u16);
                outbound_udp(&forwarder, &member, b"open").unwrap();
            }
            member.dst_port = Some(444);
            assert_eq!(
                outbound_udp(&forwarder, &member, b"over quota")
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
        }
        let other = meta(VnProto::Udp, Some(445));
        assert_eq!(
            outbound_udp(&forwarder, &other, b"full")
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(forwarder.active_flow_count(), MAX_SNAT_FLOWS);
        outbound_udp(&forwarder, &first, b"original tuple").unwrap();
        forwarder.shutdown();
    }

    #[tokio::test]
    async fn revocation_holds_flow_capacity_until_the_worker_exits() {
        let (mut forwarder, _receiver) = forwarder();
        forwarder.slots = Arc::new(Semaphore::new(1));
        let meta = meta(VnProto::Udp, Some(445));
        outbound_udp(&forwarder, &meta, b"queued").unwrap();
        assert_eq!(forwarder.revoke_flows(|_| true), 1);
        assert_eq!(forwarder.active_flow_count(), 0);
        assert_eq!(
            outbound_udp(&forwarder, &meta, b"replacement")
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let _released = timeout(WAIT, forwarder.slots.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn pending_udp_send_allows_reverse_receive_and_rechecks_revoke() {
        let (forwarder, mut replies) = forwarder();
        let mut ctx = bridge_context(&forwarder);
        ctx.meta.proto = VnProto::Udp;
        let socket = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        socket.connect(lan.local_addr().unwrap()).await.unwrap();
        let (tx, inbox) = mpsc::channel(1);
        let stalled = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let run = ctx.udp_loop(socket, vec![1], inbox, Some((&stalled, &release)));
        let exercise = async {
            let mut buf = [0; 1];
            let (_, source) = lan.recv_from(&mut buf).await.unwrap();
            assert_eq!(buf, [1]);
            tx.send((ctx.meta.session_generation, Outbound::Udp(vec![2]), None))
                .await
                .unwrap();
            stalled.notified().await;
            lan.send_to(b"x", source).await.unwrap();
            let reply = receive_reply(&mut replies, &ctx.meta).await;
            assert_eq!(reply.last(), Some(&b'x'));
            assert_eq!(forwarder.revoke_flows(|_| true), 1);
            release.notify_one();
        };
        timeout(WAIT, async {
            let (result, ()) = tokio::join!(run, exercise);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn udp_snat_forwards_to_local_echo_server_and_translates_4via6() {
        let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let other_sender = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut receiver) = forwarder();
        let mut meta = meta(VnProto::Udp, Some(lan.local_addr().unwrap().port()));
        let mut buf = [0; 32];

        outbound_udp(&forwarder, &meta, b"IPv4").unwrap();
        let (len, from) = timeout(WAIT, lan.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from.ip(), IpAddr::V4(LOOPBACK));
        assert_eq!(&buf[..len], b"IPv4");
        lan.send_to(&buf[..len], from).await.unwrap();
        let packet = receive_reply(&mut receiver, &meta).await;
        check_v4(&packet, VnProto::Udp);
        assert_eq!(&packet[IPV4_HEADER + UDP_HEADER..], b"IPv4");

        meta.route_id = "office-via6".into();
        meta.via6_peer_src = Some("fd12:3456:789a:1::5".parse().unwrap());
        outbound_udp(&forwarder, &meta, b"4via6").unwrap();
        let (len, from) = timeout(WAIT, lan.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..len], b"4via6");
        let oversized = vec![3; usize::from(VN_MTU) - IPV6_HEADER - UDP_HEADER + 1];
        lan.send_to(&oversized, from).await.unwrap();
        other_sender.send_to(b"wrong port", from).await.unwrap();
        lan.send_to(&buf[..len], from).await.unwrap();
        let packet = receive_reply(&mut receiver, &meta).await;
        check_via6(&packet, &meta, VnProto::Udp as u8);
        let udp = &packet[IPV6_HEADER..];
        assert_eq!(read_u16(udp, 0), meta.dst_port.unwrap());
        assert_eq!(read_u16(udp, 2), MEMBER_PORT);
        assert_eq!(usize::from(read_u16(udp, 4)), udp.len());
        assert_eq!(&udp[UDP_HEADER..], b"4via6");
        assert_eq!(forwarder.state.read().unwrap().oversized_lan_replies, 1);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn lan_reader_sends_many_segments_before_the_first_member_ack() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut rx) = forwarder();
        let meta = meta(VnProto::Tcp, Some(listener.local_addr().unwrap().port()));
        let (mut lan, member, start) = establish_tcp(&forwarder, &mut rx, &listener, &meta).await;
        let data: Vec<_> = (0..8 * 1200).map(|i| (i % 251) as u8).collect();
        lan.write_all(&data).await.unwrap();
        let mut next = start;
        let mut seen = Vec::new();
        let mut segments = 0;
        while seen.len() < data.len() {
            let segment = receive_tcp(&mut rx, &meta).await;
            assert_eq!(segment.seq, next);
            assert!((1..=1200).contains(&segment.payload.len()));
            next = next.wrapping_add(segment.payload.len() as u32);
            seen.extend(segment.payload);
            segments += 1;
        }
        assert!(segments >= 8);
        assert_eq!(seen, data);
        outbound_tcp(&forwarder, &meta, member, next, TCP_ACK, &[]);
    }

    #[tokio::test]
    async fn tcp_snat_handshake_data_transfer_and_fin_over_real_tcp_listener() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut receiver) = forwarder();
        let meta = meta(VnProto::Tcp, Some(listener.local_addr().unwrap().port()));
        let (mut lan, member_next, mut provider_next) =
            establish_tcp(&forwarder, &mut receiver, &listener, &meta).await;

        outbound_tcp(
            &forwarder,
            &meta,
            member_next,
            provider_next,
            TCP_PSH | TCP_ACK,
            b"ping",
        );
        let mut data = [0; 4];
        timeout(WAIT, lan.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data, b"ping");
        let after_data = member_next.wrapping_add(data.len() as u32);
        let ack = receive_tcp(&mut receiver, &meta).await;
        assert_eq!((ack.flags, ack.ack), (TCP_ACK, after_data));

        // Retransmitting the same member sequence must not write "ping" twice.
        outbound_tcp(
            &forwarder,
            &meta,
            member_next,
            provider_next,
            TCP_PSH | TCP_ACK,
            b"ping",
        );
        let ack = receive_tcp(&mut receiver, &meta).await;
        assert_eq!((ack.flags, ack.ack), (TCP_ACK, after_data));

        lan.write_all(b"Z").await.unwrap();
        let data = receive_tcp(&mut receiver, &meta).await;
        assert_eq!(
            (data.seq, data.ack, data.flags),
            (provider_next, after_data, TCP_PSH | TCP_ACK)
        );
        assert_eq!(data.payload, b"Z");
        // Deliberately lose the ACK so the provider must retransmit the same segment.
        let retry = receive_tcp(&mut receiver, &meta).await;
        assert_eq!(
            (retry.seq, retry.ack, retry.flags, retry.payload),
            (data.seq, data.ack, data.flags, data.payload)
        );

        provider_next = provider_next.wrapping_add(1);
        outbound_tcp(
            &forwarder,
            &meta,
            after_data,
            provider_next,
            TCP_FIN | TCP_ACK,
            &[],
        );
        let ack = receive_tcp(&mut receiver, &meta).await;
        let after_fin = after_data.wrapping_add(1);
        assert_eq!((ack.flags, ack.ack), (TCP_ACK, after_fin));
        assert_eq!(timeout(WAIT, lan.read(&mut [0])).await.unwrap().unwrap(), 0);

        lan.shutdown().await.unwrap();
        let fin = receive_tcp(&mut receiver, &meta).await;
        assert_eq!(
            (fin.seq, fin.flags, fin.ack),
            (provider_next, TCP_FIN | TCP_ACK, after_fin)
        );
        outbound_tcp(
            &forwarder,
            &meta,
            after_fin,
            provider_next.wrapping_add(1),
            TCP_ACK,
            &[],
        );
        timeout(WAIT, async {
            while forwarder.active_flow_count() != 0 {
                yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn revoke_flows_immediately_kills_active_tcp_and_udp_snat_sockets() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let udp = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let (forwarder, mut receiver) = forwarder();
        let tcp_meta = meta(VnProto::Tcp, Some(listener.local_addr().unwrap().port()));
        let udp_meta = SnatFlowMeta {
            proto: VnProto::Udp,
            dst_port: Some(udp.local_addr().unwrap().port()),
            ..tcp_meta.clone()
        };
        let (mut tcp, _, _) = establish_tcp(&forwarder, &mut receiver, &listener, &tcp_meta).await;
        outbound_udp(&forwarder, &udp_meta, b"keep open").unwrap();
        let (_, source) = timeout(WAIT, udp.recv_from(&mut [0; 32]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(forwarder.active_flow_count(), 2);

        assert_eq!(
            forwarder.revoke_flows(|meta| meta.route_id == "unrelated"),
            0
        );
        assert_eq!(forwarder.revoke_flows(|meta| meta.peer == tcp_meta.peer), 2);
        assert_eq!(forwarder.active_flow_count(), 0);

        udp.send_to(b"late", source).await.unwrap();
        match timeout(WAIT, tcp.read(&mut [0])).await.unwrap() {
            Ok(0) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("expected closed LAN TCP socket, got {other:?}"),
        }
        // Rebind the exact ephemeral address to prove the UDP socket was closed.
        let _rebound = timeout(WAIT, async {
            loop {
                match UdpSocket::bind(source).await {
                    Ok(socket) => break socket,
                    Err(error) if error.kind() == io::ErrorKind::AddrInUse => yield_now().await,
                    Err(error) => panic!("failed to check released UDP port: {error}"),
                }
            }
        })
        .await
        .unwrap();
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn refused_lan_tcp_connection_resets_the_member_syn() {
        let not_listening = TcpSocket::new_v4().unwrap();
        not_listening
            .bind(SocketAddrV4::new(LOOPBACK, 0).into())
            .unwrap();
        let (forwarder, mut receiver) = forwarder();
        let meta = meta(
            VnProto::Tcp,
            Some(not_listening.local_addr().unwrap().port()),
        );
        outbound_tcp(&forwarder, &meta, MEMBER_ISS, 0, TCP_SYN, &[]);

        let reset = receive_tcp(&mut receiver, &meta).await;
        assert_eq!(reset.flags, TCP_RST | TCP_ACK);
        assert_eq!(reset.seq, 0);
        assert_eq!(reset.ack, MEMBER_ISS.wrapping_add(1));
        assert_eq!(reset.window, 0);
    }

    #[test]
    fn ping_socket_reply_requires_the_wire_id_and_restores_the_member_id() {
        let request = [8, 0, 0, 0, 0x12, 0x34, 0, 1, 42];
        let mut reply = [0, 0, 0, 0, 0xab, 0xcd, 0, 1, 42];
        let checksum = ipv4_header_checksum(&reply);
        put_u16(&mut reply, 2, checksum);
        assert!(matching_echo_reply(&request, &reply, 0x1234).is_err());
        let restored = matching_echo_reply(&request, &reply, 0xabcd).unwrap();
        assert_eq!(restored[4..], request[4..]);
        for index in [0, 2, 6, 8] {
            let mut corrupted = reply;
            corrupted[index] ^= 1;
            assert!(matching_echo_reply(&request, &corrupted, 0xabcd).is_err());
        }
    }

    async fn echo_fixture() -> (LanForwarder, mpsc::Receiver<LanReplyPacket>, UdpSocket) {
        let (mut forwarder, replies) = forwarder();
        let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        forwarder.echo_target = Some(SocketAddrV4::new(
            LOOPBACK,
            lan.local_addr().unwrap().port(),
        ));
        forwarder.clock.advance(Duration::ZERO);
        (forwarder, replies, lan)
    }

    fn ping(forwarder: &LanForwarder, meta: &SnatFlowMeta, sequence: u8) {
        let echo = vec![8, 0, 0, 0, 0x12, 0x34, 0, sequence, b'p', sequence];
        let packet = ipv4_packet(VIP, LAN, VnProto::Icmp, echo);
        forwarder
            .handle_outbound_from_member(meta.clone(), &packet, &binding(), &BTreeSet::new())
            .unwrap();
    }

    async fn wire_echo(lan: &UdpSocket, sequence: u8) -> (std::net::SocketAddr, Vec<u8>) {
        let mut buf = [0; 128];
        let (len, from) = timeout(WAIT, lan.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let mut reply = buf[..len].to_vec();
        assert_eq!(&reply[..2], &[8, 0]);
        assert_eq!(&reply[4..], &[0xab, 0xcd, 0, sequence, b'p', sequence]);
        assert_eq!(ipv4_header_checksum(&reply), 0);
        reply[..4].fill(0);
        let sum = ipv4_header_checksum(&reply);
        put_u16(&mut reply, 2, sum);
        #[cfg(windows)]
        let reply = ipv4_packet(LAN, LAN_SOURCE, VnProto::Icmp, reply);
        (from, reply)
    }

    #[tokio::test]
    async fn echo_loss_reordering_and_expiry_share_one_socket_in_both_families() {
        for via6 in [None, Some("fd12:3456:789a:1::5".parse().unwrap())] {
            let (forwarder, mut replies, lan) = echo_fixture().await;
            let mut meta = meta(VnProto::Icmp, None);
            meta.via6_peer_src = via6;
            ping(&forwarder, &meta, 1);
            let (source, lost) = wire_echo(&lan, 1).await;
            forwarder.clock.advance(Duration::from_secs(5));
            ping(&forwarder, &meta, 2);
            ping(&forwarder, &meta, 3);
            let (second, two) = wire_echo(&lan, 2).await;
            let (third, three) = wire_echo(&lan, 3).await;
            assert_eq!((second, third), (source, source));
            assert_eq!(forwarder.active_flow_count(), 1);
            let mut corrupt = two.clone();
            let checksum = corrupt.len() - 8;
            corrupt[checksum] ^= 1;
            lan.send_to(&corrupt, source).await.unwrap();
            #[cfg(target_os = "linux")]
            UdpSocket::bind(("127.0.0.2", 0))
                .await
                .unwrap()
                .send_to(&two, source)
                .await
                .unwrap();
            lan.send_to(&three, source).await.unwrap();
            lan.send_to(&three, source).await.unwrap();
            lan.send_to(&two, source).await.unwrap();
            for sequence in [3, 2] {
                let packet = receive_reply(&mut replies, &meta).await;
                let echo = if via6.is_some() {
                    check_via6(&packet, &meta, 58);
                    assert_eq!(&packet[IPV6_HEADER..IPV6_HEADER + 2], &[129, 0]);
                    &packet[IPV6_HEADER..]
                } else {
                    check_v4(&packet, VnProto::Icmp);
                    assert_eq!(&packet[IPV4_HEADER..IPV4_HEADER + 2], &[0, 0]);
                    &packet[IPV4_HEADER..]
                };
                assert_eq!(&echo[4..], &[0x12, 0x34, 0, sequence, b'p', sequence]);
            }
            forwarder.clock.advance(Duration::from_secs(10));
            lan.send_to(&lost, source).await.unwrap();
            ping(&forwarder, &meta, 4);
            let (fourth, four) = wire_echo(&lan, 4).await;
            assert_eq!(fourth, source);
            lan.send_to(&four, source).await.unwrap();
            assert_eq!(receive_reply(&mut replies, &meta).await.last(), Some(&4));
            forwarder.clock.advance(ICMP_SNAT_IDLE_TIMEOUT);
            timeout(WAIT, async {
                while forwarder.active_flow_count() != 0 {
                    yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(replies.try_recv().is_err());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn one_echo_receiver_dispatches_only_to_the_reserved_wire_id() {
        for count in [1u16, 64] {
            let socket = Arc::new(UdpSocket::bind((LOOPBACK, 0)).await.unwrap());
            let from = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
            let hub = Arc::new(EchoHub {
                socket: socket.clone(),
                members: Mutex::default(),
                stop: CancellationToken::new(),
            });
            let mut receivers = Vec::new();
            for id in 1..=count {
                let (tx, rx) = mpsc::channel(1);
                hub.members.lock().unwrap().insert(id, (LOOPBACK, tx));
                receivers.push(rx);
            }
            let task = tokio::spawn(EchoSubscription::dispatch(
                socket.clone(),
                Arc::downgrade(&hub),
                LAN_SOURCE,
                hub.stop.clone(),
            ));
            let mut echo = vec![0; 8];
            put_u16(&mut echo, 4, count);
            let packet = ipv4_packet(LOOPBACK, LAN_SOURCE, VnProto::Icmp, echo);
            from.send_to(&packet, socket.local_addr().unwrap())
                .await
                .unwrap();
            let mut matching = receivers.pop().unwrap();
            assert_eq!(timeout(WAIT, matching.recv()).await.unwrap(), Some(packet));
            assert!(receivers.iter_mut().all(|rx| rx.try_recv().is_err()));
            drop(hub);
            timeout(WAIT, task).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn echo_recovers_after_a_full_window_of_losses_before_idle_expiry() {
        for via6 in [None, Some("fd12:3456:789a:1::5".parse().unwrap())] {
            let (forwarder, mut replies, lan) = echo_fixture().await;
            let mut meta = meta(VnProto::Icmp, None);
            meta.via6_peer_src = via6;
            ping(&forwarder, &meta, 1);
            let (source, late) = wire_echo(&lan, 1).await;
            for seq in 2..=ECHO_WINDOW as u8 {
                ping(&forwarder, &meta, seq);
                assert_eq!(wire_echo(&lan, seq).await.0, source);
            }
            forwarder.clock.advance(Duration::from_secs(3));
            lan.send_to(&late, source).await.unwrap();
            ping(&forwarder, &meta, 17);
            let (same, current) = wire_echo(&lan, 17).await;
            assert_eq!(source, same);
            lan.send_to(&current, source).await.unwrap();
            assert_eq!(receive_reply(&mut replies, &meta).await.last(), Some(&17));
        }
    }

    #[tokio::test]
    async fn echo_window_does_not_evict_or_cross_a_session_fence() {
        let (forwarder, mut replies, lan) = echo_fixture().await;
        let mut meta = meta(VnProto::Icmp, None);
        ping(&forwarder, &meta, 1);
        let (source, first) = wire_echo(&lan, 1).await;
        for seq in 2..=ECHO_WINDOW as u8 {
            ping(&forwarder, &meta, seq);
            assert_eq!(wire_echo(&lan, seq).await.0, source);
        }
        ping(&forwarder, &meta, 100);
        assert!(
            timeout(Duration::from_millis(100), lan.recv_from(&mut [0; 128]))
                .await
                .is_err()
        );
        lan.send_to(&first, source).await.unwrap();
        assert_eq!(receive_reply(&mut replies, &meta).await.last(), Some(&1));
        ping(&forwarder, &meta, 101);
        let (_, stale) = wire_echo(&lan, 101).await;
        meta.session_generation += 1;
        forwarder.reconcile_sessions(|_| Some(meta.session_generation));
        lan.send_to(&stale, source).await.unwrap();
        ping(&forwarder, &meta, 102);
        let (same, fresh) = wire_echo(&lan, 102).await;
        assert_eq!(same, source);
        lan.send_to(&fresh, source).await.unwrap();
        assert_eq!(receive_reply(&mut replies, &meta).await.last(), Some(&102));
        ping(&forwarder, &meta, 103);
        let (_, revoked) = wire_echo(&lan, 103).await;
        assert_eq!(forwarder.revoke_flows(|_| true), 1);
        lan.send_to(&revoked, source).await.unwrap();
        let _all = timeout(WAIT, forwarder.slots.acquire_many(MAX_SNAT_FLOWS as u32))
            .await
            .unwrap()
            .unwrap();
        assert!(replies.try_recv().is_err());
    }
}

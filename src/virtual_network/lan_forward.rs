//! Provider-side L3 forwarding through per-flow, source-bound LAN sockets.
//! The caller authenticates the member, validates its source VIP and authorizes
//! the route before handing us a packet. We never listen for a new LAN flow.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use miocube_core::virtual_network::{
    acl_conntrack::{L3_TCP_CLOSING, L3_TCP_ESTABLISHED, L3_TCP_HANDSHAKE},
    ip_pool::{Ipv4Cidr, VirtualNetworkPool},
    packet::{
        IpVersion, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, VN_MTU, VnProto, ipv4_header_checksum,
        parse_unicast_l3_packet, translate_ipv4_to_via6, transport_checksum_v4,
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
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream, UdpSocket},
    sync::{Semaphore, mpsc},
    time::{Instant, sleep_until, timeout, timeout_at},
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

struct Flow {
    generation: u64,
    meta: SnatFlowMeta,
    binding: LanInterfaceBinding,
    cancel: CancellationToken,
    inbox: mpsc::Sender<(u64, Outbound)>,
}

struct State {
    pool: VirtualNetworkPool,
    flows: HashMap<FlowKey, Flow>,
    next_generation: u64,
    oversized_lan_replies: u64,
    peer_slots: HashMap<VerifyingKey, Weak<Semaphore>>,
    stopped: bool,
}

impl State {
    fn revoke(&mut self, predicate: impl Fn(&SnatFlowMeta) -> bool) -> usize {
        let before = self.flows.len();
        self.flows.retain(|_, flow| {
            if predicate(&flow.meta) {
                flow.cancel.cancel();
                false
            } else {
                true
            }
        });
        before - self.flows.len()
    }
}

#[cfg(test)]
type EchoResponder =
    Arc<dyn Fn(&LanInterfaceBinding, Ipv4Addr, &[u8]) -> io::Result<Vec<u8>> + Send + Sync>;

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
    state: Arc<Mutex<State>>,
    reply_tx: mpsc::Sender<LanReplyPacket>,
    slots: Arc<Semaphore>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(super) allow_loopback_lan: bool,
    #[cfg(test)]
    echo_responder: Option<EchoResponder>,
}

impl LanForwarder {
    pub fn new(
        reply_tx: mpsc::Sender<LanReplyPacket>,
        pool: VirtualNetworkPool,
        #[cfg(any(test, feature = "miocube-test-hooks"))] allow_loopback_lan: bool,
    ) -> Self {
        Self {
            clock: FlowClock::default(),
            state: Arc::new(Mutex::new(State {
                pool,
                flows: HashMap::new(),
                next_generation: 0,
                oversized_lan_replies: 0,
                peer_slots: HashMap::new(),
                stopped: false,
            })),
            reply_tx,
            slots: Arc::new(Semaphore::new(MAX_SNAT_FLOWS)),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            allow_loopback_lan,
            #[cfg(test)]
            echo_responder: None,
        }
    }

    #[cfg(test)]
    fn with_echo_responder(
        mut self,
        echo: impl Fn(&LanInterfaceBinding, Ipv4Addr, &[u8]) -> io::Result<Vec<u8>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.echo_responder = Some(Arc::new(echo));
        self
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
        if meta.dst_ipv4 == binding.local_ip
            || local_interface_ips.contains(&IpAddr::V4(meta.dst_ipv4))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "LAN destination is a provider-local interface address",
            ));
        }
        let (key, outbound) = Self::parse_outbound(&meta, raw_ipv4_packet, binding)?;
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LAN forwarder stopped",
            ));
        }

        if let Some(flow) = state.flows.get(&key) {
            if flow.meta != meta || &flow.binding != binding {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "LAN flow binding or authorization changed",
                ));
            }
            flow.inbox
                .try_send((meta.session_generation, outbound))
                .map_err(|error| match error {
                    mpsc::error::TrySendError::Full(_) => {
                        io::Error::new(io::ErrorKind::WouldBlock, "SNAT flow inbox full")
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        io::Error::new(io::ErrorKind::BrokenPipe, "SNAT flow closed")
                    }
                })?;
            return Ok(());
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
        let (inbox, recv) = mpsc::channel(FLOW_INBOX);
        let context = FlowContext {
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
            echo_responder: self.echo_responder.clone(),
        };
        state.flows.insert(
            key,
            Flow {
                generation,
                meta,
                binding: binding.clone(),
                cancel: cancel.clone(),
                inbox,
            },
        );
        drop(state);
        tokio::spawn(async move {
            // Revocation removes the lookup entry immediately; only the worker
            // can release capacity, after the socket future and context drop.
            let _permits = (permit, peer_permit);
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
        raw: &[u8],
        binding: &LanInterfaceBinding,
    ) -> io::Result<(FlowKey, Outbound)> {
        let translation_overhead = if meta.via6_peer_src.is_some() {
            IPV6_HEADER - IPV4_HEADER
        } else {
            0
        };
        if raw.len() > usize::from(VN_MTU) - translation_overhead {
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

        let parsed = parse_unicast_l3_packet(raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let IpAddr::V4(src) = parsed.src else {
            return Err(invalid_packet("SNAT requires IPv4"));
        };
        if parsed.version != IpVersion::V4
            || parsed.dst != IpAddr::V4(meta.dst_ipv4)
            || parsed.proto != meta.proto
            || parsed.dst_port != meta.dst_port
        {
            return Err(invalid_packet(
                "inner packet disagrees with authorized LAN destination",
            ));
        }
        let segment = &raw[parsed.header_len..];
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
        self.state.lock().unwrap().revoke(predicate)
    }

    /// Revalidate active sockets and tag subsequent replies with the current
    /// session. Replies already in the handoff queue keep their old generation.
    pub fn reconcile_sessions(&self, generation: impl Fn(&SnatFlowMeta) -> Option<u64>) -> usize {
        let mut state = self.state.lock().unwrap();
        let before = state.flows.len();
        state.flows.retain(|_, flow| {
            if let Some(generation) = generation(&flow.meta) {
                flow.meta.session_generation = generation;
                true
            } else {
                flow.cancel.cancel();
                false
            }
        });
        before - state.flows.len()
    }

    pub fn update_pool(&self, pool: VirtualNetworkPool) {
        let mut state = self.state.lock().unwrap();
        if state.pool != pool {
            state.revoke(|_| true);
            state.pool = pool;
        }
    }

    pub fn active_flow_count(&self) -> usize {
        self.state.lock().unwrap().flows.len()
    }

    pub fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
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
    clock: FlowClock,
    key: FlowKey,
    generation: u64,
    state: Weak<Mutex<State>>,
    meta: SnatFlowMeta,
    binding: LanInterfaceBinding,
    pool: VirtualNetworkPool,
    reply_tx: mpsc::Sender<LanReplyPacket>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    allow_loopback_lan: bool,
    #[cfg(test)]
    echo_responder: Option<EchoResponder>,
}

impl Drop for FlowContext {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut state = state.lock().unwrap();
            if state
                .flows
                .get(&self.key)
                .is_some_and(|flow| flow.generation == self.generation)
            {
                state.flows.remove(&self.key);
            }
        }
    }
}

impl FlowContext {
    // Revoke and a single nonblocking OS submission share one linearization
    // point. Never hold the flow table across readiness waits or reply().
    async fn submit<T>(&self, operation: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let mut operation = std::pin::pin!(operation);
        std::future::poll_fn(|cx| {
            let Some(state) = self.state.upgrade() else {
                return std::task::Poll::Ready(Err(io::Error::other("LAN forwarder closed")));
            };
            let state = state.lock().unwrap();
            if !state
                .flows
                .get(&self.key)
                .is_some_and(|flow| flow.generation == self.generation)
            {
                return std::task::Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "LAN flow revoked",
                )));
            }
            #[cfg(target_os = "android")]
            if !super::tun::android::current_binding(&self.binding, Some(self.key.dst)) {
                return std::task::Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
            }
            operation.as_mut().poll(cx)
        })
        .await
    }

    async fn next(&self, inbox: &mut mpsc::Receiver<(u64, Outbound)>) -> Option<Outbound> {
        loop {
            let (generation, packet) = inbox.recv().await?;
            let state = self.state.upgrade()?;
            let state = state.lock().unwrap();
            let flow = state.flows.get(&self.key)?;
            if flow.generation == self.generation && flow.meta.session_generation == generation {
                return Some(packet);
            }
        }
    }

    async fn run(&self, first: Outbound, inbox: mpsc::Receiver<(u64, Outbound)>) -> io::Result<()> {
        match first {
            Outbound::Udp(payload) => self.run_udp(payload, inbox).await,
            Outbound::Tcp(syn) => self.run_tcp(syn, inbox).await,
            Outbound::Echo(request) => self.run_echo(request, inbox).await,
        }
    }

    fn transport_socket(&self, kind: Type, proto: Protocol) -> io::Result<(Socket, SocketAddrV4)> {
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
        let socket = self.open_socket(kind, proto)?;
        Ok((socket, SocketAddrV4::new(self.key.dst, port)))
    }

    #[cfg(target_os = "android")]
    fn report_binding_failure(&self, error: &io::Error) {
        // A surviving flow can have a newer session after an ACL edit.
        // Never call the owner while holding the forwarder's lock.
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let meta = state
            .lock()
            .unwrap()
            .flows
            .get(&self.key)
            .filter(|flow| flow.generation == self.generation)
            .map(|flow| flow.meta.clone());
        if let Some(meta) = meta {
            super::tun::android::binding_failed(&self.binding, &meta, error);
        }
    }

    fn open_socket(&self, kind: Type, proto: Protocol) -> io::Result<Socket> {
        let result = scoped_socket(&self.binding, kind, proto);
        #[cfg(target_os = "android")]
        if let Err(error) = &result {
            self.report_binding_failure(error);
        }
        result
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
                let mut state = state.lock().unwrap();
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

    fn reply(&self, segment: Vec<u8>) {
        if self.reply_ip_header_len() + segment.len() > usize::from(VN_MTU) {
            self.record_oversize_reply();
            return;
        }
        let mut packet = ipv4_packet(self.key.dst, self.key.src, self.meta.proto, segment);
        if let Some(peer_v6) = self.meta.via6_peer_src {
            let Ok(translated) =
                translate_ipv4_to_via6(&packet, &self.pool, self.meta.site_id, peer_v6)
            else {
                return;
            };
            packet = translated;
        }
        if let Some(state) = self.state.upgrade() {
            let state = state.lock().unwrap();
            if let Some(flow) = state
                .flows
                .get(&self.key)
                .filter(|flow| flow.generation == self.generation)
            {
                // Publication is ordered against revoke/update_pool/shutdown.
                let _ = self.reply_tx.try_send(LanReplyPacket {
                    meta: flow.meta.clone(),
                    inner_ip_packet: packet,
                });
            }
        }
    }

    fn reply_ports(&self) -> (u16, u16) {
        match self.key.transport {
            TransportKey::Tcp { src, dst } | TransportKey::Udp { src, dst } => (dst, src),
            TransportKey::Echo { .. } => unreachable!("TCP/UDP reply requires ports"),
        }
    }

    async fn run_udp(
        &self,
        first: Vec<u8>,
        mut inbox: mpsc::Receiver<(u64, Outbound)>,
    ) -> io::Result<()> {
        let (socket, dst) = self.transport_socket(Type::DGRAM, Protocol::UDP)?;
        let socket = UdpSocket::from_std(socket.into())?;
        self.submit(socket.connect(dst)).await?;
        let mut idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
        timeout_at(idle, self.submit(socket.send(&first))).await??;
        let max_payload = usize::from(VN_MTU) - self.reply_ip_header_len() - UDP_HEADER;
        // The extra byte detects truncation on Unix. Winsock instead reports
        // WSAEMSGSIZE for any datagram that overflows the receive buffer.
        let mut buffer = vec![0; max_payload + 1];
        loop {
            tokio::select! {
                _ = sleep_until(idle) => return Ok(()),
                next = self.next(&mut inbox) => {
                    let Some(Outbound::Udp(payload)) = next else { return Ok(()) };
                    timeout_at(idle, self.submit(socket.send(&payload))).await??;
                    idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
                }
                recv = socket.recv(&mut buffer) => {
                    match recv {
                        Ok(len) if len <= max_payload => {
                            idle = Instant::now() + UDP_SNAT_IDLE_TIMEOUT;
                            self.reply(udp_segment(self.reply_ports(), &buffer[..len]));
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

    #[cfg(any(target_os = "linux", target_os = "android", windows, test))]
    async fn run_echo(
        &self,
        mut request: Vec<u8>,
        mut inbox: mpsc::Receiver<(u64, Outbound)>,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Some(echo) = &self.echo_responder {
            loop {
                let reply = echo(&self.binding, self.key.dst, &request)?;
                self.reply(matching_echo_reply(
                    &request,
                    &reply,
                    read_u16(&request, 4),
                )?);
                let Ok(Some(Outbound::Echo(next))) =
                    timeout(ICMP_SNAT_IDLE_TIMEOUT, self.next(&mut inbox)).await
                else {
                    return Ok(());
                };
                request = next;
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let kind = Type::DGRAM;
            #[cfg(windows)]
            let kind = Type::RAW;
            let socket = UdpSocket::from_std(self.open_socket(kind, Protocol::ICMPV4)?.into())?;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let wire_id = socket.local_addr()?.port();
            #[cfg(windows)]
            let lease = EchoId::reserve()?;
            #[cfg(windows)]
            let wire_id = lease.0;
            loop {
                let reply = timeout(
                    ICMP_SNAT_IDLE_TIMEOUT,
                    scoped_echo(
                        self,
                        &socket,
                        &self.binding,
                        self.key.dst,
                        &request,
                        wire_id,
                    ),
                )
                .await??;
                self.reply(reply);
                let Ok(Some(Outbound::Echo(next))) =
                    timeout(ICMP_SNAT_IDLE_TIMEOUT, self.next(&mut inbox)).await
                else {
                    return Ok(());
                };
                request = next;
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "scoped ICMP is unavailable on this platform",
        ))
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", windows, test)))]
    async fn run_echo(&self, _: Vec<u8>, _: mpsc::Receiver<(u64, Outbound)>) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "scoped ICMP is unavailable on this platform",
        ))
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

#[cfg(any(target_os = "linux", target_os = "android", windows))]
async fn scoped_echo(
    flow: &FlowContext,
    socket: &UdpSocket,
    _binding: &LanInterfaceBinding,
    dst: Ipv4Addr,
    request: &[u8],
    wire_id: u16,
) -> io::Result<Vec<u8>> {
    let target = SocketAddrV4::new(dst, 0);
    let mut wire_request = request.to_vec();
    put_u16(&mut wire_request, 4, wire_id);
    wire_request[2..4].fill(0);
    let sum = ipv4_header_checksum(&wire_request);
    put_u16(&mut wire_request, 2, sum);
    flow.submit(socket.send_to(&wire_request, target)).await?;
    let mut buffer = [0; VN_MTU as usize + 60];
    loop {
        let (len, from) = match socket.recv_from(&mut buffer).await {
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(10040) => continue,
            result => result?,
        };
        if from.ip() != IpAddr::V4(dst) {
            continue;
        }
        let reply = &buffer[..len];
        #[cfg(windows)]
        let Some(reply) = raw_icmp_payload(reply, dst, _binding.local_ip) else {
            continue;
        };
        if let Ok(reply) = matching_echo_reply(request, reply, wire_id) {
            return Ok(reply);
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
    fn encode(self, ports: (u16, u16), payload: &[u8]) -> Vec<u8> {
        let header_len = TCP_HEADER + if self.mss.is_some() { 4 } else { 0 };
        let mut segment = vec![0; header_len];
        put_u16(&mut segment, 0, ports.0);
        put_u16(&mut segment, 2, ports.1);
        put_u32(&mut segment, 4, self.seq);
        put_u32(&mut segment, 8, self.ack);
        segment[12] = (header_len as u8 / 4) << 4;
        segment[13] = self.flags;
        put_u16(&mut segment, 14, self.window);
        if let Some(mss) = self.mss {
            segment[20..22].copy_from_slice(&[2, 4]);
            put_u16(&mut segment, 22, mss);
        }
        segment.extend_from_slice(payload);
        segment
    }
}

struct Flight {
    seq: u32,
    flags: u8,
    payload: Vec<u8>,
    deadline: Instant,
    retries: u8,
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

    fn emit(&self, seq: u32, flags: u8, data: &[u8]) {
        self.flow.reply_tcp(
            TcpHeader {
                seq,
                ack: self.rcv_nxt,
                flags,
                window: self.window(),
                mss: (flags & TCP_SYN != 0).then(|| self.flow.member_mss()),
            },
            data,
        );
    }

    fn ack(&self) {
        self.emit(self.snd_nxt, TCP_ACK, &[]);
    }

    fn window(&self) -> u16 {
        if self.member_fin {
            0
        } else {
            (TCP_BUFFER - self.to_lan.len()) as u16
        }
    }

    fn send_new(&mut self, flags: u8, payload: Vec<u8>) {
        let seq = self.snd_nxt;
        let advance = payload.len() as u32 + u32::from(flags & (TCP_SYN | TCP_FIN) != 0);
        self.snd_nxt = seq.wrapping_add(advance);
        self.emit(seq, flags, &payload);
        self.flights.push_back(Flight {
            seq,
            flags,
            payload,
            deadline: Instant::now() + TCP_RETRY,
            retries: 0,
        });
    }

    fn retransmit(&mut self) -> io::Result<()> {
        let flight = self.flights.front_mut().unwrap();
        if flight.retries >= TCP_MAX_RETRIES {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "member did not ACK TCP segment",
            ));
        }
        flight.retries += 1;
        flight.deadline = Instant::now() + TCP_RETRY * (1 << flight.retries.min(3));
        let flight = self.flights.front().unwrap();
        self.emit(flight.seq, flight.flags, &flight.payload);
        Ok(())
    }

    fn slide(&mut self, ack: u32) {
        let mut bytes = ack.wrapping_sub(self.snd_una) as usize;
        while bytes != 0 {
            let flight = self.flights.front_mut().unwrap();
            let span = flight.payload.len() + usize::from(flight.flags & (TCP_SYN | TCP_FIN) != 0);
            if bytes < span {
                // SYN and FIN always occupy their own segment.
                flight.payload.drain(..bytes);
                flight.seq = ack;
                break;
            }
            bytes -= span;
            self.flights.pop_front();
        }
        if let Some(head) = self.flights.front_mut() {
            head.deadline = Instant::now() + TCP_RETRY;
            head.retries = 0;
        }
        self.snd_una = ack;
        self.duplicate_acks = 0;
    }

    fn wrote_to_lan(&mut self, written: usize) {
        let reopen = self.window() == 0 && !self.member_fin;
        self.to_lan.drain(..written);
        if reopen {
            self.ack();
        }
    }

    fn read_limit(&self) -> usize {
        if !self.established || self.lan_fin || self.flights.len() >= MAX_FLIGHTS {
            return 0;
        }
        let outstanding = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        usize::from(self.peer_window)
            .min(TCP_BUFFER)
            .saturating_sub(outstanding)
            .min(self.send_mss)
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
        if !segment.has(TCP_ACK) || acked > outstanding {
            return Ok(());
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
        if skip > span || (span != 0 && skip == span) || span - skip > usize::from(self.window()) {
            self.ack();
            return Ok(());
        }
        if !self.established && acked != outstanding {
            return Ok(());
        }

        self.established = true;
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
        if span != 0 {
            self.to_lan.extend(&segment.payload[skip..]);
            self.rcv_nxt = self.rcv_nxt.wrapping_add((span - skip) as u32);
            self.member_fin |= fin;
            self.ack();
        }
        self.activity(closing);
        Ok(())
    }

    async fn run(
        &mut self,
        stream: TcpStream,
        mut inbox: mpsc::Receiver<(u64, Outbound)>,
    ) -> io::Result<()> {
        let (mut read, mut write) = stream.into_split();
        let mut buffer = [0; TCP_MSS_V4 as usize];
        let mut probe_at = Instant::now() + TCP_RETRY;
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
            if self.lan_write_closed && self.lan_fin && self.flights.is_empty() {
                return Ok(());
            }
            let limit = self.read_limit();
            let pending = self.to_lan.as_slices().0;
            let deadline = self.flights.front().map(|flight| flight.deadline);
            let probing =
                self.established && !self.lan_fin && deadline.is_none() && self.peer_window == 0;
            tokio::select! {
                _ = self.flow.clock.wait_until(self.idle) => return Ok(()),
                _ = sleep_until(deadline.unwrap_or(probe_at)), if deadline.is_some() => {
                    self.retransmit()?;
                }
                _ = sleep_until(probe_at), if probing => {
                    self.emit(self.snd_nxt.wrapping_sub(1), TCP_ACK, &[]);
                    probe_at = Instant::now() + TCP_RETRY * 4;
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
                result = read.read(&mut buffer[..limit]), if limit != 0 => {
                    let len = result?;
                    if self.flow.clock.now() >= self.idle { return Ok(()); }
                    if len == 0 {
                        self.lan_fin = true;
                        self.send_new(TCP_FIN | TCP_ACK, Vec::new());
                    } else {
                        self.send_new(TCP_PSH | TCP_ACK, buffer[..len].to_vec());
                    }
                    self.activity(false);
                }
            }
        }
    }
}

impl FlowContext {
    fn reply_tcp(&self, header: TcpHeader, payload: &[u8]) {
        self.reply(header.encode(self.reply_ports(), payload));
    }

    async fn run_tcp(
        &self,
        syn: TcpSegment,
        mut inbox: mpsc::Receiver<(u64, Outbound)>,
    ) -> io::Result<()> {
        let iss = rand::random();
        let mut bridge = TcpBridge::new(self, &syn, iss);
        let connect = timeout(TCP_CONNECT_TIMEOUT, async {
            let (socket, dst) = self.transport_socket(Type::STREAM, Protocol::TCP)?;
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
    use miocube_core::virtual_network::{ip_pool::decode_via6, packet::transport_checksum_v6};
    use p2panda_core::SigningKey;
    use tokio::{net::TcpListener, task::yield_now};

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
        forwarder.state.lock().unwrap().flows.insert(
            key.clone(),
            Flow {
                generation: 1,
                meta: meta.clone(),
                binding: binding.clone(),
                cancel: CancellationToken::new(),
                inbox: mpsc::channel(1).0,
            },
        );
        FlowContext {
            clock: forwarder.clock.clone(),
            key,
            generation: 1,
            state: Arc::downgrade(&forwarder.state),
            meta,
            binding,
            pool: pool(),
            reply_tx: forwarder.reply_tx.clone(),
            allow_loopback_lan: true,
            echo_responder: None,
        }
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
        assert_eq!(forwarder.state.lock().unwrap().oversized_lan_replies, 1);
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

    #[tokio::test]
    async fn icmp_echo_preserves_id_sequence_and_payload_in_both_ip_families() {
        let (forwarder, mut receiver) = forwarder();
        let forwarder = forwarder.with_echo_responder(|bound, dst, request| {
            assert_eq!(bound.local_ip, LAN_SOURCE);
            assert_eq!(dst, LAN);
            assert_eq!(request[..2], [8, 0]);
            assert_eq!(ipv4_header_checksum(request), 0);
            let mut reply = request.to_vec();
            reply[..4].fill(0);
            let sum = ipv4_header_checksum(&reply);
            put_u16(&mut reply, 2, sum);
            Ok(reply)
        });
        let mut meta = meta(VnProto::Icmp, None);
        let echo = [8, 0, 0, 0, 0x12, 0x34, 0xab, 0xcd, b'e', b'c', b'h', b'o'];
        let request = ipv4_packet(VIP, LAN, VnProto::Icmp, echo.to_vec());
        forwarder
            .handle_outbound_from_member(meta.clone(), &request, &binding(), &BTreeSet::new())
            .unwrap();
        let reply = receive_reply(&mut receiver, &meta).await;
        check_v4(&reply, VnProto::Icmp);
        assert_eq!(&reply[IPV4_HEADER..IPV4_HEADER + 2], &[0, 0]);
        assert_eq!(&reply[IPV4_HEADER + 4..], &echo[4..]);

        meta.route_id = "office-via6".into();
        meta.via6_peer_src = Some("fd12:3456:789a:1::5".parse().unwrap());
        forwarder
            .handle_outbound_from_member(meta.clone(), &request, &binding(), &BTreeSet::new())
            .unwrap();
        let reply = receive_reply(&mut receiver, &meta).await;
        check_via6(&reply, &meta, 58);
        assert_eq!(&reply[IPV6_HEADER..IPV6_HEADER + 2], &[129, 0]);
        assert_eq!(&reply[IPV6_HEADER + 4..], &echo[4..]);
    }
}

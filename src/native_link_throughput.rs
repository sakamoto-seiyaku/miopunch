//! Bounded, one-way throughput measurements on an authenticated member session.

use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, future::try_join_all, stream::FuturesUnordered};
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{LocalTransportAddr, MemberConnection, MemberStream, StreamControl},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    connection_coordinator::connection_diagnostic::emit_link,
    native_client::NativeClient,
    native_member_links::{
        path_details_snapshot_with_interfaces, path_stats_detail,
        path_transport_detail_with_interfaces,
    },
    native_member_services::MemberService,
    native_network::member_fusion_attempt_id,
    path_selection::MemberPathKind,
    resources::ResourceEndpoint,
    tcp_transport::TcpTransport,
};

const DEFAULT_DURATION: Duration = Duration::from_secs(5);
const MAX_DURATION_MS: u16 = 15_000;
const GRACE: Duration = Duration::from_secs(10);
const SETUP: Duration = Duration::from_secs(4);
const CHUNK: Bytes = Bytes::from_static(&[0; 64 * 1024]);
const MAX_IPS: usize = 8;
const MAX_OFFER: usize = 512;
const CONTROL: u8 = 0;
const DATA: u8 = 1;
const OK: u8 = 0;
const BUSY: u8 = 1;
const TCP_UNAVAILABLE: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum LinkThroughputMode {
    TcpSingle = 0,
    TcpMulti = 1,
    QuicSingle = 2,
    QuicMulti = 3,
}

impl LinkThroughputMode {
    pub fn streams(self) -> u8 {
        match self {
            Self::TcpSingle | Self::QuicSingle => 1,
            Self::TcpMulti | Self::QuicMulti => 4,
        }
    }

    fn is_tcp(self) -> bool {
        matches!(self, Self::TcpSingle | Self::TcpMulti)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TcpSingle => "tcp-1",
            Self::TcpMulti => "tcp-4",
            Self::QuicSingle => "udp-1",
            Self::QuicMulti => "udp-4",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkThroughputFailure {
    Busy,
    NotConnected,
    NoDirectUdp,
    TcpUnreachable,
    PeerUnavailable,
    TimedOut,
}

impl LinkThroughputFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::NotConnected => "not-connected",
            Self::NoDirectUdp => "no-direct-udp",
            Self::TcpUnreachable => "tcp-unreachable",
            Self::PeerUnavailable => "peer-unavailable",
            Self::TimedOut => "timed-out",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkThroughputResult {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub path_kind: Option<MemberPathKind>,
    /// RTT of the selected UDP path or, for TCP, the member control path.
    pub rtt: Option<Duration>,
    pub failure: Option<LinkThroughputFailure>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    mode: LinkThroughputMode,
    duration_ms: u16,
}

impl Request {
    fn decode([mode, streams, hi, lo]: [u8; 4]) -> io::Result<Self> {
        let mode = match mode {
            0 => LinkThroughputMode::TcpSingle,
            1 => LinkThroughputMode::TcpMulti,
            2 => LinkThroughputMode::QuicSingle,
            3 => LinkThroughputMode::QuicMulti,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let duration_ms = u16::from_be_bytes([hi, lo]);
        if !(1..=MAX_DURATION_MS).contains(&duration_ms) || streams != mode.streams() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self { mode, duration_ms })
    }

    fn encode(self) -> [u8; 4] {
        let [hi, lo] = self.duration_ms.to_be_bytes();
        [self.mode as u8, self.mode.streams(), hi, lo]
    }

    fn duration(self) -> Duration {
        Duration::from_millis(self.duration_ms.into())
    }
}

#[derive(Deserialize, Serialize)]
struct TcpOffer {
    port: u16,
    token: [u8; 16],
    local_direct_ips: Vec<IpAddr>,
}

struct QuicRun {
    session: usize,
    request: Request,
    token: [u8; 16],
    claimed: AtomicU8,
    start: Instant,
    cancel: CancellationToken,
}

// Shared across the native runtime, so incoming and outgoing probes cannot
// overlap for one peer even if the member session is replaced.
#[derive(Default)]
pub(crate) struct Probes(Mutex<BTreeMap<EndpointId, Option<Arc<QuicRun>>>>);

struct Slot<'a> {
    probes: &'a Probes,
    peer: EndpointId,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(Some(run)) = self.probes.0.lock().unwrap().remove(&self.peer) {
            run.cancel.cancel();
        }
    }
}

struct PendingStream(Option<StreamControl>);

impl Drop for PendingStream {
    fn drop(&mut self) {
        if let Some(control) = &self.0 {
            control.abort(1u32.into());
        }
    }
}

impl Probes {
    fn claim(&self, peer: EndpointId) -> Option<Slot<'_>> {
        use std::collections::btree_map::Entry;
        match self.0.lock().unwrap().entry(peer) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(None);
                Some(Slot { probes: self, peer })
            }
        }
    }

    pub(crate) async fn serve(
        &self,
        connection: &MemberConnection,
        resources: &ResourceEndpoint,
        mut stream: MemberStream,
    ) {
        let mut pending = PendingStream(Some(stream.control()));
        let (send, recv) = stream.streams();
        let mut header = [0; 5];
        let Ok(Ok(())) = timeout(SETUP, recv.read_exact(&mut header)).await else {
            return;
        };
        let Ok(request) = Request::decode(header[1..].try_into().unwrap()) else {
            return;
        };
        let result =
            match header[0] {
                DATA if !request.mode.is_tcp() => {
                    timeout(request.duration() + GRACE, async {
                        let mut data = [0; 17];
                        timeout(SETUP, recv.read_exact(&mut data))
                            .await?
                            .map_err(io::Error::other)?;
                        let run = self
                            .0
                            .lock()
                            .unwrap()
                            .get(&connection.remote_id())
                            .cloned()
                            .flatten()
                            .ok_or(io::ErrorKind::PermissionDenied)?;
                        let idx = data[0];
                        if run.session != connection.stable_id()
                            || run.request != request
                            || data[1..] != run.token
                            || idx >= request.mode.streams()
                            || run.claimed.fetch_or(1 << idx, Ordering::Relaxed) & (1 << idx) != 0
                        {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                        tokio::select! {
                            biased;
                            _ = run.cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
                            result = async {
                                send.write_all(&[OK]).await?;
                                let receipt = drain(recv, run.start).await?;
                                send.write_all(&receipt.encode()).await?;
                                send.finish()?;
                                Ok::<_, io::Error>(())
                            } => result,
                        }
                    })
                    .await
                }
                CONTROL => timeout(request.duration() + GRACE, async {
                    let peer = connection.remote_id();
                    let Some(slot) = self.claim(peer) else {
                        send.write_all(&[BUSY]).await?;
                        return Ok(());
                    };
                    if request.mode.is_tcp() {
                        let listener = match tcp_listener() {
                            Ok(listener) => listener,
                            Err(_) => {
                                send.write_all(&[TCP_UNAVAILABLE]).await?;
                                return Ok(());
                            }
                        };
                        let offer = TcpOffer {
                            port: listener.local_addr()?.port(),
                            token: rand::random(),
                            local_direct_ips: local_ips(connection, resources),
                        };
                        let offer_bytes = serde_json::to_vec(&offer).map_err(io::Error::other)?;
                        let length = u16::try_from(offer_bytes.len()).map_err(io::Error::other)?;
                        send.write_all(&[OK]).await?;
                        send.write_all(&length.to_be_bytes()).await?;
                        send.write_all(&offer_bytes).await?;
                        let done = recv.read_to_end(0);
                        tokio::pin!(done);
                        tokio::select! {
                            biased;
                            result = &mut done => { result.map_err(io::Error::other)?; }
                            result = serve_tcp(listener, offer.token, request.mode.streams()) => {
                                result?;
                                done.await.map_err(io::Error::other)?;
                            }
                        }
                    } else {
                        let run = Arc::new(QuicRun {
                            session: connection.stable_id(),
                            request,
                            token: rand::random(),
                            claimed: AtomicU8::new(0),
                            start: Instant::now(),
                            cancel: CancellationToken::new(),
                        });
                        *self
                            .0
                            .lock()
                            .unwrap()
                            .get_mut(&peer)
                            .expect("probe slot held") = Some(run.clone());
                        send.write_all(&[OK]).await?;
                        send.write_all(&run.token).await?;
                        recv.read_to_end(0).await.map_err(io::Error::other)?;
                    }
                    // The initiator may start another probe as soon as it sees FIN.
                    drop(slot);
                    Ok(())
                })
                .await,
                _ => return,
            };
        if let Ok(Ok(())) = result {
            // DATA finishes its own send inside the cancellation scope.
            if header[0] == CONTROL && send.finish().is_err() {
                return;
            }
            pending.0 = None;
        }
    }
}

impl NativeClient {
    /// Measure one direction. Dropping this future cancels the probe, including
    /// the peer's listener and all probe streams, without closing member traffic.
    pub async fn probe_link_throughput(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) -> LinkThroughputResult {
        self.probe_link_throughput_for(peer, mode, DEFAULT_DURATION)
            .await
    }

    async fn probe_link_throughput_for(
        &self,
        peer: EndpointId,
        mode: LinkThroughputMode,
        duration: Duration,
    ) -> LinkThroughputResult {
        use LinkThroughputFailure as Failure;
        let runtime = self.runtime();
        let mut result = LinkThroughputResult {
            mode,
            streams: mode.streams(),
            bytes: 0,
            elapsed_ms: 0,
            mb_per_sec: 0.0,
            mbps: 0.0,
            path_kind: None,
            rtt: None,
            failure: None,
        };
        let request = Request {
            mode,
            duration_ms: duration.as_millis().clamp(1, MAX_DURATION_MS.into()) as u16,
        };
        let mut diag_conn: Option<MemberConnection> = None;
        let mut start_selected_path_id: Option<String> = None;
        let mut start_paths_json: Vec<serde_json::Value> = Vec::new();
        let mut start_stats_by_id: BTreeMap<String, iroh::endpoint::PathStats> = BTreeMap::new();
        let classify = runtime.resources.member_path_classifier();
        let interfaces = runtime.resources.endpoint().interfaces_state();

        let outcome = async {
            runtime.require_ready().map_err(|_| Failure::NotConnected)?;
            let _slot = runtime.link_probes.claim(peer).ok_or(Failure::Busy)?;
            let deadline = Instant::now() + SETUP;
            let connection = timeout_at(
                deadline,
                runtime
                    .resources
                    .connect_member(EndpointAddr::new(peer), deadline),
            )
            .await
            .map_err(|_| Failure::NotConnected)?
            .map_err(|_| Failure::NotConnected)?;
            let (kind, rtt) = {
                let paths = connection.paths();
                let path = paths.iter().find(|p| p.is_selected());
                start_selected_path_id = path.as_ref().map(|p| p.id().to_string());
                for p in paths.iter() {
                    start_stats_by_id.insert(p.id().to_string(), p.stats());
                }
                (
                    path.as_ref().and_then(|p| classify(p.remote_addr())),
                    path.map(|p| p.rtt()),
                )
            };
            start_paths_json =
                path_details_snapshot_with_interfaces(&connection, &classify, Some(&interfaces));
            diag_conn = Some(connection.clone());
            result.rtt = rtt;
            if !mode.is_tcp() {
                result.path_kind = kind;
            }
            tokio::select! {
                biased;
                _ = connection.closed() => Err(Failure::NotConnected),
                result = timeout(request.duration() + GRACE, exchange(&connection, request, Some(&interfaces))) =>
                    result.map_err(|_| Failure::TimedOut)?,
            }
        }
        .await;

        match outcome {
            Ok(receipts) => {
                if mode.is_tcp() {
                    result.path_kind = Some(MemberPathKind::Direct);
                }
                let start = receipts.iter().map(|r| r.start_us).min().unwrap();
                let end = receipts.iter().map(|r| r.end_us).max().unwrap();
                let elapsed_us = (end - start).max(1);
                result.bytes = receipts.iter().map(|r| r.bytes).sum();
                result.elapsed_ms = elapsed_us.div_ceil(1000);
                result.mb_per_sec = result.bytes as f64 / elapsed_us as f64;
                result.mbps = result.mb_per_sec * 8.0;
            }
            Err(failure) => result.failure = Some(failure),
        }

        let (session_id, stable_id, end_selected_path_id, end_paths_json, path_deltas) =
            if let Some(connection) = diag_conn.as_ref() {
                let session_id = member_fusion_attempt_id(connection).ok().map(hex::encode);
                let stable_id = Some(connection.stable_id());
                let paths = connection.paths();
                let end_selected = paths
                    .iter()
                    .find(|p| p.is_selected())
                    .map(|p| p.id().to_string());
                let end_paths =
                    path_details_snapshot_with_interfaces(connection, &classify, Some(&interfaces));
                let mut deltas = Vec::new();
                for p in paths.iter() {
                    let Some(kind) = classify(p.remote_addr()) else {
                        continue;
                    };
                    let id = p.id().to_string();
                    let end = p.stats();
                    let start = start_stats_by_id.get(&id);
                    let delta_tx = end
                        .udp_tx
                        .datagrams
                        .saturating_sub(start.map_or(0, |s| s.udp_tx.datagrams));
                    let delta_rx = end
                        .udp_rx
                        .datagrams
                        .saturating_sub(start.map_or(0, |s| s.udp_rx.datagrams));
                    let delta_lost = end
                        .lost_packets
                        .saturating_sub(start.map_or(0, |s| s.lost_packets));
                    let delta_congestion = end
                        .congestion_events
                        .saturating_sub(start.map_or(0, |s| s.congestion_events));
                    let delta_spurious = end
                        .spurious_congestion_events
                        .saturating_sub(start.map_or(0, |s| s.spurious_congestion_events));
                    let delta_pto = end
                        .pto_count
                        .saturating_sub(start.map_or(0, |s| s.pto_count));
                    deltas.push(serde_json::json!({
                        "pathId": id,
                        "kind": kind,
                        "selectedAtEnd": p.is_selected(),
                        "transport": path_transport_detail_with_interfaces(p.remote_addr(), Some(&interfaces)),
                        "deltaTxDatagrams": delta_tx,
                        "deltaRxDatagrams": delta_rx,
                        "deltaLostPackets": delta_lost,
                        "deltaCongestionEvents": delta_congestion,
                        "deltaSpuriousCongestionEvents": delta_spurious,
                        "deltaPtoCount": delta_pto,
                        "endStats": path_stats_detail(end),
                    }));
                }
                (session_id, stable_id, end_selected, end_paths, deltas)
            } else {
                (None, None, None, Vec::new(), Vec::new())
            };

        emit_link(serde_json::json!({
            "event": "link-throughput",
            "result": if result.failure.is_none() { "ok" } else { "failed" },
            "peer": peer,
            "sessionId": session_id,
            "stableId": stable_id,
            "detail": {
                "mode": mode.as_str(),
                "streams": result.streams,
                "bytes": result.bytes,
                "elapsedMs": result.elapsed_ms,
                "mbPerSec": (result.mb_per_sec * 100.0).round() / 100.0,
                "mbps": (result.mbps * 100.0).round() / 100.0,
                "pathKind": result.path_kind,
                "rttUs": result.rtt.map(|rtt| rtt.as_micros() as u64),
                "failure": result.failure.map(LinkThroughputFailure::as_str),
                "startSelectedPathId": start_selected_path_id,
                "endSelectedPathId": end_selected_path_id,
                "startPaths": start_paths_json,
                "endPaths": end_paths_json,
                "pathDeltas": path_deltas,
            },
        }));

        result
    }
}

async fn exchange(
    connection: &MemberConnection,
    request: Request,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Result<Vec<Receipt>, LinkThroughputFailure> {
    use LinkThroughputFailure as Failure;
    let mut control = MemberService::LinkThroughput
        .open(connection)
        .await
        .map_err(|_| Failure::PeerUnavailable)?;
    let mut pending = PendingStream(Some(control.control()));
    let (send, recv) = control.streams();
    let mut start = [CONTROL; 5];
    start[1..].copy_from_slice(&request.encode());
    send.write_all(&start)
        .await
        .map_err(|_| Failure::PeerUnavailable)?;
    let mut reply = [0];
    recv.read_exact(&mut reply)
        .await
        .map_err(|_| Failure::PeerUnavailable)?;
    match reply[0] {
        OK => {}
        BUSY => return Err(Failure::Busy),
        TCP_UNAVAILABLE => return Err(Failure::TcpUnreachable),
        _ => return Err(Failure::PeerUnavailable),
    }
    let receipts = if request.mode.is_tcp() {
        let mut length = [0; 2];
        recv.read_exact(&mut length)
            .await
            .map_err(|_| Failure::PeerUnavailable)?;
        let length = usize::from(u16::from_be_bytes(length));
        if length > MAX_OFFER {
            return Err(Failure::PeerUnavailable);
        }
        let mut bytes = vec![0; length];
        recv.read_exact(&mut bytes)
            .await
            .map_err(|_| Failure::PeerUnavailable)?;
        let offer: TcpOffer =
            serde_json::from_slice(&bytes).map_err(|_| Failure::PeerUnavailable)?;
        if offer.port == 0 || offer.local_direct_ips.len() > MAX_IPS {
            return Err(Failure::PeerUnavailable);
        }
        tokio::select! {
            _ = recv.read(&mut reply) => return Err(Failure::TcpUnreachable),
            receipts = run_tcp(connection, offer, request, interfaces) => receipts?,
        }
    } else {
        let mut token = [0; 16];
        recv.read_exact(&mut token)
            .await
            .map_err(|_| Failure::PeerUnavailable)?;
        run_quic(connection, request, token).await?
    };
    send.finish().map_err(|_| Failure::PeerUnavailable)?;
    recv.read_to_end(0)
        .await
        .map_err(|_| Failure::PeerUnavailable)?;
    pending.0 = None;
    Ok(receipts)
}

// Verify the UDP baseline uses an actual IP/UDP path for the full measurement.
// QUIC over a relay or over the custom TCP carrier is not a UDP baseline.
async fn run_quic(
    connection: &MemberConnection,
    request: Request,
    token: [u8; 16],
) -> Result<Vec<Receipt>, LinkThroughputFailure> {
    use LinkThroughputFailure as Failure;
    let paths = connection.connection().paths_stream();
    tokio::pin!(paths);
    let path_id = paths
        .next()
        .await
        .and_then(|paths| {
            let path = paths.iter().find(|p| p.is_selected())?;
            path.remote_addr().is_ip().then(|| path.id())
        })
        .ok_or(Failure::NoDirectUdp)?;
    let changed = async {
        while let Some(paths) = paths.next().await {
            if !paths.iter().any(|p| p.is_selected() && p.id() == path_id) {
                break;
            }
        }
    };
    let measure = async {
        let streams = try_join_all((0..request.mode.streams()).map(|idx| async move {
            let mut stream = MemberService::LinkThroughput.open(connection).await?;
            let pending = PendingStream(Some(stream.control()));
            let (send, recv) = stream.streams();
            let mut header = [0; 22];
            header[0] = DATA;
            header[1..5].copy_from_slice(&request.encode());
            header[5] = idx;
            header[6..].copy_from_slice(&token);
            send.write_all(&header).await?;
            let mut ack = [0xff];
            recv.read_exact(&mut ack).await.map_err(io::Error::other)?;
            if ack != [OK] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok::<_, io::Error>((stream, pending))
        }))
        .await?;
        let deadline = Instant::now() + request.duration();
        try_join_all(
            streams
                .into_iter()
                .map(|(mut stream, mut pending)| async move {
                    let (send, recv) = stream.streams();
                    if let Ok(write) = timeout_at(deadline, async {
                        while Instant::now() < deadline {
                            send.write_chunk(CHUNK.clone()).await?;
                            tokio::task::consume_budget().await;
                        }
                        Ok::<_, io::Error>(())
                    })
                    .await
                    {
                        write?;
                    }
                    send.finish()?;
                    let mut receipt = [0; Receipt::LEN];
                    recv.read_exact(&mut receipt)
                        .await
                        .map_err(io::Error::other)?;
                    let receipt = Receipt::decode(receipt)?;
                    pending.0 = None;
                    Ok::<_, io::Error>(receipt)
                }),
        )
        .await
    };
    tokio::select! {
        biased;
        _ = changed => Err(Failure::NoDirectUdp),
        result = measure => result.map_err(|_| Failure::PeerUnavailable),
    }
}

fn tcp_listener() -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
    socket.listen(16)?;
    TcpListener::from_std(socket.into())
}

fn local_ips(connection: &MemberConnection, resources: &ResourceEndpoint) -> Vec<IpAddr> {
    let interfaces = resources.endpoint().interfaces_state();
    let path_ips = connection.paths();
    let paths = path_ips.iter().filter_map(|path| match path.local_addr() {
        LocalTransportAddr::Ip(ip) => *ip,
        LocalTransportAddr::Custom(Some(addr)) => {
            TcpTransport::socket_addr(addr).ok().map(|a| a.ip())
        }
        _ => None,
    });
    let endpoint = resources.endpoint().addr();
    let mut ordered = Vec::new();
    for ip in interfaces
        .ordered_local_ips()
        .into_iter()
        .chain(paths)
        .chain(endpoint.ip_addrs().map(SocketAddr::ip))
        .map(|ip| ip.to_canonical())
    {
        if iroh::address_scope::is_advertisable_ip(ip) && !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    // Keep interface-aware AddressScope priority (PrivateLan -> Public -> Overlay).
    ordered.sort_by_key(|&ip| {
        iroh::AddressScope::option_rank(interfaces.classify_local_ip_scope(ip))
    });
    ordered.truncate(MAX_IPS);
    ordered
}

fn tcp_candidates(
    connection: &MemberConnection,
    offer: &TcpOffer,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Vec<SocketAddr> {
    // Do not turn a peer-provided IP list into arbitrary outbound connections:
    // use only physical addresses observed on this authenticated member session.
    let mut candidates = Vec::new();
    for path in connection.paths().iter() {
        let remote = match path.remote_addr() {
            TransportAddr::Ip(addr) => *addr,
            TransportAddr::Custom(addr) => match TcpTransport::socket_addr(addr) {
                Ok(addr) => addr,
                Err(_) => continue,
            },
            _ => continue,
        };
        let ip = remote.ip().to_canonical();
        let address = SocketAddr::new(ip, offer.port);
        if (iroh::address_scope::is_advertisable_ip(ip) || ip.is_loopback())
            && !candidates.iter().any(|&(addr, _, _)| addr == address)
        {
            candidates.push((
                address,
                path.is_selected(),
                offer.local_direct_ips.contains(&ip),
            ));
        }
    }
    candidates.sort_by_key(|&(addr, selected, advertised)| {
        (
            !selected,
            !advertised,
            iroh::address_scope::socket_addr_scope_rank(addr, interfaces, None),
        )
    });
    candidates
        .into_iter()
        .take(MAX_IPS)
        .map(|(addr, _, _)| addr)
        .collect()
}

async fn run_tcp(
    connection: &MemberConnection,
    offer: TcpOffer,
    request: Request,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Result<Vec<Receipt>, LinkThroughputFailure> {
    use LinkThroughputFailure as Failure;
    let connect = async {
        let mut candidates = tcp_candidates(connection, &offer, interfaces)
            .into_iter()
            .map(|addr| async move { TcpStream::connect(addr).await })
            .collect::<FuturesUnordered<_>>();
        let first = loop {
            match candidates.next().await {
                Some(Ok(socket)) => break socket,
                Some(Err(_)) => {}
                None => return Err(io::ErrorKind::NotConnected.into()),
            }
        };
        drop(candidates);
        let addr = first.peer_addr()?;
        try_join_all(
            std::iter::once(Some(first))
                .chain(
                    std::iter::repeat_with(|| None).take(usize::from(request.mode.streams() - 1)),
                )
                .map(|existing| async {
                    let mut socket = match existing {
                        Some(socket) => socket,
                        None => TcpStream::connect(addr).await?,
                    };
                    socket.set_nodelay(true)?;
                    socket.write_all(&offer.token).await?;
                    if socket.read_u8().await? != OK {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    Ok::<_, io::Error>(socket)
                }),
        )
        .await
    };
    let sockets = timeout(SETUP, connect)
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(Failure::TcpUnreachable)?;
    let deadline = Instant::now() + request.duration();
    try_join_all(sockets.into_iter().map(|mut socket| async move {
        if let Ok(write) = timeout_at(deadline, async {
            while Instant::now() < deadline {
                socket.write_all(&CHUNK).await?;
            }
            Ok::<_, io::Error>(())
        })
        .await
        {
            write?;
        }
        socket.shutdown().await?;
        let mut receipt = [0; Receipt::LEN];
        socket.read_exact(&mut receipt).await?;
        Receipt::decode(receipt)
    }))
    .await
    .map_err(|_| Failure::TcpUnreachable)
}

async fn authenticate(socket: &mut TcpStream, token: [u8; 16]) -> io::Result<()> {
    let mut received = [0; 16];
    timeout(Duration::from_secs(1), socket.read_exact(&mut received)).await??;
    if received != token {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

async fn serve_tcp(listener: TcpListener, token: [u8; 16], streams: u8) -> io::Result<()> {
    let mut handshakes = FuturesUnordered::new();
    let mut drains = FuturesUnordered::new();
    let start = Instant::now();
    for _ in 0..streams {
        let socket = loop {
            tokio::select! {
                biased;
                receipt = drains.next(), if !drains.is_empty() => { receipt.unwrap()?; }
                candidate = handshakes.next(), if !handshakes.is_empty() => {
                    if let Some(Ok(socket)) = candidate {
                        break socket;
                    }
                }
                incoming = listener.accept(), if handshakes.len() < usize::from(streams) + 4 => {
                    let (mut socket, _) = incoming?;
                    handshakes.push(async move {
                        authenticate(&mut socket, token).await?;
                        Ok::<_, io::Error>(socket)
                    });
                }
            }
        };
        drains.push(async move {
            let mut socket = socket;
            socket.write_u8(OK).await?;
            let receipt = drain(&mut socket, start).await?;
            socket.write_all(&receipt.encode()).await?;
            socket.shutdown().await
        });
    }
    drop(listener);
    drop(handshakes);
    while let Some(receipt) = drains.next().await {
        receipt?;
    }
    Ok(())
}

struct Receipt {
    bytes: u64,
    start_us: u64,
    end_us: u64,
}

impl Receipt {
    const LEN: usize = 24;

    fn encode(&self) -> [u8; Self::LEN] {
        let mut receipt = [0; Self::LEN];
        for (out, value) in
            receipt
                .chunks_exact_mut(8)
                .zip([self.bytes, self.start_us, self.end_us])
        {
            out.copy_from_slice(&value.to_be_bytes());
        }
        receipt
    }

    fn decode(wire: [u8; Self::LEN]) -> io::Result<Self> {
        let [bytes, start_us, end_us] =
            std::array::from_fn(|i| u64::from_be_bytes(wire[i * 8..][..8].try_into().unwrap()));
        if bytes == 0 || end_us < start_us || end_us > 60_000_000 || bytes > u64::MAX / 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            bytes,
            start_us,
            end_us,
        })
    }
}

async fn drain(reader: &mut (impl AsyncRead + Unpin), start: Instant) -> io::Result<Receipt> {
    let mut first = [0u8; 1];
    if reader.read(&mut first).await? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let start_us = start.elapsed().as_micros() as u64;
    let mut bytes = 1u64;
    let mut scratch = vec![0; CHUNK.len()];
    loop {
        let read = reader.read(&mut scratch).await?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        // QUIC reads can stay immediately ready; keep cancellation and other
        // member work schedulable even when the receive window is full.
        tokio::task::consume_budget().await;
    }
    Ok(Receipt {
        bytes,
        start_us,
        end_us: start.elapsed().as_micros() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{manual_admission::AdmissionStage, resources::ResourceConfig};
    use std::net::Ipv4Addr;

    #[test]
    fn link_throughput_rejects_unbounded_requests() {
        for header in [
            [0, 0, 0, 1],
            [1, 9, 0, 1],
            [2, 1, 0, 0],
            [3, 4, 0xff, 0xff],
            [4, 1, 0, 1],
        ] {
            assert!(Request::decode(header).is_err());
        }
    }

    async fn assert_closed_without_reply(socket: &mut TcpStream) {
        let ended = timeout(Duration::from_secs(2), socket.read(&mut [0]))
            .await
            .unwrap();
        assert!(
            match &ended {
                Ok(0) => true,
                Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                _ => false,
            },
            "unexpected response: {ended:?}"
        );
    }

    #[tokio::test]
    async fn link_throughput_between_admitted_clients_and_bad_token() {
        let temp = tempfile::tempdir().unwrap();
        let config = ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_direct_disabled: true, // Member QUIC itself must use UDP.
            ..ResourceConfig::default()
        };
        let provider = NativeClient::create_with_resources(
            temp.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            config.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(temp.path().join("card"), None)
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider
            .issue_precode(crate::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let consumer = NativeClient::join_with_resources(
            &temp.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            config,
        )
        .await
        .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let peer = provider.address().id;
        let connection = consumer
            .runtime()
            .resources
            .connect_member(provider.address(), Instant::now() + SETUP)
            .await
            .unwrap();

        for mode in [
            LinkThroughputMode::QuicSingle,
            LinkThroughputMode::QuicMulti,
            LinkThroughputMode::TcpSingle,
            LinkThroughputMode::TcpMulti,
        ] {
            let result = consumer
                .probe_link_throughput_for(peer, mode, Duration::from_millis(250))
                .await;
            assert_eq!(result.failure, None, "{result:?}");
            assert_eq!(result.streams, mode.streams());
            assert_eq!(result.path_kind, Some(MemberPathKind::Direct));
            assert!(
                result.bytes > 0
                    && result.elapsed_ms > 0
                    && result.mb_per_sec.is_finite()
                    && result.mb_per_sec > 0.0
            );
            assert_eq!(result.mbps, 8.0 * result.mb_per_sec);
        }

        // Open a real member-authorized listener, then try it without the
        // capability and with a wrong one. Neither may enter the data phase.
        let mut control = MemberService::LinkThroughput
            .open(&connection)
            .await
            .unwrap();
        let cancel = PendingStream(Some(control.control()));
        let (send, recv) = control.streams();
        send.write_all(&[CONTROL, 1, 4, 0x13, 0x88]).await.unwrap();
        let mut header = [0; 3];
        recv.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], OK);
        let mut offer = vec![0; usize::from(u16::from_be_bytes([header[1], header[2]]))];
        recv.read_exact(&mut offer).await.unwrap();
        let offer: TcpOffer = serde_json::from_slice(&offer).unwrap();
        let addr = (Ipv4Addr::LOCALHOST, offer.port);
        let mut unauthorized = TcpStream::connect(addr).await.unwrap();
        unauthorized.shutdown().await.unwrap();
        assert_closed_without_reply(&mut unauthorized).await;
        let mut unauthorized = TcpStream::connect(addr).await.unwrap();
        let mut wrong = offer.token;
        wrong[0] ^= 0xff;
        unauthorized.write_all(&wrong).await.unwrap();
        assert_closed_without_reply(&mut unauthorized).await;

        let busy = consumer
            .probe_link_throughput_for(
                peer,
                LinkThroughputMode::TcpSingle,
                Duration::from_millis(100),
            )
            .await;
        assert_eq!(busy.failure, Some(LinkThroughputFailure::Busy));

        let mut authorized = TcpStream::connect(addr).await.unwrap();
        authorized.write_all(&offer.token).await.unwrap();
        assert_eq!(
            timeout(SETUP, authorized.read_u8()).await.unwrap().unwrap(),
            OK
        );
        authorized.write_all(b"payload").await.unwrap();
        // Cancel before EOF: no receipt, and the active TCP socket must close.
        drop(cancel);
        assert_closed_without_reply(&mut authorized).await;
        assert!(TcpStream::connect(addr).await.is_err());
        let next = consumer
            .probe_link_throughput_for(
                peer,
                LinkThroughputMode::TcpSingle,
                Duration::from_millis(100),
            )
            .await;
        assert_eq!(next.failure, None, "{next:?}");

        consumer.close().await.unwrap();
        provider.close().await.unwrap();
    }
}

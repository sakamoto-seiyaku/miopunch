//! A bounded, single-hop TCP packet carrier for iroh's custom transport seam.
//! The preface is the sender's listening address: six bytes for IPv4 and
//! eighteen for unscoped IPv6. Each packet is a two-byte big-endian length
//! followed by one complete QUIC datagram. Inner TLS authenticates identity.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::{Sink, StreamExt};
use iroh::address_scope::{
    is_excluded_virtual_interface, is_excluded_virtual_ip, watch_virtual_network_exclusion_epoch,
};
use iroh::endpoint::transports::{
    CustomEndpoint, CustomEndpointShutdown, CustomPathQualification, CustomSender, CustomTransport,
    FourTuple, PathSelection, PathSelectionContext, PathSelector, RecvInfo, Transmit,
};
use iroh_base::CustomAddr;
use n0_watcher::{Direct, Watchable};
use netwatch::{interfaces::State, netmon::Monitor};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

/// Current custom carrier that is eligible for admitted member data.
pub use miocube_core::transport_ids::TCP_DATA_TRANSPORT_ID as DATA_TRANSPORT_ID;
const TRANSPORT_ID: u64 = DATA_TRANSPORT_ID;
use miocube_core::transport_ids::{decode, encode, socket_addr as decode_custom};
const MAX_FRAME: usize = 2048;
const INBOUND_QUEUE_DEPTH: usize = 1024;
const OUTBOUND_QUEUE_DEPTH: usize = 512;
const IO_BUFFER_CAPACITY: usize = 64 * 1024;
const READ_SLAB_BYTES: usize = 8 * 1024;
// In addition to one exact-size frame per queue slot, bound pinned backing
// stores to 1 MiB per endpoint (charge a whole slab even for a shared slice).
const PINNED_SLAB_LIMIT: usize = 1024 * 1024 / READ_SLAB_BYTES;
const OUTBOUND_BYTES: usize = OUTBOUND_QUEUE_DEPTH * (MAX_FRAME + 2);
const MAX_WRITE_BATCH_FRAMES: usize = 64;
const MAX_GSO_SEGMENTS: usize = MAX_WRITE_BATCH_FRAMES;
const PARTIAL_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(15);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_CIRCUITS: usize = 64;

fn reject_excluded_address(addr: SocketAddr) -> io::Result<()> {
    if is_excluded_virtual_ip(addr.ip()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "excluded MioCube virtual network address",
        ));
    }
    Ok(())
}

async fn write_checked_batch(
    writer: &tokio::net::tcp::OwnedWriteHalf,
    mut remaining: &[io::IoSlice<'_>],
    check_path: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use n0_watcher::Watcher;
    let mut exclusions = watch_virtual_network_exclusion_epoch();
    let mut offset = 0;
    while !remaining.is_empty() {
        check_path()?;
        tokio::select! {
            biased;
            change = exclusions.updated() => { change.map_err(io::Error::other)?; continue; }
            ready = writer.writable() => ready?,
        }
        check_path()?;
        // Preserve the exclusion fence at each 16 KiB boundary, including
        // short writes that stop inside a two-byte frame length.
        let mut slices = [io::IoSlice::new(&[]); MAX_WRITE_BATCH_FRAMES];
        let mut budget = 16 * 1024;
        let mut count = 0;
        for (i, part) in remaining.iter().enumerate() {
            let bytes = &part[if i == 0 { offset } else { 0 }..];
            let len = budget.min(bytes.len());
            slices[count] = io::IoSlice::new(&bytes[..len]);
            count += 1;
            budget -= len;
            if budget == 0 {
                break;
            }
        }
        match writer.try_write_vectored(&slices[..count]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                offset += n;
                while !remaining.is_empty() && offset >= remaining[0].len() {
                    offset -= remaining[0].len();
                    remaining = &remaining[1..];
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn check_tcp_route(local: SocketAddr, remote: SocketAddr) -> io::Result<()> {
    reject_excluded_address(local)?;
    reject_excluded_address(remote)?;
    let source_ip = if local.ip().is_unspecified() {
        // A UDP connect obtains the kernel's source choice without sending.
        let route = std::net::UdpSocket::bind(SocketAddr::new(local.ip(), 0))?;
        route.connect(remote)?;
        let selected = route.local_addr()?;
        reject_excluded_address(selected)?;
        selected.ip()
    } else {
        local.ip()
    };
    if iroh::address_scope::is_link_local_ipv6_route_mismatch(source_ip, remote.ip()) {
        return Err(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "link-local IPv6 source cannot route to non-link-local TCP destination",
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub struct TcpOnly;

impl PathSelector for TcpOnly {
    fn select(&self, context: &PathSelectionContext<'_>) -> PathSelection {
        let mut selection = PathSelection::none();
        if let Some(path) = context.paths().find(|path| {
            matches!(path.network_path(), FourTuple::Custom { remote, .. } if remote.id() == TRANSPORT_ID)
        }) {
            selection.set(&path);
        }
        selection
    }
}

#[derive(Debug, Default)]
pub struct Traffic {
    pub sent_packets: AtomicU64,
    pub sent_bytes: AtomicU64,
    pub received_packets: AtomicU64,
    pub received_bytes: AtomicU64,
    pub closed_circuits: AtomicU64,
    pub failed_circuits: AtomicU64,
    pub cancelled_circuits: AtomicU64,
    pub outbound_outstanding: AtomicU64,
    pub outbound_peak: AtomicU64,
    pub inbound_outstanding: AtomicU64,
    pub inbound_peak: AtomicU64,
}

impl Traffic {
    pub fn report(&self) -> String {
        format!(
            "TCP_TRAFFIC sent_packets={} sent_bytes={} received_packets={} received_bytes={} closed={} failed={} cancelled={} outbound_outstanding={} outbound_peak={} inbound_outstanding={} inbound_peak={} inbound_queue_depth={} outbound_queue_depth={} max_frame={} max_circuits={}",
            self.sent_packets.load(Ordering::Relaxed),
            self.sent_bytes.load(Ordering::Relaxed),
            self.received_packets.load(Ordering::Relaxed),
            self.received_bytes.load(Ordering::Relaxed),
            self.closed_circuits.load(Ordering::Relaxed),
            self.failed_circuits.load(Ordering::Relaxed),
            self.cancelled_circuits.load(Ordering::Relaxed),
            self.outbound_outstanding.load(Ordering::Relaxed),
            self.outbound_peak.load(Ordering::Relaxed),
            self.inbound_outstanding.load(Ordering::Relaxed),
            self.inbound_peak.load(Ordering::Relaxed),
            INBOUND_QUEUE_DEPTH,
            OUTBOUND_QUEUE_DEPTH,
            MAX_FRAME,
            MAX_CIRCUITS,
        )
    }
}

#[derive(Debug, Clone)]
pub struct TcpTransport {
    bind_addr: SocketAddr,
    address_source: TcpAddressSource,
    dual_stack: bool,
    traffic: Arc<Traffic>,
    bound_addr: Arc<Mutex<Option<SocketAddr>>>,
    port_mapping: crate::resources::PortMapping,
    port_mapping_hot_reconfigure: bool,
    active_mapping: Arc<Mutex<Weak<TcpMapping>>>,
    bind_policy: Option<iroh::endpoint::RelayResourcePolicy>,
    punching: bool,
    reuse_local_port: bool,
    shared: Arc<Mutex<Weak<Shared>>>,
    observations: Arc<TcpObservations>,
}

#[derive(Debug, Default)]
struct TcpObservations {
    slots: Mutex<HashMap<String, TcpObservationRequest>>,
}

#[derive(Debug)]
struct TcpObservationRequest {
    request: tokio_util::sync::CancellationToken,
    /// Completed diagnostics retain their socket in the actual carrier's
    /// lifecycle, so a formal query can retire it before reusing the tuple.
    retained_stream: Option<Arc<TcpStream>>,
}

impl Drop for TcpObservationRequest {
    fn drop(&mut self) {
        self.request.cancel();
    }
}

impl TcpTransport {
    pub fn new(bind_ip: Ipv4Addr, traffic: Arc<Traffic>) -> Self {
        Self::listen(SocketAddr::V4(SocketAddrV4::new(bind_ip, 0)), traffic)
    }

    pub fn listen(bind_addr: SocketAddr, traffic: Arc<Traffic>) -> Self {
        Self {
            bind_addr,
            address_source: TcpAddressSource::System,
            dual_stack: false,
            traffic,
            bound_addr: Arc::new(Mutex::new(None)),
            port_mapping: crate::resources::PortMapping::disabled(),
            port_mapping_hot_reconfigure: false,
            active_mapping: Arc::new(Mutex::new(Weak::new())),
            bind_policy: None,
            punching: false,
            reuse_local_port: false,
            shared: Arc::new(Mutex::new(Weak::new())),
            observations: Default::default(),
        }
    }

    /// Bind each available IP family independently for the installed client.
    pub(crate) fn dual_stack(traffic: Arc<Traffic>) -> Self {
        let mut transport = Self::new(Ipv4Addr::UNSPECIFIED, traffic);
        transport.dual_stack = true;
        transport
    }

    /// Simulate monitor creation failure. Only an explicit refresh or exclusion
    /// change samples the replacement state; setting it is not a notification.
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    #[doc(hidden)]
    pub fn with_unmonitored_interfaces(mut self, interfaces: Watchable<State>) -> Self {
        self.address_source = TcpAddressSource::Unmonitored(interfaces);
        self
    }

    /// Explicit local gateway consent. Each bound IPv4 listener owns a TCP
    /// port mapping service (UPnP/PCP/NAT-PMP), independently of the QUIC
    /// socket's UDP mapping, and supports live reconfiguration without restart.
    pub fn with_port_mapping(mut self, mapping: crate::resources::PortMapping) -> Self {
        self.port_mapping = mapping;
        self.port_mapping_hot_reconfigure = true;
        self
    }

    /// Live-updates the TCP port mapping protocol flags on the active endpoint.
    pub(crate) fn set_port_mapping(&self, mapping: crate::resources::PortMapping) {
        if let Some(active) = self.active_mapping.lock().unwrap().upgrade() {
            active
                .client
                .update_config(mapping.upnp, mapping.pcp, mapping.nat_pmp);
        }
    }

    /// Live-updates the TCP port mapping protocol flags and waits until any disabled lease is released.
    pub(crate) async fn set_port_mapping_and_wait(&self, mapping: crate::resources::PortMapping) {
        let active = self.active_mapping.lock().unwrap().upgrade();
        if let Some(active) = active {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                active
                    .client
                    .update_config_and_wait(mapping.upnp, mapping.pcp, mapping.nat_pmp),
            )
            .await;
        }
    }

    /// Returns the read-only TCP port mapping status snapshot.
    pub(crate) fn port_mapping_status(&self) -> iroh::endpoint::PortmapperStatus {
        let Some(active) = self.active_mapping.lock().unwrap().upgrade() else {
            return iroh::endpoint::PortmapperStatus::default();
        };
        let st = active.client.watch_status().borrow().clone();
        iroh::endpoint::PortmapperStatus {
            external_address: st.external_address,
            active_protocol: st.active_protocol.map(|p| match p {
                portmapper::MappingProtocol::Pcp => iroh::endpoint::PortmapperProtocol::Pcp,
                portmapper::MappingProtocol::NatPmp => iroh::endpoint::PortmapperProtocol::NatPmp,
                portmapper::MappingProtocol::Upnp => iroh::endpoint::PortmapperProtocol::Upnp,
            }),
            last_probe: st.last_probe.map(|p| iroh::endpoint::PortmapperProbe {
                upnp: p.upnp,
                pcp: p.pcp,
                nat_pmp: p.nat_pmp,
            }),
        }
    }

    pub(crate) fn with_punching(mut self) -> Self {
        self.punching = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "windows",
            target_os = "macos",
            target_os = "ios"
        ));
        self.reuse_local_port = self.punching;
        self
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    #[doc(hidden)]
    pub fn with_port_reuse_for_test(self) -> Self {
        self.with_punching()
    }

    pub(crate) fn supports_punching(&self) -> bool {
        self.punching
    }

    /// Diagnostics and formal punching share supersession on this actual carrier.
    pub(crate) fn begin_observation(&self, origin: &str) -> tokio_util::sync::CancellationToken {
        let request = tokio_util::sync::CancellationToken::new();
        self.observations.slots.lock().unwrap().insert(
            origin.into(),
            TcpObservationRequest {
                request: request.clone(),
                retained_stream: None,
            },
        );
        request
    }

    pub(crate) fn retain_observation(
        &self,
        origin: &str,
        request: &tokio_util::sync::CancellationToken,
        stream: Arc<TcpStream>,
    ) -> io::Result<()> {
        let mut slots = self.observations.slots.lock().unwrap();
        let slot = slots
            .get_mut(origin)
            .filter(|_| !request.is_cancelled())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::Interrupted, "TCP STUN query superseded")
            })?;
        slot.retained_stream = Some(stream);
        Ok(())
    }

    pub(crate) fn bound_socket_addr_for(&self, remote: SocketAddr) -> io::Result<SocketAddr> {
        self.shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?
            .local_for(remote)
    }

    pub(crate) async fn observe(
        &self,
        observer: SocketAddr,
    ) -> io::Result<(SocketAddr, TcpStream)> {
        self.observe_from(observer, self.bound_socket_addr_for(observer)?)
            .await
    }

    pub(crate) async fn observe_from(
        &self,
        observer: SocketAddr,
        source: SocketAddr,
    ) -> io::Result<(SocketAddr, TcpStream)> {
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        if !shared.reuse_local_port {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TCP observation requires retained transport port reuse",
            ));
        }
        let stream = connect_from_listener(source, observer).await?;
        let (mapped, stream) = crate::tcp_observation::binding(stream).await?;
        reject_excluded_address(observer)?;
        reject_excluded_address(stream.local_addr()?)?;
        reject_excluded_address(mapped)?;
        Ok((mapped, stream))
    }

    /// Performs an HTTPS HTTP/1.1 external address observation reusing an active
    /// listener port (`SO_REUSEADDR` / `SO_REUSEPORT`) through [`connect_from_listener`],
    /// preserving route and virtual-network exclusion checks.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn observe_https_from(
        &self,
        observer: SocketAddr,
        server_name: &str,
        path: &str,
        source: SocketAddr,
        tls_config: Option<Arc<rustls::ClientConfig>>,
        timeout: Duration,
    ) -> io::Result<(SocketAddr, TcpStream)> {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        if !shared.reuse_local_port {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TCP observation requires retained transport port reuse",
            ));
        }
        let stream = connect_from_listener(source, observer).await?;
        let local_addr = stream.local_addr()?;
        let peer_addr = stream.peer_addr()?;
        if peer_addr != observer {
            return Err(io::Error::other("TCP HTTPS observer peer mismatched"));
        }
        reject_excluded_address(observer)?;
        reject_excluded_address(local_addr)?;
        let (observed, stream) =
            crate::https_observation::observe_https_tcp_http1_on_stream_retaining(
                stream,
                observer,
                server_name,
                path,
                tls_config,
                timeout,
            )
            .await
            .map_err(|err| match err {
                crate::https_observation::HttpsObservationError::Timeout => {
                    io::Error::new(io::ErrorKind::TimedOut, err.to_string())
                }
                crate::https_observation::HttpsObservationError::Io(io_err) => io_err,
                other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
            })?;
        reject_excluded_address(observed.observed_addr)?;
        Ok((observed.observed_addr, stream))
    }

    pub(crate) fn bind_punch_listener(&self, target: SocketAddr) -> io::Result<TcpRoundListener> {
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        if !shared.punching || !shared.reuse_local_port {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TCP punching requires retained transport port reuse",
            ));
        }
        let template = shared.local_for(target)?;
        let listener = bind_listener(SocketAddr::new(template.ip(), 0), true)?;
        let local_addr = listener.local_addr()?;
        let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let weak = Arc::downgrade(&shared);
        let mut accept_shutdown = shared.shutdown.subscribe();
        let advertised_port = Some(local_addr.port());
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = accept_shutdown.changed() => break,
                    _ = stop_rx.changed() => break,
                };
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        if *accept_shutdown.borrow()
                            || *stop_rx.borrow()
                            || weak.upgrade().is_none()
                        {
                            break;
                        }
                        if is_transient_accept_error(&err) {
                            tracing::warn!(
                                %err,
                                "transient TCP punch listener accept error; backing off"
                            );
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                                _ = accept_shutdown.changed() => break,
                                _ = stop_rx.changed() => break,
                            }
                            continue;
                        }
                        tracing::error!(
                            %err,
                            "fatal TCP punch listener accept error; stopping accept loop"
                        );
                        break;
                    }
                };
                let Some(shared) = weak.upgrade() else { break };
                if let Ok(permit) = shared.inbound_limit.clone().try_acquire_owned() {
                    tokio::spawn(async move {
                        let _permit = permit;
                        run_stream(shared, stream, None, advertised_port).await;
                    });
                } else {
                    shared
                        .traffic
                        .failed_circuits
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Ok(TcpRoundListener {
            local_addr,
            stop,
            task,
        })
    }

    pub(crate) fn prime(&self, peer: SocketAddr) -> io::Result<TcpCircuitLease> {
        reject_excluded_address(peer)?;
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        if !shared.punching {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TCP punching unavailable",
            ));
        }
        let source = shared.local_for(peer)?;
        let channel = ensure_channel_from(&shared, peer, Some(source))?;
        {
            let mut guard = channel.lock().unwrap();
            guard.owners += 1;
            guard.pending_owners += 1;
        }
        Ok(TcpCircuitLease {
            shared,
            peer,
            channel,
            pending: true,
        })
    }

    /// Validate this TCP path without selecting it for application data before
    /// the active protocol commits it on the original.
    pub(crate) fn prime_from(
        &self,
        peer: SocketAddr,
        source: SocketAddr,
    ) -> io::Result<TcpCircuitLease> {
        reject_excluded_address(peer)?;
        reject_excluded_address(source)?;
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        if !shared.punching {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TCP punching unavailable",
            ));
        }
        let channel = ensure_channel_from(&shared, peer, Some(source))?;
        {
            let mut guard = channel.lock().unwrap();
            guard.owners += 1;
            guard.pending_owners += 1;
        }
        Ok(TcpCircuitLease {
            shared,
            peer,
            channel,
            pending: true,
        })
    }

    /// Validate this TCP path without selecting it for application data before
    /// the active protocol commits it on the original.
    pub(crate) fn qualify_after_commit(
        &self,
        original: &iroh::endpoint::ControlHandle,
        peer: SocketAddr,
    ) -> io::Result<PendingTcpPath> {
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        let connection_id = original.stable_id();
        let local_opens = original.side().is_client();
        register_pending_route(
            &shared.pending_paths,
            connection_id,
            peer,
            iroh::endpoint::WeakControlConnection::is_open,
            || original.weak_handle(),
        );
        Ok(PendingTcpPath {
            shared,
            connection_id,
            peer,
            local_opens,
            committed: false,
        })
    }

    pub(crate) fn data_path_qualified(&self, address: &CustomAddr, connection_id: usize) -> bool {
        // Unlike the endpoint-wide gate, this query is specific to TCP.
        decode_custom(address).is_ok()
            && self.shared.lock().unwrap().upgrade().is_some_and(|shared| {
                shared
                    .path_qualification(address, connection_id)
                    .permits_data()
            })
    }

    /// Retain the circuit already carrying an authenticated connection. This
    /// does not require simultaneous-open support or start a new TCP dial.
    pub(crate) fn retain_existing(&self, peer: SocketAddr) -> io::Result<TcpCircuitLease> {
        let shared = self
            .shared
            .lock()
            .unwrap()
            .upgrade()
            .ok_or_else(|| io::Error::other("TCP endpoint unavailable"))?;
        let channel = shared
            .channels
            .lock()
            .unwrap()
            .get(&peer)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "existing TCP circuit unavailable",
                )
            })?;
        {
            let mut retained = channel.lock().unwrap();
            if !retained.active || *retained.cancel.borrow() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "existing TCP circuit closed",
                ));
            }
            retained.owners += 1;
            retained.established_data = true;
            retained.from_punch_listener = false;
            retained.abandon_requested = false;
        }
        Ok(TcpCircuitLease {
            shared,
            peer,
            channel,
            pending: false,
        })
    }

    pub fn address(addr: impl Into<SocketAddr>) -> CustomAddr {
        miocube_core::transport_ids::tcp_address(addr.into())
    }

    pub fn socket_addr(addr: &CustomAddr) -> io::Result<SocketAddr> {
        decode_custom(addr)
    }

    /// Unauthenticated hint from a live inbound circuit, not a routing key.
    pub(crate) fn inbound_preface_hint(&self, peer: SocketAddr) -> Option<SocketAddr> {
        let shared = self.shared.lock().unwrap().upgrade()?;
        let channels = shared.channels.lock().unwrap();
        let guard = channels.get(&peer)?.lock().unwrap();
        guard.inbound_preface.filter(|_| guard.active)
    }

    pub fn bound_addr(&self) -> Option<SocketAddrV4> {
        match self.bound_socket_addr()? {
            SocketAddr::V4(addr) => Some(addr),
            SocketAddr::V6(_) => None,
        }
    }

    pub(crate) fn bound_socket_addrs(&self) -> Vec<SocketAddr> {
        self.shared
            .lock()
            .unwrap()
            .upgrade()
            .map_or_else(Vec::new, |shared| shared.locals.clone())
    }

    pub(crate) fn bound_socket_addr_for_family(&self, ipv6: bool) -> Option<SocketAddr> {
        self.bound_socket_addrs()
            .into_iter()
            .find(|addr| addr.is_ipv6() == ipv6)
    }

    pub fn bound_socket_addr(&self) -> Option<SocketAddr> {
        *self.bound_addr.lock().unwrap()
    }

    /// Number of currently tracked peer TCP circuits on this transport.
    #[cfg(any(test, feature = "nat-lab-test-hooks"))]
    #[doc(hidden)]
    pub fn active_circuits(&self) -> usize {
        self.shared
            .lock()
            .unwrap()
            .upgrade()
            .map_or(0, |shared| shared.channels.lock().unwrap().len())
    }

    /// Returns whether this transport currently holds a circuit entry for `peer`.
    #[cfg(any(test, feature = "nat-lab-test-hooks", feature = "miocube-test-hooks"))]
    #[doc(hidden)]
    pub fn has_circuit(&self, peer: SocketAddr) -> bool {
        self.shared
            .lock()
            .unwrap()
            .upgrade()
            .is_some_and(|shared| shared.channels.lock().unwrap().contains_key(&peer))
    }

    #[cfg(all(test, feature = "nat-lab-test-hooks"))]
    pub(crate) fn test_channel_source(&self, peer: SocketAddr) -> Option<SocketAddr> {
        self.shared.lock().unwrap().upgrade()?.channel_source(peer)
    }
}

#[derive(Debug)]
struct Packet {
    source: SocketAddr,
    local: SocketAddr,
    bytes: Bytes,
    _slab: Option<tokio::sync::OwnedSemaphorePermit>,
    traffic: Arc<Traffic>,
}

impl Packet {
    fn new(
        source: SocketAddr,
        local: SocketAddr,
        bytes: Bytes,
        slab: Option<tokio::sync::OwnedSemaphorePermit>,
        traffic: Arc<Traffic>,
    ) -> Self {
        let current = traffic.inbound_outstanding.fetch_add(1, Ordering::Relaxed) + 1;
        traffic.inbound_peak.fetch_max(current, Ordering::Relaxed);
        Self {
            source,
            local,
            bytes,
            _slab: slab,
            traffic,
        }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        self.traffic
            .inbound_outstanding
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct Channel {
    credit: Arc<ByteCredit>,
    readiness: tokio::sync::watch::Sender<()>,
    sender: mpsc::Sender<QueuedPacket>,
    pending_queue: Option<mpsc::Receiver<QueuedPacket>>,
    active: bool,
    inbound_preface: Option<SocketAddr>,
    dial_in_flight: bool,
    local_addr: Option<SocketAddr>,
    handshakes: Vec<Weak<TcpHandshake>>,
    dial_cancel: tokio::sync::watch::Sender<bool>,
    cancel: tokio::sync::watch::Sender<bool>,
    owners: usize,
    pending_owners: usize,
    established_data: bool,
    quic_associated: bool,
    abandon_requested: bool,
    from_punch_listener: bool,
}

#[derive(Debug)]
struct TcpHandshake {
    local_addr: SocketAddr,
}

impl Channel {
    fn retain_handshake(&mut self, handshake: &Arc<TcpHandshake>) {
        self.handshakes
            .retain(|handshake| handshake.strong_count() != 0);
        self.handshakes.push(Arc::downgrade(handshake));
        self.readiness.send_replace(());
    }

    fn is_associated(&self) -> bool {
        self.owners > 0 || self.established_data || self.quic_associated
    }

    fn allows_inbound_attach(&self, socket_peer: SocketAddr, peer: SocketAddr) -> io::Result<()> {
        if self.dial_in_flight || self.owners > 0 {
            if socket_peer.ip().to_canonical() != peer.ip().to_canonical() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unauthenticated inbound TCP cannot preempt pending channel",
                ));
            }
            if self.dial_in_flight && socket_peer != peer {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "outbound TCP dial in flight",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct DialInFlightGuard(Arc<Mutex<Channel>>);

impl Drop for DialInFlightGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().dial_in_flight = false;
    }
}

/// A connection attempt owns its share of the real peer circuit. Cancelling
/// one attempt cannot close a circuit still retained by another live session.
pub(crate) struct TcpCircuitLease {
    shared: Arc<Shared>,
    peer: SocketAddr,
    channel: Arc<Mutex<Channel>>,
    pending: bool,
}

impl TcpCircuitLease {
    pub(crate) fn handshake_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.channel.lock().unwrap().readiness.subscribe()
    }

    pub(crate) fn handshake_ready(&self) -> bool {
        let channel = self.channel.lock().unwrap();
        !channel.sender.is_closed()
            && (channel.active
                || channel
                    .handshakes
                    .iter()
                    .any(|handshake| handshake.strong_count() != 0))
    }
    pub(crate) fn binding_is_live(&self, source: SocketAddr) -> bool {
        let channel = self.channel.lock().unwrap();
        !channel.sender.is_closed()
            && ((channel.active && channel.local_addr == Some(source))
                || channel.handshakes.iter().any(|handshake| {
                    handshake
                        .upgrade()
                        .is_some_and(|handshake| handshake.local_addr == source)
                }))
    }
}

pub(crate) struct PendingTcpPath {
    shared: Arc<Shared>,
    connection_id: usize,
    peer: SocketAddr,
    local_opens: bool,
    committed: bool,
}

impl PendingTcpPath {
    pub(crate) fn commit(mut self) {
        self.committed = true;
        commit_pending_route(&self.shared.pending_paths, self.connection_id, self.peer);
        if let Some(channel) = self.shared.channels.lock().unwrap().get(&self.peer).cloned() {
            let mut guard = channel.lock().unwrap();
            if guard.active && !*guard.cancel.borrow() {
                guard.established_data = true;
                guard.from_punch_listener = false;
                guard.abandon_requested = false;
            }
        }
    }
}

impl Drop for PendingTcpPath {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Release this uncommitted punch target. On the responder side, keep
        // only this failed target in `rejected_peers` so late peer probes stay
        // validation-only without blocking unrelated ordinary TCP candidates.
        drop_pending_route(
            &self.shared.pending_paths,
            self.connection_id,
            self.peer,
            self.local_opens,
        );
    }
}

fn retire_channel_if_canceled(shared: &Shared, peer: SocketAddr, channel: &Arc<Mutex<Channel>>) {
    let mut channels = shared.channels.lock().unwrap();
    if let Some(current) = channels
        .get(&peer)
        .filter(|current| Arc::ptr_eq(current, channel))
    {
        let mut current = current.lock().unwrap();
        let should_remove = (current.owners == 0 && !current.established_data)
            || (current.pending_owners == 0 && *current.cancel.borrow());
        if should_remove {
            current.active = false;
            current.inbound_preface = None;
            current.abandon_requested = false;
            current.dial_cancel.send_replace(true);
            current.cancel.send_replace(true);
            current.pending_queue.take();
            drop(current);
            channels.remove(&peer);
        }
    }
}

impl TcpCircuitLease {
    /// Transition a preparation lease to a committed data circuit lease so
    /// subsequent path abandonment can gracefully close the underlying socket.
    pub(crate) fn mark_retained(&mut self) {
        let mut channel = self.channel.lock().unwrap();
        if self.pending {
            channel.pending_owners = channel.pending_owners.saturating_sub(1);
            self.pending = false;
        }
        channel.established_data = true;
        channel.from_punch_listener = false;
        // A validated path has now taken over this physical circuit, superseding
        // any older path's abandon request that arrived while handshaking.
        channel.abandon_requested = false;
    }

    /// A committed circuit is now a normal transport channel. Its existing
    /// reader owns idle and shutdown cleanup, including when several Ms
    /// share the same physical circuit.
    pub(crate) fn retain_in_transport(mut self) {
        self.mark_retained();
    }
}

impl Drop for TcpCircuitLease {
    fn drop(&mut self) {
        let retire = {
            let mut channel = self.channel.lock().unwrap();
            if self.pending {
                channel.pending_owners = channel.pending_owners.saturating_sub(1);
                self.pending = false;
            }
            channel.owners = channel.owners.saturating_sub(1);
            let should_retire = (channel.owners == 0 && !channel.established_data)
                || (channel.pending_owners == 0 && channel.abandon_requested);
            if should_retire {
                channel.active = false;
                channel.inbound_preface = None;
                channel.abandon_requested = false;
                channel.dial_cancel.send_replace(true);
                channel.cancel.send_replace(true);
                channel.pending_queue.take();
                true
            } else {
                false
            }
        };
        if retire {
            retire_channel_if_canceled(&self.shared, self.peer, &self.channel);
        }
    }
}

fn channel(
    sender: mpsc::Sender<QueuedPacket>,
    queue: mpsc::Receiver<QueuedPacket>,
) -> Arc<Mutex<Channel>> {
    let (cancel, _) = tokio::sync::watch::channel(false);
    let (dial_cancel, _) = tokio::sync::watch::channel(false);
    Arc::new(Mutex::new(Channel {
        credit: Arc::default(),
        readiness: tokio::sync::watch::channel(()).0,
        sender,
        pending_queue: Some(queue),
        active: false,
        inbound_preface: None,
        dial_in_flight: false,
        local_addr: None,
        handshakes: Vec::new(),
        dial_cancel,
        cancel,
        owners: 0,
        pending_owners: 0,
        established_data: false,
        quic_associated: false,
        abandon_requested: false,
        from_punch_listener: false,
    }))
}

#[derive(Debug)]
pub(crate) struct TcpRoundListener {
    local_addr: SocketAddr,
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TcpRoundListener {
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for TcpRoundListener {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.task.abort();
    }
}

#[derive(Debug)]
struct OutboundCircuit {
    peer: SocketAddr,
    channel: Arc<Mutex<Channel>>,
    advertised_port: Option<u16>,
    _dial_guard: DialInFlightGuard,
}

#[derive(Debug, Default)]
struct ByteCredit {
    used: std::sync::atomic::AtomicUsize,
    ready: futures_util::task::AtomicWaker,
}

impl ByteCredit {
    // All reservations for this binding are serialized by Channel. Only
    // releases race with this check; register before the second load.
    fn reserve(&self, len: usize, cx: &Context<'_>) -> bool {
        if self.used.load(Ordering::Acquire) > OUTBOUND_BYTES - len {
            self.ready.register(cx.waker());
            if self.used.load(Ordering::Acquire) > OUTBOUND_BYTES - len {
                return false;
            }
        }
        self.used.fetch_add(len, Ordering::Relaxed);
        true
    }
}

#[derive(Debug)]
struct QueuedPacket {
    framed: Bytes,
    frames: u64,
    credit: Arc<ByteCredit>,
    traffic: Arc<Traffic>,
}

impl QueuedPacket {
    fn try_new(
        transmit: &Transmit<'_>,
        credit: &Arc<ByteCredit>,
        traffic: &Arc<Traffic>,
        cx: &Context<'_>,
    ) -> Option<Self> {
        let data = transmit.contents;
        let stride = transmit.segment_size.unwrap_or(data.len());
        let frames = data.len().div_ceil(stride);
        let len = data.len() + 2 * frames;
        if !credit.reserve(len, cx) {
            return None;
        }
        let mut framed = BytesMut::with_capacity(len);
        for segment in data.chunks(stride) {
            framed.put_u16(segment.len() as u16);
            framed.extend_from_slice(segment);
        }
        let current = traffic.outbound_outstanding.fetch_add(1, Ordering::Relaxed) + 1;
        traffic.outbound_peak.fetch_max(current, Ordering::Relaxed);
        Some(Self {
            framed: framed.freeze(),
            frames: frames as u64,
            credit: credit.clone(),
            traffic: traffic.clone(),
        })
    }
}

impl Drop for QueuedPacket {
    fn drop(&mut self) {
        self.credit
            .used
            .fetch_sub(self.framed.len(), Ordering::Release);
        self.credit.ready.wake();
        self.traffic
            .outbound_outstanding
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct Shared {
    locals: Vec<SocketAddr>,
    network_changed: tokio::sync::Notify,
    channels: Mutex<HashMap<SocketAddr, Arc<Mutex<Channel>>>>,
    pending_paths: Mutex<PendingPaths>,
    incoming: tokio::sync::mpsc::Sender<Packet>,
    pinned_slabs: Arc<tokio::sync::Semaphore>,
    inbound_limit: Arc<tokio::sync::Semaphore>,
    shutdown: tokio::sync::watch::Sender<bool>,
    traffic: Arc<Traffic>,
    punching: bool,
    reuse_local_port: bool,
    observations: Arc<TcpObservations>,
}

#[derive(Debug)]
struct PendingPaths<C = iroh::endpoint::WeakControlConnection> {
    routes: HashMap<usize, ActiveTcpRoutes<C>>,
}

impl<C> Default for PendingPaths<C> {
    fn default() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }
}

#[derive(Debug)]
struct ActiveTcpRoutes<C = iroh::endpoint::WeakControlConnection> {
    original: C,
    /// In-flight punch target addresses and their active reference counts.
    active_peers: HashMap<SocketAddr, usize>,
    /// Punch targets explicitly committed on this connection.
    committed_peers: BTreeSet<SocketAddr>,
    /// Uncommitted responder-side punch targets retained as validation-only
    /// against late peer probes, scoped strictly to those failed targets.
    rejected_peers: BTreeSet<SocketAddr>,
}

fn register_pending_route<C>(
    pending_paths: &Mutex<PendingPaths<C>>,
    connection_id: usize,
    peer: SocketAddr,
    is_open: impl Fn(&C) -> bool,
    make_original: impl FnOnce() -> C,
) {
    let mut paths = pending_paths.lock().unwrap();
    paths.routes.retain(|_, state| is_open(&state.original));
    let state = paths
        .routes
        .entry(connection_id)
        .or_insert_with(|| ActiveTcpRoutes {
            original: make_original(),
            active_peers: HashMap::new(),
            committed_peers: BTreeSet::new(),
            rejected_peers: BTreeSet::new(),
        });
    *state.active_peers.entry(peer).or_insert(0) += 1;
}

fn commit_pending_route<C>(
    pending_paths: &Mutex<PendingPaths<C>>,
    connection_id: usize,
    peer: SocketAddr,
) {
    let mut paths = pending_paths.lock().unwrap();
    if let Some(state) = paths.routes.get_mut(&connection_id) {
        if let Some(count) = state.active_peers.get_mut(&peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_peers.remove(&peer);
            }
        }
        state.rejected_peers.remove(&peer);
        state.committed_peers.insert(peer);
    }
}

fn drop_pending_route<C>(
    pending_paths: &Mutex<PendingPaths<C>>,
    connection_id: usize,
    peer: SocketAddr,
    local_opens: bool,
) {
    let mut paths = pending_paths.lock().unwrap();
    if let Some(state) = paths.routes.get_mut(&connection_id) {
        if let Some(count) = state.active_peers.get_mut(&peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_peers.remove(&peer);
            }
        }
        if !local_opens
            && !state.active_peers.contains_key(&peer)
            && !state.committed_peers.contains(&peer)
        {
            state.rejected_peers.insert(peer);
        }
        if state.active_peers.is_empty()
            && state.rejected_peers.is_empty()
            && state.committed_peers.is_empty()
        {
            paths.routes.remove(&connection_id);
        }
    }
}

fn qualify_pending_path<C>(
    from_punch_listener: bool,
    route_state: Option<&ActiveTcpRoutes<C>>,
    peer: SocketAddr,
) -> CustomPathQualification {
    if from_punch_listener {
        let committed = route_state.is_some_and(|state| {
            state.committed_peers.contains(&peer) && !state.active_peers.contains_key(&peer)
        });
        return if committed {
            CustomPathQualification::QualifiedShared
        } else {
            CustomPathQualification::ValidationOnly
        };
    }
    let Some(state) = route_state else {
        return CustomPathQualification::Unguarded;
    };
    if state.active_peers.contains_key(&peer)
        || (state.rejected_peers.contains(&peer) && !state.committed_peers.contains(&peer))
    {
        CustomPathQualification::ValidationOnly
    } else {
        CustomPathQualification::QualifiedShared
    }
}

impl Shared {
    fn channel_source(&self, peer: SocketAddr) -> Option<SocketAddr> {
        let channel = self.channels.lock().unwrap().get(&peer)?.clone();
        channel.lock().unwrap().local_addr
    }

    fn channel_from_punch_listener(&self, peer: SocketAddr) -> bool {
        let Some(channel) = self.channels.lock().unwrap().get(&peer).cloned() else {
            return false;
        };
        channel.lock().unwrap().from_punch_listener
    }

    fn local_for(&self, peer: SocketAddr) -> io::Result<SocketAddr> {
        self.locals
            .iter()
            .copied()
            .find(|local| local.is_ipv4() == peer.is_ipv4())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "TCP address family unavailable",
                )
            })
    }

    fn can_send_to(&self, peer: SocketAddr) -> bool {
        !is_excluded_virtual_ip(peer.ip())
            && self
                .local_for(peer)
                .is_ok_and(|local| !is_excluded_virtual_ip(local.ip()))
            && self
                .channel_source(peer)
                .is_none_or(|local| !is_excluded_virtual_ip(local.ip()))
    }

    fn path_qualification(
        &self,
        addr: &CustomAddr,
        connection_id: usize,
    ) -> CustomPathQualification {
        if !self.punching || addr.id() != DATA_TRANSPORT_ID {
            return CustomPathQualification::Unguarded;
        }
        let Ok(peer) = decode_custom(addr) else {
            return CustomPathQualification::Forbidden;
        };
        if !self.can_send_to(peer) {
            return CustomPathQualification::Forbidden;
        }
        let from_punch_listener = self.channel_from_punch_listener(peer);
        let paths = self.pending_paths.lock().unwrap();
        qualify_pending_path(from_punch_listener, paths.routes.get(&connection_id), peer)
    }

    fn associate_peer(&self, peer: SocketAddr) {
        let Some(channel) = self.channels.lock().unwrap().get(&peer).cloned() else {
            return;
        };
        let mut guard = channel.lock().unwrap();
        if guard.active {
            guard.quic_associated = true;
            guard.abandon_requested = false;
        }
    }

    fn abandon_peer(&self, peer: SocketAddr) {
        let mut channels = self.channels.lock().unwrap();
        let Some(channel) = channels.get(&peer).cloned() else {
            return;
        };
        let mut guard = channel.lock().unwrap();
        if guard.pending_owners != 0 {
            guard.abandon_requested = true;
            return;
        }
        if guard.dial_in_flight
            && !guard.active
            && !guard.quic_associated
            && !guard.established_data
        {
            // An older QUIC connection's drain completion can arrive after a new
            // outbound dial has already inserted a fresh unassociated channel.
            return;
        }
        guard.active = false;
        guard.inbound_preface = None;
        guard.abandon_requested = false;
        guard.dial_cancel.send_replace(true);
        guard.cancel.send_replace(true);
        guard.pending_queue.take();
        drop(guard);
        channels.remove(&peer);
    }
}

#[derive(Debug)]
struct TcpEndpoint {
    shared: Arc<Shared>,
    receiver: tokio::sync::mpsc::Receiver<Packet>,
    recv_batch: Vec<Packet>,
    addresses: Watchable<Vec<CustomAddr>>,
    accept_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    address_task: tokio::task::JoinHandle<()>,
    mapping: Option<Arc<TcpMapping>>,
}

#[derive(Debug)]
struct TcpMapping {
    client: portmapper::Client,
    // Network replacement and endpoint shutdown share one owner. Otherwise a
    // replacement could enqueue activation just after shutdown's deactivation.
    changes: tokio::sync::Mutex<()>,
}

impl CustomEndpointShutdown for TcpMapping {
    fn close(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                let _change = self.changes.lock().await;
                self.client.deactivate_and_wait().await;
            })
            .await;
        })
    }
}

#[derive(Debug)]
struct TcpCleanup {
    shared: Arc<Shared>,
    accept_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    mapping: Option<Arc<TcpMapping>>,
}

impl CustomEndpointShutdown for TcpCleanup {
    fn close(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            self.shared.shutdown.send_replace(true);
            let tasks: Vec<_> = std::mem::take(&mut *self.accept_tasks.lock().unwrap());
            for task in &tasks {
                task.abort();
            }
            for task in tasks {
                let _ = task.await;
            }
            self.shared.observations.slots.lock().unwrap().clear();
            self.shared.channels.lock().unwrap().clear();
            if let Some(mapping) = &self.mapping {
                mapping.close().await;
            }
        })
    }
}

impl Drop for TcpEndpoint {
    fn drop(&mut self) {
        self.shared.shutdown.send_replace(true);
        self.shared.observations.slots.lock().unwrap().clear();
        for task in self.accept_tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        self.address_task.abort();
        self.shared.channels.lock().unwrap().clear();
        if let Some(mapping) = self.mapping.take() {
            // Abrupt receiver drop still gives the owned lease a best-effort
            // release; graceful Endpoint::close already awaited this handler.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(1), mapping.close())
                            .await;
                });
            }
        }
        eprintln!("{}", self.shared.traffic.report());
    }
}

fn unavailable_family(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(rustix::io::Errno::AFNOSUPPORT.raw_os_error()) {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(10047) {
        return true;
    } // WSAEAFNOSUPPORT
    false
}

fn is_transient_accept_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::OutOfMemory
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        let errno = rustix::io::Errno::from_raw_os_error(code);
        if matches!(
            errno,
            rustix::io::Errno::MFILE
                | rustix::io::Errno::NFILE
                | rustix::io::Errno::NOBUFS
                | rustix::io::Errno::NOMEM
                | rustix::io::Errno::PROTO
                | rustix::io::Errno::CONNABORTED
                | rustix::io::Errno::INTR
                | rustix::io::Errno::AGAIN
                | rustix::io::Errno::NETDOWN
                | rustix::io::Errno::NOPROTOOPT
                | rustix::io::Errno::HOSTDOWN
                | rustix::io::Errno::HOSTUNREACH
                | rustix::io::Errno::OPNOTSUPP
                | rustix::io::Errno::NETUNREACH
        ) {
            return true;
        }
        #[cfg(target_os = "linux")]
        if errno == rustix::io::Errno::NONET {
            return true;
        }
    }
    #[cfg(windows)]
    if matches!(
        error.raw_os_error(),
        Some(10004 | 10024 | 10035 | 10053 | 10054 | 10055)
    ) {
        return true;
    }
    false
}

fn bind_listener(address: SocketAddr, reuse_local_port: bool) -> io::Result<TcpListener> {
    reject_excluded_address(address)?;
    let socket = socket2::Socket::new(
        if address.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        },
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    // On Unix, accepted connections can outlive the listener in TIME_WAIT.
    // Allow a restart on the same address without sharing a live listener.
    if cfg!(unix) || reuse_local_port {
        socket.set_reuse_address(true)?;
    }
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    if reuse_local_port {
        socket.set_reuse_port(true)?;
    }
    socket.bind(&address.into())?;
    socket.listen(64)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

impl CustomTransport for TcpTransport {
    fn bind_with_network_monitor(
        &self,
        config: &iroh::endpoint::PortmapperConfig,
        policy: &iroh::endpoint::RelayResourcePolicy,
        monitor: &Monitor,
    ) -> io::Result<Box<dyn CustomEndpoint>> {
        let mut transport = self.clone();
        if matches!(transport.address_source, TcpAddressSource::System) {
            transport.address_source =
                TcpAddressSource::Endpoint(monitor.interface_state(), monitor.network_activity());
        }
        transport.bind_with_portmapper_config(config, policy)
    }

    fn bind_with_portmapper_config(
        &self,
        config: &iroh::endpoint::PortmapperConfig,
        policy: &iroh::endpoint::RelayResourcePolicy,
    ) -> io::Result<Box<dyn CustomEndpoint>> {
        let mut transport = self.clone();
        let (cfg_upnp, cfg_pcp, cfg_nat_pmp) = config.protocols();
        transport.port_mapping.upnp &= cfg_upnp;
        transport.port_mapping.pcp &= cfg_pcp;
        transport.port_mapping.nat_pmp &= cfg_nat_pmp;
        transport.bind_policy = Some(policy.clone());
        transport.bind()
    }

    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        if matches!(self.bind_addr, SocketAddr::V6(addr) if addr.scope_id() != 0 || addr.flowinfo() != 0 || addr.ip().to_ipv4_mapped().is_some())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TCP carrier requires an unscoped, unmapped IPv6 address",
            ));
        }
        let requested = if self.dual_stack {
            vec![
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            ]
        } else {
            vec![self.bind_addr]
        };
        let mut listeners = Vec::new();
        let mut last_error = None;
        for address in requested {
            match bind_listener(address, self.reuse_local_port) {
                Ok(listener) => listeners.push(listener),
                Err(error) if self.dual_stack && unavailable_family(&error) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        if listeners.is_empty() {
            return Err(last_error.unwrap());
        }
        let locals = listeners
            .iter()
            .map(TcpListener::local_addr)
            .collect::<io::Result<Vec<_>>>()?;
        let local = locals[0];
        *self.bound_addr.lock().unwrap() = Some(local);
        let (incoming, receiver) = tokio::sync::mpsc::channel(INBOUND_QUEUE_DEPTH);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let shared = Arc::new(Shared {
            locals,
            network_changed: tokio::sync::Notify::new(),
            channels: Mutex::new(HashMap::new()),
            pending_paths: Mutex::new(PendingPaths::default()),
            incoming,
            pinned_slabs: Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
            inbound_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CIRCUITS)),
            shutdown,
            traffic: self.traffic.clone(),
            punching: self.punching,
            reuse_local_port: self.reuse_local_port,
            observations: self.observations.clone(),
        });
        *self.shared.lock().unwrap() = Arc::downgrade(&shared);
        let accept_tasks = listeners
            .into_iter()
            .map(|listener| {
                let weak = Arc::downgrade(&shared);
                let mut accept_shutdown = shared.shutdown.subscribe();
                tokio::spawn(async move {
                    loop {
                        let accepted = tokio::select! {
                            accepted = listener.accept() => accepted,
                            _ = accept_shutdown.changed() => break,
                        };
                        let (stream, _) = match accepted {
                            Ok(pair) => pair,
                            Err(err) => {
                                if *accept_shutdown.borrow() || weak.upgrade().is_none() {
                                    break;
                                }
                                if is_transient_accept_error(&err) {
                                    tracing::warn!(
                                        %err,
                                        "transient TCP listener accept error; backing off"
                                    );
                                    tokio::select! {
                                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                                        _ = accept_shutdown.changed() => break,
                                    }
                                    continue;
                                }
                                tracing::error!(
                                    %err,
                                    "fatal TCP listener accept error; stopping accept loop"
                                );
                                break;
                            }
                        };
                        let Some(shared) = weak.upgrade() else { break };
                        if let Ok(permit) = shared.inbound_limit.clone().try_acquire_owned() {
                            tokio::spawn(async move {
                                let _permit = permit;
                                run_stream(shared, stream, None, None).await;
                            });
                        } else {
                            shared
                                .traffic
                                .failed_circuits
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        let mapping = if (self.port_mapping.any_enabled() || self.port_mapping_hot_reconfigure)
            && local.is_ipv4()
            && self
                .bind_policy
                .as_ref()
                .is_none_or(|policy| policy.allows_custom(&TcpTransport::address(local)))
        {
            // Keep consent (or hot-reconfigure handle) even when the initial network
            // has no usable gateway. Stagger TCP probe startup by 75ms behind UDP so
            // low-end home routers do not see concurrent SSDP/SOAP spikes.
            let active = Arc::new(TcpMapping {
                client: portmapper::Client::new_with_probe_jitter(
                    portmapper::Config {
                        enable_upnp: self.port_mapping.upnp,
                        enable_pcp: self.port_mapping.pcp,
                        enable_nat_pmp: self.port_mapping.nat_pmp,
                        protocol: portmapper::Protocol::Tcp,
                    },
                    Duration::from_millis(75),
                ),
                changes: tokio::sync::Mutex::new(()),
            });
            *self.active_mapping.lock().unwrap() = Arc::downgrade(&active);
            Some(active)
        } else {
            None
        };
        let (addresses, address_task) = self
            .address_source
            .clone()
            .start_reconciliation(shared.clone(), mapping.clone());
        Ok(Box::new(TcpEndpoint {
            shared,
            receiver,
            recv_batch: Vec::new(),
            addresses,
            accept_tasks: Arc::new(Mutex::new(accept_tasks)),
            address_task,
            mapping,
        }))
    }
}

#[derive(Debug, Clone)]
enum TcpAddressSource {
    System,
    Endpoint(Direct<State>, Direct<u64>),
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    Unmonitored(Watchable<State>),
}

impl TcpAddressSource {
    // CustomTransport::bind is synchronous. netwatch has already used the
    // interfaces to rank this list; reclassifying the IPs loses tunnel scope.
    fn at_bind(&self, locals: &[SocketAddr]) -> TcpAddressSnapshot {
        use n0_watcher::Watcher;
        let ordered_ips = if locals.iter().any(|local| local.ip().is_unspecified()) {
            match self {
                Self::System => netwatch::ip::LocalAddresses::new().regular,
                Self::Endpoint(state, _) => {
                    return TcpAddressSnapshot::from_interfaces(state.clone().get());
                }
                #[cfg(any(test, feature = "miocube-test-hooks"))]
                Self::Unmonitored(state) => state.get().local_addresses.regular,
            }
        } else {
            Vec::new()
        };
        TcpAddressSnapshot {
            ordered_ips,
            interfaces: None,
        }
    }

    async fn monitor(&self) -> io::Result<Monitor> {
        match self {
            Self::Endpoint(..) => unreachable!("endpoint already owns the monitor"),
            Self::System => Monitor::new().await.map_err(io::Error::other),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            Self::Unmonitored(_) => Err(io::Error::other("injected TCP monitor failure")),
        }
    }

    async fn read_interfaces(&self) -> State {
        match self {
            Self::System | Self::Endpoint(..) => State::new().await,
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            Self::Unmonitored(state) => state.get(),
        }
    }

    fn start_reconciliation(
        self,
        shared: Arc<Shared>,
        mapping: Option<Arc<TcpMapping>>,
    ) -> (Watchable<Vec<CustomAddr>>, tokio::task::JoinHandle<()>) {
        use n0_watcher::Watcher;

        let mut shutdown = shared.shutdown.subscribe();
        let mut exclusions = watch_virtual_network_exclusion_epoch();
        let initial = self.at_bind(&shared.locals);
        let addresses = Watchable::new(initial.candidates(&shared.locals, None));
        let announced = addresses.clone();
        let task = tokio::spawn(async move {
            let mut monitored = match &self {
                Self::Endpoint(state, activity) => Some((None, state.clone().or(activity.clone()))),
                _ => match self.monitor().await {
                    Ok(monitor) => {
                        let updates = monitor.interface_state().or(monitor.network_activity());
                        Some((Some(monitor), updates))
                    }
                    Err(error) => {
                        tracing::warn!(%error, "TCP interface monitor unavailable");
                        None
                    }
                },
            };
            let mut external = mapping
                .as_ref()
                .map(|mapping| mapping.client.watch_external_address());
            let mut mapped_gateway = None;
            let local = shared.locals[0];
            while !*shutdown.borrow() {
                let state = match &mut monitored {
                    Some((_, updates)) => updates.get().0,
                    None => self.read_interfaces().await,
                };
                let snapshot = TcpAddressSnapshot::from_interfaces(state);
                snapshot.retire_stale_circuits(&shared);
                if let Some(mapping) = &mapping {
                    // Route-only changes can replace the source/gateway pair
                    // without changing the listener port or interface list.
                    let gateway = snapshot.mapping_gateway(local);
                    if gateway != mapped_gateway {
                        announced
                            .set(snapshot.candidates(&shared.locals, None))
                            .ok();
                        let _change = mapping.changes.lock().await;
                        let _ = tokio::time::timeout(
                            Duration::from_secs(1),
                            mapping.client.deactivate_and_wait(),
                        )
                        .await;
                        mapped_gateway = gateway;
                        if gateway.is_some() && !*shutdown.borrow() {
                            mapping
                                .client
                                .update_local_port(local.port().try_into().unwrap());
                        }
                    }
                }
                let external_addr = external
                    .as_mut()
                    .and_then(|watch| *watch.borrow_and_update())
                    .map(SocketAddr::V4);
                announced
                    .set(snapshot.candidates(&shared.locals, external_addr))
                    .ok();

                tokio::select! {
                    _ = shutdown.changed() => break,
                    change = exclusions.updated() => if change.is_err() { break },
                    _ = shared.network_changed.notified() => {
                        if let Some((Some(monitor), _)) = &monitored
                            && monitor.network_change().await.is_err()
                        {
                            monitored = None;
                        }
                        if let Some(mapping) = &mapping {
                            mapping.client.network_changed();
                        }
                    }
                    live = async {
                        match &mut monitored {
                            Some((_, updates)) => updates.updated().await.is_ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        if !live {
                            monitored = None;
                        }
                    }
                    _ = async {
                        match &mut external {
                            Some(watch) => { let _ = watch.changed().await; }
                            None => std::future::pending().await,
                        }
                    } => {}
                }
            }
        });
        (addresses, task)
    }
}

struct TcpAddressSnapshot {
    ordered_ips: Vec<IpAddr>,
    // Before the first full sample, a successful explicit bind is itself
    // evidence of source availability (including explicit loopback aliases).
    interfaces: Option<State>,
}

impl TcpAddressSnapshot {
    fn from_interfaces(state: State) -> Self {
        let ordered_ips = state
            .ordered_local_ips()
            .into_iter()
            .filter(|ip| state.is_live_global_ip_routable(*ip))
            .collect();
        Self {
            // Re-evaluate current exclusions even if the OS state is unchanged.
            ordered_ips,
            interfaces: Some(state),
        }
    }

    fn has_source(&self, source: IpAddr) -> bool {
        if is_excluded_virtual_ip(source) {
            return false;
        }
        let Some(state) = &self.interfaces else {
            return true;
        };
        state.interfaces.values().any(|interface| {
            interface.is_up()
                && !is_excluded_virtual_interface(interface)
                && interface.addrs().any(|address| {
                    address.addr() == source
                        || matches!(
                            (address, source),
                            (netwatch::interfaces::IpNet::V4(network), IpAddr::V4(ip))
                                if ip.is_loopback() && network.contains(&ip)
                        )
                })
        })
    }

    fn retire_stale_circuits(&self, shared: &Shared) {
        let channels = shared
            .channels
            .lock()
            .unwrap()
            .iter()
            .map(|(peer, channel)| (*peer, channel.clone()))
            .collect::<Vec<_>>();
        for (peer, channel) in channels {
            let channel = channel.lock().unwrap();
            if is_excluded_virtual_ip(peer.ip())
                || channel
                    .local_addr
                    .is_some_and(|local| !self.has_source(local.ip()))
            {
                channel.cancel.send_replace(true);
            }
        }
    }

    fn candidates(&self, locals: &[SocketAddr], external: Option<SocketAddr>) -> Vec<CustomAddr> {
        use iroh::address_scope::is_advertisable_ip;

        let mut addrs = Vec::new();
        // Traverse IPs first to preserve netwatch's order across both families.
        for &ip in &self.ordered_ips {
            if !is_advertisable_ip(ip) {
                continue;
            }
            for local in locals {
                if local.ip().is_unspecified() && local.is_ipv4() == ip.is_ipv4() {
                    addrs.push(SocketAddr::new(ip, local.port()));
                }
            }
        }
        for &local in locals {
            if !local.ip().is_unspecified()
                && self.has_source(local.ip())
                && (is_advertisable_ip(local.ip()) || local.ip().is_loopback())
                && !addrs.contains(&local)
            {
                addrs.push(local);
            }
        }
        if let Some(address) = external
            && is_advertisable_ip(address.ip())
            && !addrs.contains(&address)
            && let Some(state) = &self.interfaces
        {
            addrs.push(address);
            state.sort_socket_addrs(&mut addrs, None);
        }
        addrs.into_iter().map(TcpTransport::address).collect()
    }

    fn mapping_gateway(&self, listener: SocketAddr) -> Option<(Ipv4Addr, Ipv4Addr)> {
        let router = netwatch::interfaces::HomeRouter::new()?;
        let (Some(IpAddr::V4(source)), IpAddr::V4(gateway)) = (router.my_ip, router.gateway) else {
            return None;
        };
        // Explicit listeners cannot receive a mapping on another interface.
        (listener.is_ipv4()
            && !is_excluded_virtual_ip(gateway.into())
            && (listener.ip().is_unspecified() || listener.ip() == source)
            && self.has_source(source.into()))
        .then_some((source, gateway))
    }
}

impl CustomEndpoint for TcpEndpoint {
    fn max_transmit_segments(&self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::new(10).unwrap()
    }

    fn shutdown_handler(&self) -> Option<Arc<dyn CustomEndpointShutdown>> {
        Some(Arc::new(TcpCleanup {
            shared: self.shared.clone(),
            accept_tasks: self.accept_tasks.clone(),
            mapping: self.mapping.clone(),
        }))
    }

    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(TcpSender(self.shared.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let max_batch = bufs.len().min(metas.len()).min(infos.len());
        if max_batch == 0 {
            return Poll::Ready(Ok(0));
        }
        loop {
            self.recv_batch.clear();
            match self
                .receiver
                .poll_recv_many(cx, &mut self.recv_batch, max_batch)
            {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(0) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "TCP carrier closed",
                    )));
                }
                Poll::Ready(_) => {
                    let mut delivered = 0;
                    for packet in self.recv_batch.drain(..) {
                        let len = packet.bytes.len();
                        if len > bufs[delivered].len()
                            || is_excluded_virtual_ip(packet.source.ip())
                            || is_excluded_virtual_ip(packet.local.ip())
                        {
                            continue;
                        }
                        bufs[delivered][..len].copy_from_slice(&packet.bytes);
                        metas[delivered] = noq_udp::RecvMeta::default();
                        metas[delivered].len = len;
                        metas[delivered].stride = len;
                        infos[delivered] = RecvInfo::new(
                            TcpTransport::address(packet.source),
                            Some(TcpTransport::address(packet.local)),
                        );
                        delivered += 1;
                    }
                    if delivered > 0 {
                        return Poll::Ready(Ok(delivered));
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct TcpSender(Arc<Shared>);

impl CustomSender for TcpSender {
    fn network_changed(&self) {
        self.0.network_changed.notify_one();
    }

    fn network_path_is_current(
        &self,
        address: &CustomAddr,
        local_ips: &std::collections::HashSet<std::net::IpAddr>,
    ) -> bool {
        decode_custom(address)
            .ok()
            .filter(|peer| !is_excluded_virtual_ip(peer.ip()))
            .and_then(|peer| self.0.channel_source(peer))
            .is_some_and(|source| {
                !is_excluded_virtual_ip(source.ip()) && local_ips.contains(&source.ip())
            })
    }

    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        decode_custom(addr).is_ok_and(|peer| self.0.can_send_to(peer))
    }

    fn path_qualification(
        &self,
        addr: &CustomAddr,
        connection_id: usize,
    ) -> CustomPathQualification {
        self.0.path_qualification(addr, connection_id)
    }

    fn path_associated(&self, addr: &CustomAddr) {
        if addr.id() == TRANSPORT_ID
            && let Ok(peer) = decode_custom(addr)
        {
            self.0.associate_peer(peer);
        }
    }

    fn path_abandoned(&self, addr: &CustomAddr) {
        if addr.id() == TRANSPORT_ID
            && let Ok(peer) = decode_custom(addr)
        {
            self.0.abandon_peer(peer);
        }
    }

    fn poll_send(
        &self,
        cx: &mut Context,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let target = match decode_custom(dst) {
            Ok(addr) => addr,
            Err(err) => return Poll::Ready(Err(err)),
        };
        if let Err(error) = reject_excluded_address(target) {
            return Poll::Ready(Err(error));
        }
        if self.0.local_for(target).is_err() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TCP carrier address family mismatch",
            )));
        }
        let valid_len = match transmit.segment_size {
            Some(stride) => {
                !transmit.contents.is_empty()
                    && stride > 0
                    && stride <= MAX_FRAME
                    && transmit.contents.len().div_ceil(stride) <= MAX_GSO_SEGMENTS
            }
            None => !transmit.contents.is_empty() && transmit.contents.len() <= MAX_FRAME,
        };
        if !valid_len {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "oversized QUIC packet",
            )));
        }
        let channel = match ensure_channel(&self.0, target) {
            Ok(channel) => channel,
            Err(error) => return Poll::Ready(Err(error)),
        };
        let mut channel = channel.lock().unwrap();
        if let Some(local) = channel.local_addr {
            reject_excluded_address(local)?;
        }
        if channel.pending_owners == 0 && channel.active {
            channel.abandon_requested = false;
        }
        match Pin::new(&mut channel.sender).poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TCP carrier closed",
            ))),
            Poll::Ready(Ok(())) => {
                let Some(packet) =
                    QueuedPacket::try_new(transmit, &channel.credit, &self.0.traffic, cx)
                else {
                    return Poll::Pending;
                };
                Pin::new(&mut channel.sender)
                    .start_send(packet)
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "TCP carrier closed"))?;
                Poll::Ready(Ok(()))
            }
        }
    }
}

#[cfg(windows)]
async fn maybe_pin_windows_tcp_socket_to_physical_interface(
    socket: &TcpSocket,
    local: SocketAddr,
) {
    use std::num::NonZeroU32;
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, setsockopt,
    };

    let source = local.ip().to_canonical();
    if source.is_unspecified() || source.is_loopback() {
        return;
    }
    let state = netwatch::interfaces::State::new().await;
    let Some(ifindex) = state.interfaces.values().find_map(|iface| {
        let matches = iface.is_up()
            && !iface.is_tunnel()
            && !netwatch::interfaces::is_excluded_virtual_interface(iface)
            && iface.index() != 0
            && iface.addrs().any(|net| net.addr().to_canonical() == source);
        matches.then(|| iface.index())
    }) else {
        return;
    };
    let Some(non_zero) = NonZeroU32::new(ifindex) else {
        return;
    };
    let raw = socket.as_raw_socket() as usize;
    if local.is_ipv4() {
        let opt = non_zero.get().to_be_bytes();
        // SAFETY: `raw` is a live Winsock IPv4 TCP socket handle and `opt` is a 4-byte buffer.
        let _ = unsafe {
            setsockopt(
                raw,
                IPPROTO_IP,
                IP_UNICAST_IF,
                opt.as_ptr(),
                opt.len() as i32,
            )
        };
    } else {
        let opt = non_zero.get().to_ne_bytes();
        // SAFETY: `raw` is a live Winsock IPv6 TCP socket handle and `opt` is a 4-byte buffer.
        let _ = unsafe {
            setsockopt(
                raw,
                IPPROTO_IPV6,
                IPV6_UNICAST_IF,
                opt.as_ptr(),
                opt.len() as i32,
            )
        };
    }
}

async fn connect_from_listener(local: SocketAddr, target: SocketAddr) -> io::Result<TcpStream> {
    check_tcp_route(local, target)?;
    let socket = if local.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    socket.set_reuseport(true)?;
    #[cfg(windows)]
    maybe_pin_windows_tcp_socket_to_physical_interface(&socket, local).await;
    socket.bind(local)?;
    #[cfg(feature = "nat-lab-test-hooks")]
    eprintln!("TCP_DIAL_START local={local} target={target}");
    let stream = socket.connect(target).await?;
    reject_excluded_address(stream.local_addr()?)?;
    #[cfg(feature = "nat-lab-test-hooks")]
    eprintln!(
        "TCP_DIAL_CONNECTED local={} remote={}",
        stream.local_addr()?,
        stream.peer_addr()?
    );
    Ok(stream)
}

fn ensure_channel(shared: &Arc<Shared>, target: SocketAddr) -> io::Result<Arc<Mutex<Channel>>> {
    ensure_channel_from(shared, target, None)
}
fn ensure_channel_from(
    shared: &Arc<Shared>,
    target: SocketAddr,
    source: Option<SocketAddr>,
) -> io::Result<Arc<Mutex<Channel>>> {
    reject_excluded_address(target)?;
    if let Some(source) = source {
        reject_excluded_address(source)?;
    }
    let channel = {
        let mut channels = shared.channels.lock().unwrap();
        let stale_closed = channels.get(&target).is_some_and(|existing| {
            let guard = existing.lock().unwrap();
            guard.sender.is_closed()
                || *guard.cancel.borrow()
                || (!guard.active && !guard.dial_in_flight && guard.owners == 0)
        });
        if stale_closed {
            channels.remove(&target);
        }
        if !channels.contains_key(&target) && channels.len() >= MAX_CIRCUITS {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "too many TCP circuits",
            ));
        }
        channels
            .entry(target)
            .or_insert_with(|| {
                let (sender, receiver) = mpsc::channel(OUTBOUND_QUEUE_DEPTH);
                let channel = channel(sender,receiver);
                channel.lock().unwrap().dial_in_flight = true;
                let dial_guard = DialInFlightGuard(channel.clone());
                let shared = shared.clone();
                let task_channel = channel.clone();
                let mut cancel=channel.lock().unwrap().cancel.subscribe();
                let mut dial_cancel=channel.lock().unwrap().dial_cancel.subscribe();
                let mut shutdown=shared.shutdown.subscribe();
                tokio::spawn(async move {
                    let dial_guard = dial_guard;
                    let connecting=tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        reject_excluded_address(target)?;
                        if let Some(local) = source {
                            if !shared.reuse_local_port {
                                return Err(io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    "TCP source binding requires retained transport port reuse",
                                ));
                            }
                            connect_from_listener(local, target).await
                        } else {
                            let wildcard = if target.is_ipv4() {
                                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
                            } else {
                                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
                            };
                            check_tcp_route(wildcard, target)?;
                            let stream = TcpStream::connect(target).await?;
                            reject_excluded_address(stream.local_addr()?)?;
                            Ok(stream)
                        }
                    });
                    let result=tokio::select! {
                        result=connecting=>result,
                        _=wait_flag(&mut cancel)=>Ok(Err(io::Error::new(io::ErrorKind::Interrupted,"TCP attempt canceled"))),
                        _=wait_flag(&mut shutdown)=>Ok(Err(io::Error::new(io::ErrorKind::Interrupted,"TCP endpoint closed"))),
                        _=wait_flag(&mut dial_cancel)=>Ok(Err(io::Error::new(io::ErrorKind::Interrupted,"TCP incoming circuit won"))),
                    };
                    match result {
                        Ok(Ok(stream)) => {
                            run_stream(
                                shared,
                                stream,
                                Some(OutboundCircuit {
                                    peer: target,
                                    channel: task_channel,
                                    advertised_port: source.map(|addr| addr.port()),
                                    _dial_guard: dial_guard,
                                }),
                                None,
                            )
                            .await
                        }
                        result => {
                            drop(dial_guard);
                            if !remove_inactive_channel(&shared, target, &task_channel) {
                                return;
                            }
                            let err = match result {
                                Ok(Err(err)) => err,
                                Err(_) => {
                                    io::Error::new(io::ErrorKind::TimedOut, "TCP connect timeout")
                                }
                                Ok(Ok(_)) => unreachable!(),
                            };
                            shared
                                .traffic
                                .cancelled_circuits
                                .fetch_add(u64::from(err.kind()==io::ErrorKind::Interrupted), Ordering::Relaxed);
                            shared.traffic.failed_circuits
                                .fetch_add(u64::from(err.kind()!=io::ErrorKind::Interrupted), Ordering::Relaxed);
                            eprintln!("TCP_CLOSE peer={target} result={err}");
                        }
                    }
                });
                channel
            })
            .clone()
    };
    Ok(channel)
}

fn remove_channel(shared: &Shared, peer: SocketAddr, channel: &Arc<Mutex<Channel>>) {
    let mut channels = shared.channels.lock().unwrap();
    if channels
        .get(&peer)
        .is_some_and(|current| Arc::ptr_eq(current, channel))
    {
        let mut prepared = channel.lock().unwrap();
        prepared.active = false;
        prepared.inbound_preface = None;
        if prepared.owners != 0 && !prepared.established_data && prepared.pending_queue.is_some() {
            // A failed physical dial still belongs to this preparation lease.
            // Preserve its queue so an incoming socket can still win. Once an
            // active stream has consumed and dropped `pending_queue`, its
            // sender is closed and must be evicted for fresh circuits.
            return;
        }
        prepared.pending_queue.take();
        drop(prepared);
        channels.remove(&peer);
    }
    drop(channels);
    shared
        .pending_paths
        .lock()
        .unwrap()
        .routes
        .retain(|_, state| state.original.is_open());
}

/// Atomically remove `channel` under the state lock only if it is still the
/// installed entry for `peer` AND has not been activated (e.g. by a racing
/// inbound simultaneous-open socket). Returns `true` if `channel` remained
/// inactive, or `false` if it was already activated.
fn remove_inactive_channel(
    shared: &Shared,
    peer: SocketAddr,
    channel: &Arc<Mutex<Channel>>,
) -> bool {
    let still_inactive;
    {
        let mut channels = shared.channels.lock().unwrap();
        if channels
            .get(&peer)
            .is_some_and(|current| Arc::ptr_eq(current, channel))
        {
            let mut prepared = channel.lock().unwrap();
            if prepared.active {
                return false;
            }
            still_inactive = true;
            if prepared.owners != 0
                && !prepared.established_data
                && prepared.pending_queue.is_some()
            {
                return true;
            }
            prepared.pending_queue.take();
            drop(prepared);
            channels.remove(&peer);
        } else {
            still_inactive = !channel.lock().unwrap().active;
        }
    }
    shared
        .pending_paths
        .lock()
        .unwrap()
        .routes
        .retain(|_, state| state.original.is_open());
    still_inactive
}

async fn wait_flag(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&flag| flag).await;
}

fn configure_tcp_stream(stream: &TcpStream) -> io::Result<()> {
    // QUIC schedules its own ACKs and paced datagrams. Holding a short
    // carrier frame for a TCP ACK delays progress in both directions.
    stream.set_nodelay(true)?;
    let sock_ref = socket2::SockRef::from(stream);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_IDLE)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    if let Err(err) = sock_ref.set_tcp_keepalive(&keepalive) {
        tracing::debug!(%err, "TCP keepalive option unsupported; continuing without keepalive");
    }
    Ok(())
}

async fn read_framed_packets<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    peer: SocketAddr,
    local: SocketAddr,
    incoming: &tokio::sync::mpsc::Sender<Packet>,
    pinned_slabs: &Arc<tokio::sync::Semaphore>,
    traffic: &Arc<Traffic>,
    partial_frame_timeout: Duration,
    unassociated_timeout: Option<Duration>,
    mut is_associated: impl FnMut() -> bool,
) -> io::Result<()> {
    // A reader reuses the residual tail. Dense reads share one bounded
    // slab; a sparse arrival never owns that slab in the inbound queue.
    let mut read_buf = BytesMut::with_capacity(READ_SLAB_BYTES);
    let mut unassociated_deadline =
        unassociated_timeout.map(|timeout| tokio::time::Instant::now() + timeout);
    loop {
        if unassociated_deadline.is_some() && is_associated() {
            unassociated_deadline = None;
        }
        while read_buf.len() >= 2 {
            if let Some(deadline) = unassociated_deadline {
                if is_associated() {
                    unassociated_deadline = None;
                } else if tokio::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TCP unassociated circuit timeout",
                    ));
                }
            }
            let len = u16::from_be_bytes([read_buf[0], read_buf[1]]) as usize;
            if len == 0 || len > MAX_FRAME {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid TCP frame length",
                ));
            }
            if read_buf.len() < 2 + len {
                break;
            }
            read_buf.advance(2);
            let slab = if read_buf.len() >= READ_SLAB_BYTES / 2 {
                pinned_slabs.clone().try_acquire_owned().ok()
            } else {
                None
            };
            let bytes = if slab.is_some() {
                read_buf.split_to(len).freeze()
            } else {
                let bytes = Bytes::copy_from_slice(&read_buf[..len]);
                read_buf.advance(len);
                bytes
            };
            traffic.received_packets.fetch_add(1, Ordering::Relaxed);
            traffic
                .received_bytes
                .fetch_add(len as u64, Ordering::Relaxed);
            match tokio::time::timeout(
                Duration::from_secs(5),
                incoming.send(Packet::new(peer, local, bytes, slab, traffic.clone())),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "iroh receiver closed",
                    ));
                }
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "iroh receiver backpressure timeout",
                    ));
                }
            }
            if unassociated_deadline.is_some() && is_associated() {
                unassociated_deadline = None;
            }
        }
        if unassociated_deadline.is_some() && is_associated() {
            unassociated_deadline = None;
        }
        if read_buf.is_empty() {
            read_buf.clear();
            if read_buf.capacity() < 2 && !read_buf.try_reclaim(READ_SLAB_BYTES) {
                read_buf = BytesMut::with_capacity(READ_SLAB_BYTES);
            }
            if let Some(deadline) = unassociated_deadline {
                match tokio::time::timeout_at(deadline, reader.read_buf(&mut read_buf)).await {
                    Ok(Ok(0)) => return Ok(()),
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        if is_associated() {
                            unassociated_deadline = None;
                        } else {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "TCP unassociated circuit timeout",
                            ));
                        }
                    }
                }
            } else {
                // No fixed idle timeout while waiting for the next frame header
                // once QUIC association is established: unidirectional bursts may
                // stay silent on the reverse path while OS TCP Keepalive and QUIC
                // path probes monitor liveness.
                match reader.read_buf(&mut read_buf).await {
                    Ok(0) => return Ok(()),
                    Ok(_) => {}
                    Err(err) => return Err(err),
                }
            }
        } else {
            let required = if read_buf.len() < 2 {
                2
            } else {
                2 + usize::from(u16::from_be_bytes([read_buf[0], read_buf[1]]))
            };
            if read_buf.capacity() < required && !read_buf.try_reclaim(required - read_buf.len()) {
                let mut next = BytesMut::with_capacity(READ_SLAB_BYTES);
                next.extend_from_slice(&read_buf);
                read_buf = next;
            }
            let partial_deadline = tokio::time::Instant::now() + partial_frame_timeout;
            let (deadline, waiting_association) = match unassociated_deadline {
                Some(assoc_deadline) if assoc_deadline < partial_deadline => (assoc_deadline, true),
                _ => (partial_deadline, false),
            };
            match tokio::time::timeout_at(deadline, reader.read_buf(&mut read_buf)).await {
                Ok(Ok(0)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated TCP frame",
                    ));
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    if waiting_association && is_associated() {
                        unassociated_deadline = None;
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        if waiting_association {
                            "TCP unassociated circuit timeout"
                        } else {
                            "TCP partial frame timeout"
                        },
                    ));
                }
            }
        }
    }
}

async fn run_stream(
    shared: Arc<Shared>,
    mut stream: TcpStream,
    outbound: Option<OutboundCircuit>,
    inbound_listener_port: Option<u16>,
) {
    let outbound_cleanup = outbound
        .as_ref()
        .map(|circuit| (circuit.peer, circuit.channel.clone()));
    let mut shutdown = shared.shutdown.subscribe();
    let mut owns_channel = false;
    let mut early_cancel = outbound
        .as_ref()
        .map(|circuit| circuit.channel.lock().unwrap().cancel.subscribe());
    let result = async {
        if *shutdown.borrow() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "TCP endpoint closed"));
        }
        if early_cancel.as_ref().is_some_and(|cancel|*cancel.borrow()) {return Err(io::Error::new(io::ErrorKind::Interrupted,"TCP attempt canceled"));}
        configure_tcp_stream(&stream)?;
        let socket_local = stream.local_addr()?;
        reject_excluded_address(socket_local)?;
        reject_excluded_address(stream.peer_addr()?)?;
        // This guard follows the real connected socket while its carrier
        // preface is still pending. A tentative lease may release physical
        // punching now without exposing the circuit for QUIC packets.
        let handshake = Arc::new(TcpHandshake {
            local_addr: socket_local,
        });
        let early_channel = outbound
            .as_ref()
            .map(|circuit| circuit.channel.clone())
            .or_else(|| {
                shared
                    .channels
                    .lock()
                    .unwrap()
                    .get(&stream.peer_addr().ok()?)
                    .cloned()
            });
        if let Some(channel) = &early_channel {
            channel.lock().unwrap().retain_handshake(&handshake);
        }
        let local = shared.local_for(socket_local)?;
        let advertised_port = outbound
            .as_ref()
            .and_then(|circuit| circuit.advertised_port)
            .or(inbound_listener_port)
            .unwrap_or_else(|| local.port());
        let advertised = SocketAddr::new(socket_local.ip(), advertised_port);
        let mut preface = vec![0; if local.is_ipv4() { 6 } else { 18 }];
        tokio::select! {
            result = async {
                reject_excluded_address(advertised)?;
                tokio::time::timeout(std::time::Duration::from_secs(5), stream.write_all(&encode(advertised)))
                    .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP preface write timeout"))??;
                tokio::time::timeout(std::time::Duration::from_secs(5), stream.read_exact(&mut preface))
                    .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP preface read timeout"))??;
                Ok::<(), io::Error>(())
            } => result?,
            _ = wait_flag(&mut shutdown) => return Err(io::Error::new(io::ErrorKind::Interrupted, "TCP endpoint closed")),
            _ = async {match &mut early_cancel {Some(cancel)=>wait_flag(cancel).await,None=>std::future::pending::<()>().await}} => return Err(io::Error::new(io::ErrorKind::Interrupted, "TCP attempt canceled")),
        }
        let remote = decode(&preface)?;
        let is_inbound = outbound.is_none();
        let socket_peer = stream.peer_addr()?;
        let (peer, channel, _outbound_dial_guard) = if let Some(circuit) = outbound {
            // The dialed route may be a gateway mapping. Its private preface
            // is only an untrusted return hint, never endpoint authentication.
            // Keep responses on this circuit under the original dialed route;
            // inner iroh TLS authenticates the requested endpoint identity.
            (circuit.peer, circuit.channel, Some(circuit._dial_guard))
        } else {
            // An ordinary reverse dial comes from an ephemeral port. Its
            // listener hint may name our still-live outbound circuit, whose
            // queue belongs to a different socket. Only a punch can match a
            // translated port to an existing channel via the untrusted hint.
            let mut channels = shared.channels.lock().unwrap();
            let peer = if shared.punching
                && socket_peer.port() != remote.port()
                && !channels.contains_key(&socket_peer)
                && !is_excluded_virtual_ip(remote.ip())
                && channels.get(&remote).is_some_and(|existing| {
                    let guard = existing.lock().unwrap();
                    !guard.active && guard.pending_queue.is_some()
                })
            {
                remote
            } else {
                socket_peer
            };
            if let Some(existing) = channels.get(&peer) {
                existing
                    .lock()
                    .unwrap()
                    .allows_inbound_attach(socket_peer, peer)?;
                (peer, existing.clone(), None)
            } else {
                if channels.len() >= MAX_CIRCUITS {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "TCP peer circuit unavailable",
                    ));
                }
                let channel = channels
                    .entry(peer)
                    .or_insert_with(|| {
                        let (sender, receiver) = mpsc::channel(OUTBOUND_QUEUE_DEPTH);
                        channel(sender, receiver)
                    })
                    .clone();
                (peer, channel, None)
            }
        };
        let (mut queue, unassociated_timeout) = {
            let mut channel = channel.lock().unwrap();
            if *channel.cancel.borrow() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "TCP attempt canceled",
                ));
            }
            if is_inbound {
                channel.allows_inbound_attach(socket_peer, peer)?;
            }
            let queue = channel.pending_queue.take().ok_or_else(|| {
                io::Error::new(io::ErrorKind::AlreadyExists, "TCP circuit already active")
            })?;
            channel.active = true;
            channel.readiness.send_replace(());
            channel.inbound_preface = is_inbound.then_some(remote);
            channel.local_addr = Some(socket_local);
            if inbound_listener_port.is_some() {
                channel.from_punch_listener = true;
            }
            if !is_inbound || socket_peer == peer {
                channel.dial_in_flight = false;
                channel.dial_cancel.send_replace(true);
            }
            let unassociated_inbound = is_inbound && !channel.is_associated();
            (queue, unassociated_inbound.then_some(FIRST_FRAME_TIMEOUT))
        };
        drop(_outbound_dial_guard);
        owns_channel=true;
        let mut circuit_cancel = channel.lock().unwrap().cancel.subscribe();
        let mut writer_cancel = channel.lock().unwrap().cancel.subscribe();
        let mut writer_shutdown = shared.shutdown.subscribe();
        let (writer_stop_tx, mut writer_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (mut reader, mut writer) = stream.into_split();
        let traffic = shared.traffic.clone();
        let check_path = move || -> io::Result<()> {
            reject_excluded_address(socket_local)?;
            reject_excluded_address(socket_peer)?;
            reject_excluded_address(peer)
        };
        let mut exclusions = watch_virtual_network_exclusion_epoch();
        let mut writer_task = tokio::spawn(async move {
            let mut batch = Vec::with_capacity(MAX_WRITE_BATCH_FRAMES);
            let mut deferred: Option<QueuedPacket> = None;
            loop {
                if *writer_cancel.borrow() || *writer_shutdown.borrow() {
                    let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
                    return Ok::<(), io::Error>(());
                }
                let first = match deferred.take() {
                    Some(packet) => packet,
                    None => {
                        tokio::select! {
                            biased;
                            _ = &mut writer_stop_rx => {
                                let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
                                return Ok::<(), io::Error>(());
                            }
                            _ = wait_flag(&mut writer_cancel) => {
                                let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
                                return Ok::<(), io::Error>(());
                            }
                            _ = wait_flag(&mut writer_shutdown) => {
                                let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
                                return Ok::<(), io::Error>(());
                            }
                            next = queue.next() => match next {
                                Some(packet) => packet,
                                None => {
                                    let _ = tokio::time::timeout(Duration::from_millis(200), writer.shutdown()).await;
                                    return Ok::<(), io::Error>(());
                                }
                            }
                        }
                    }
                };
                let mut batch_frames = first.frames;
                let mut encoded = first.framed.len();
                batch.push(first);
                while batch_frames < MAX_WRITE_BATCH_FRAMES as u64 && encoded < IO_BUFFER_CAPACITY {
                    let Ok(packet) = queue.try_recv() else { break };
                    if batch_frames + packet.frames > MAX_WRITE_BATCH_FRAMES as u64
                        || encoded + packet.framed.len() > IO_BUFFER_CAPACITY
                    {
                        deferred = Some(packet);
                        break;
                    }
                    batch_frames += packet.frames;
                    encoded += packet.framed.len();
                    batch.push(packet);
                }
                let batch_bytes = encoded as u64 - 2 * batch_frames;
                let mut slices = [io::IoSlice::new(&[]); MAX_WRITE_BATCH_FRAMES];
                for (slot, packet) in slices.iter_mut().zip(&batch) {
                    *slot = io::IoSlice::new(&packet.framed);
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        biased;
                        _ = wait_flag(&mut writer_cancel) => Err(io::Error::other("TCP circuit canceled")),
                        _ = wait_flag(&mut writer_shutdown) => Err(io::ErrorKind::BrokenPipe.into()),
                        _ = &mut writer_stop_rx => Err(io::ErrorKind::BrokenPipe.into()),
                        result = write_checked_batch(&writer, &slices[..batch.len()], check_path) => result,
                    }
                }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP write timeout"))??;
                batch.clear();
                traffic
                    .sent_packets
                    .fetch_add(batch_frames, Ordering::Relaxed);
                traffic
                    .sent_bytes
                    .fetch_add(batch_bytes, Ordering::Relaxed);
            }
        });
        let recv_local = if socket_local.ip().is_unspecified() {
            local
        } else {
            SocketAddr::new(socket_local.ip(), local.port())
        };
        let read_packets = read_framed_packets(
            &mut reader,
            peer,
            recv_local,
            &shared.incoming,
            &shared.pinned_slabs,
            &shared.traffic,
            PARTIAL_FRAME_TIMEOUT,
            unassociated_timeout,
            || channel.lock().unwrap().is_associated(),
        );
        let mut writer_finished = false;
        let read_result = tokio::select! {
            result = async {
                use n0_watcher::Watcher;
                loop {
                    check_path()?;
                    exclusions.updated().await.map_err(io::Error::other)?;
                }
            } => result,
            result = read_packets => result,
            result = &mut writer_task => {
                writer_finished = true;
                result.unwrap_or_else(|error| Err(io::Error::other(error)))
            }
            _ = wait_flag(&mut shutdown) => Err(io::Error::new(io::ErrorKind::Interrupted, "TCP endpoint closed")),
            _ = wait_flag(&mut circuit_cancel) => Err(io::Error::new(io::ErrorKind::Interrupted, "TCP attempt canceled")),
        };
        if !writer_finished && check_path().is_err() {
            writer_task.abort();
            let _ = writer_task.await;
        } else if !writer_finished {
            let _ = writer_stop_tx.send(());
            if tokio::time::timeout(Duration::from_millis(250), &mut writer_task)
                .await
                .is_err()
            {
                writer_task.abort();
            }
        }
        remove_channel(&shared, peer, &channel);
        read_result
    }
    .await;
    if let Some((peer, channel)) = outbound_cleanup {
        if owns_channel {
            remove_channel(&shared, peer, &channel);
        } else {
            remove_inactive_channel(&shared, peer, &channel);
        }
    }
    match result {
        Ok(()) => {
            shared
                .traffic
                .closed_circuits
                .fetch_add(1, Ordering::Relaxed);
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {
            shared
                .traffic
                .cancelled_circuits
                .fetch_add(1, Ordering::Relaxed);
            eprintln!("TCP_CLOSE result=cancelled");
        }
        Err(err) => {
            shared
                .traffic
                .failed_circuits
                .fetch_add(1, Ordering::Relaxed);
            eprintln!("TCP_CLOSE result={err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn virtual_network_exclusions_block_tcp_candidates_and_dials() {
        use iroh::address_scope::{
            VirtualNetworkExclusionSpec, register_virtual_network_exclusion,
        };
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State,
        };

        let _exclusion = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            ipv4_cidrs: vec![
                (Ipv4Addr::new(100, 127, 248, 0), 24),
                (Ipv4Addr::new(127, 127, 248, 0), 24),
            ],
            ..Default::default()
        });
        let excluded: SocketAddr = "100.127.248.2:4433".parse().unwrap();
        let excluded_loopback: SocketAddr = "127.127.248.2:4433".parse().unwrap();
        let allowed: SocketAddr = "192.168.249.2:4433".parse().unwrap();
        let state = State::from_interfaces(
            vec![Interface::from_spec(InterfaceSpec {
                name: "tcp-exclusion-test".into(),
                index: 4_000_000_002,
                is_up: true,
                kind: InterfaceKind::Regular,
                addrs: vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 127, 248, 2), 24).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(127, 0, 0, 1), 8).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 249, 2), 24).unwrap()),
                ],
                ..Default::default()
            })],
            None,
        );
        let locals = [
            excluded,
            excluded_loopback,
            allowed,
            "0.0.0.0:4433".parse().unwrap(),
        ];
        let source = TcpAddressSource::Unmonitored(Watchable::new(state.clone()));
        let initial = source.at_bind(&locals).candidates(&locals, None);
        let collected =
            TcpAddressSnapshot::from_interfaces(state).candidates(&locals, Some(excluded));
        for candidates in [&initial, &collected] {
            let addresses: Vec<_> = candidates
                .iter()
                .map(|addr| TcpTransport::socket_addr(addr).unwrap())
                .collect();
            assert!(!addresses.contains(&excluded));
            assert!(!addresses.contains(&excluded_loopback));
            assert!(addresses.contains(&allowed));
        }

        let transport =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let _endpoint = transport.bind().unwrap();
        let local = transport.bound_socket_addr().unwrap();
        let assert_denied = |error: io::Error| {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(
                error.to_string(),
                "excluded MioCube virtual network address"
            );
        };
        assert_denied(transport.prime(excluded).err().unwrap());
        assert_denied(transport.prime_from(excluded, local).err().unwrap());
        assert_denied(transport.prime_from(allowed, excluded).err().unwrap());
        assert_denied(
            TcpTransport::listen(excluded, Arc::new(Traffic::default()))
                .bind()
                .err()
                .unwrap(),
        );
        assert_denied(connect_from_listener(local, excluded).await.err().unwrap());
        assert_denied(
            connect_from_listener(excluded, allowed)
                .await
                .err()
                .unwrap(),
        );
        let shared = transport.shared.lock().unwrap().upgrade().unwrap();
        assert_denied(ensure_channel(&shared, excluded).err().unwrap());
        assert!(!TcpSender(shared).is_valid_send_addr(&TcpTransport::address(excluded)));
    }

    #[tokio::test]
    async fn exclusion_cancels_a_backpressured_batch_without_draining() {
        use iroh::address_scope::{
            VirtualNetworkExclusionSpec, register_virtual_network_exclusion,
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let (client, accepted) = tokio::try_join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        )
        .unwrap();
        let (mut reader, _) = accepted;
        socket2::SockRef::from(&client)
            .set_send_buffer_size(4096)
            .unwrap();
        socket2::SockRef::from(&reader)
            .set_recv_buffer_size(4096)
            .unwrap();
        let (_, writer) = client.into_split();
        let logical = SocketAddr::from(([192, 0, 2, 194], 4433));
        let batch = vec![0x75; 4 * 1024 * 1024];
        let slices = [io::IoSlice::new(&batch)];
        let pending = write_checked_batch(&writer, &slices, || reject_excluded_address(logical));
        tokio::pin!(pending);
        let mut prefix = [0; 1];
        tokio::select! {
            res = &mut pending => panic!("write unexpectedly completed: {res:?}"),
            res = reader.read_exact(&mut prefix) => { res.unwrap(); }
        }
        assert_eq!(prefix, [0x75]);
        let _guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            ipv4_cidrs: vec![(Ipv4Addr::new(192, 0, 2, 194), 32)],
            ..Default::default()
        });
        let error = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    async fn open_carrier() -> (Box<dyn CustomEndpoint>, TcpStream) {
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let endpoint = transport.bind().unwrap();
        let mut stream = TcpStream::connect(transport.bound_addr().unwrap())
            .await
            .unwrap();
        let mut preface = [0; 6];
        stream.read_exact(&mut preface).await.unwrap();
        stream
            .write_all(&encode(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                41000,
            ))))
            .await
            .unwrap();
        (endpoint, stream)
    }

    #[tokio::test]
    async fn inbound_preface_hint_is_scoped_to_the_live_socket_peer() {
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let _endpoint = transport.bind().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let preface = listener.local_addr().unwrap();
        let mut stream = TcpStream::connect(transport.bound_addr().unwrap())
            .await
            .unwrap();
        let socket_peer = stream.local_addr().unwrap();
        assert_ne!(socket_peer, preface);
        let mut server_preface = [0; 6];
        stream.read_exact(&mut server_preface).await.unwrap();
        stream.write_all(&encode(preface)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.inbound_preface_hint(socket_peer).is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("live inbound circuit must record its preface");
        assert_eq!(transport.inbound_preface_hint(socket_peer), Some(preface));
        assert!(!transport.has_circuit(preface));

        drop(stream);
        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.has_circuit(socket_peer) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("closed inbound circuit must retire");
        assert_eq!(transport.inbound_preface_hint(socket_peer), None);
    }

    #[tokio::test]
    async fn direct_reverse_dial_does_not_take_the_outbound_circuit() {
        async fn deliver(from: &dyn CustomEndpoint, to: &mut dyn CustomEndpoint, addr: SocketAddr) {
            let sender = from.create_sender();
            let target = TcpTransport::address(addr);
            let transmit = Transmit::new(b"sync", None);
            std::future::poll_fn(|cx| sender.poll_send(cx, &target, None, &transmit))
                .await
                .unwrap();
            let mut packet = [0; 4];
            let mut bufs = [io::IoSliceMut::new(&mut packet)];
            let mut metas = [noq_udp::RecvMeta::default()];
            let mut infos = [RecvInfo::new(target, None)];
            let count =
                std::future::poll_fn(|cx| to.poll_recv(cx, &mut bufs, &mut metas, &mut infos))
                    .await
                    .unwrap();
            assert_eq!(count, 1);
            assert_eq!(&packet, b"sync");
        }

        let issuer = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let provider = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let mut a = issuer.bind().unwrap();
        let mut b = provider.bind().unwrap();
        let issuer_addr = issuer.bound_socket_addr().unwrap();
        let provider_addr = provider.bound_socket_addr().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            deliver(&*a, &mut *b, provider_addr).await;
            deliver(&*b, &mut *a, issuer_addr).await;
            assert_eq!(issuer.active_circuits(), 2);
            assert_eq!(provider.active_circuits(), 2);
            deliver(&*a, &mut *b, provider_addr).await;
        })
        .await
        .expect("both directions must remain usable while the first circuit is live");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_listener_can_rebind_after_active_close_but_not_while_live() {
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let endpoint = transport.bind().unwrap();
        let addr = transport.bound_socket_addr().unwrap();
        let restart = TcpTransport::listen(addr, Arc::new(Traffic::default()));
        assert_eq!(restart.bind().unwrap_err().kind(), io::ErrorKind::AddrInUse);

        let mut peer = TcpStream::connect(addr).await.unwrap();
        // Wait for accept, then let the provider send the first FIN.
        tokio::time::timeout(Duration::from_secs(2), async {
            peer.read_exact(&mut [0; 6]).await.unwrap();
            endpoint.shutdown_handler().unwrap().close().await;
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .expect("provider must close the accepted socket");
        drop(peer);

        let _reopened = restart.bind().unwrap();
    }

    #[tokio::test]
    async fn dropping_endpoint_cancels_an_open_tcp_carrier() {
        let (endpoint, mut stream) = open_carrier().await;
        drop(endpoint);
        let mut byte = [0];
        let read = tokio::time::timeout(std::time::Duration::from_secs(1), stream.read(&mut byte))
            .await
            .unwrap();
        match read {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("unexpected TCP close after endpoint drop: {other:?}"),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn completed_tcp_handshake_is_retained_before_the_peer_preface() {
        use std::{net::IpAddr, time::Duration};
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let transport =
                TcpTransport::listen((ip, 0).into(), Arc::new(Traffic::default())).with_punching();
            let endpoint = transport.bind().unwrap();
            let listener = TcpListener::bind((ip, 0)).await.unwrap();
            let lease = transport.prime(listener.local_addr().unwrap()).unwrap();
            let (stream, source) = listener.accept().await.unwrap();
            assert_eq!(source, transport.bound_socket_addr().unwrap());
            tokio::time::timeout(Duration::from_secs(1), async {
                let mut ready = lease.handshake_changes();
                while !lease.handshake_ready() {
                    ready.changed().await.unwrap();
                }
            })
            .await
            .expect("a retained TCP handshake releases punching before carrier bytes arrive");
            assert!(lease.binding_is_live(source));
            assert!(!lease.channel.lock().unwrap().active);
            drop(stream);
            tokio::time::timeout(Duration::from_secs(1), async {
                while lease.handshake_ready() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("closing the real handshake invalidates its tentative binding");
            drop((lease, endpoint));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn incoming_circuit_can_win_after_outgoing_preface_failure() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic.clone()).with_punching();
        let mut endpoint = transport.bind().unwrap();
        let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer_address = peer.local_addr().unwrap();
        let lease = transport.prime(peer_address).unwrap();
        let (mut failed, _) = peer.accept().await.unwrap();
        let mut preface = [0; 6];
        failed.read_exact(&mut preface).await.unwrap();
        drop(failed);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while traffic.failed_circuits.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the outgoing preface must fail while its preparation is still held");

        let mut incoming = TcpStream::connect(transport.bound_addr().unwrap())
            .await
            .unwrap();
        incoming.read_exact(&mut preface).await.unwrap();
        incoming.write_all(&encode(peer_address)).await.unwrap();
        incoming.write_all(b"\0\x07witness").await.unwrap();
        let mut packet = [0; 7];
        let mut bufs = [io::IoSliceMut::new(&mut packet)];
        let mut metas = [noq_udp::RecvMeta::default()];
        let mut infos = [RecvInfo::new(TcpTransport::address(peer_address), None)];
        let received = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            std::future::poll_fn(|cx| endpoint.poll_recv(cx, &mut bufs, &mut metas, &mut infos)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, 1);
        assert_eq!(metas[0].len, 7);
        assert_eq!(&packet, b"witness");

        drop(lease);
        let closed =
            tokio::time::timeout(std::time::Duration::from_secs(1), incoming.read(&mut [0]))
                .await
                .unwrap();
        assert!(
            matches!(closed, Ok(0))
                || closed.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
        );
        drop(endpoint);
    }

    #[tokio::test]
    async fn unread_inbound_queue_closes_in_bounded_time() {
        let (_endpoint, mut stream) = open_carrier().await;
        let frame = vec![0; MAX_FRAME];
        for _ in 0..=INBOUND_QUEUE_DEPTH {
            stream
                .write_all(&(MAX_FRAME as u16).to_be_bytes())
                .await
                .unwrap();
            stream.write_all(&frame).await.unwrap();
        }
        let mut byte = [0];
        let read = tokio::time::timeout(std::time::Duration::from_secs(7), stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read, 0);
    }

    #[tokio::test]
    async fn first_bind_and_unmonitored_refresh_preserve_scope_and_retire_lost_sources() {
        use n0_watcher::Watcher;
        use netwatch::interfaces::{Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net};

        let public = Ipv4Addr::new(93, 184, 216, 9);
        let tunnel = Ipv4Addr::new(10, 9, 0, 2);
        let old_lan = Ipv4Addr::new(192, 168, 10, 25);
        let new_lan = Ipv4Addr::new(192, 168, 20, 25);
        let interface = |name: &str, index, kind, ips: &[Ipv4Addr]| {
            Interface::from_spec(InterfaceSpec {
                name: name.into(),
                index,
                kind,
                is_up: true,
                addrs: ips
                    .iter()
                    .map(|&ip| IpNet::V4(Ipv4Net::new(ip, 32).unwrap()))
                    .collect(),
                ..Default::default()
            })
        };
        let network = |lan, loopback: bool| {
            let mut interfaces = vec![
                interface("wg0", 11, InterfaceKind::Tunnel, &[tunnel]),
                interface("eth0", 2, InterfaceKind::Regular, &[public, lan]),
            ];
            if loopback {
                interfaces.push(interface(
                    "lo",
                    1,
                    InterfaceKind::Regular,
                    &[Ipv4Addr::LOCALHOST],
                ));
            }
            State::from_interfaces(interfaces, Some("eth0".into()))
        };
        let source = Watchable::new(network(old_lan, true));
        let transport = TcpTransport::new(Ipv4Addr::UNSPECIFIED, Arc::new(Traffic::default()))
            .with_unmonitored_interfaces(source.clone());
        let endpoint = transport.bind().unwrap();
        let mut advertised = endpoint.watch_local_addrs();
        let port = transport.bound_addr().unwrap().port();
        let expected = |lan| {
            [lan, public, tunnel]
                .map(|ip| TcpTransport::address(SocketAddr::from((ip, port))))
                .to_vec()
        };
        // No await before this read: the address task cannot repair the first broadcast.
        assert_eq!(advertised.get(), expected(old_lan));

        tokio::time::timeout(Duration::from_secs(3), async {
            // The real socket source is loopback, not a wildcard advertisement.
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            let peer = stream.local_addr().unwrap();
            let mut preface = [0; 6];
            stream.read_exact(&mut preface).await.unwrap();
            stream.write_all(&encode(peer)).await.unwrap();
            while transport.inbound_preface_hint(peer).is_none() {
                tokio::task::yield_now().await;
            }
            assert_eq!(advertised.get(), expected(old_lan));
            source.set(network(new_lan, false)).unwrap();
            endpoint.create_sender().network_changed();
            assert_eq!(advertised.updated().await.unwrap(), expected(new_lan));
            let mut byte = [0];
            match stream.read(&mut byte).await {
                Ok(0) => {}
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
                other => panic!("withdrawn TCP source remained open: {other:?}"),
            }
            while transport.has_circuit(peer) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("explicit refresh must withdraw the old address and retire its carrier");
    }

    #[test]
    fn tcp_advertisements_block_forbidden_ips_and_sort_by_address_scope() {
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net, State,
        };
        use std::net::{IpAddr, Ipv6Addr};

        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          kind: InterfaceKind,
                          is_default: bool,
                          index: u32,
                          addrs: Vec<IpNet>| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: friendly.map(str::to_string),
                index,
                is_up: true,
                addrs,
                kind,
                is_default_route: is_default,
                ..Default::default()
            })
        };

        let state = State::from_interfaces(
            vec![
                make_iface(
                    "tailscale0",
                    Some("Tailscale"),
                    InterfaceKind::Tunnel,
                    false,
                    10,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 5), 32).unwrap(),
                    )],
                ),
                make_iface(
                    "wg0",
                    None,
                    InterfaceKind::Tunnel,
                    false,
                    11,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(10, 9, 0, 2), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "docker0",
                    None,
                    InterfaceKind::VirtualBridge,
                    false,
                    12,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                    )],
                ),
                make_iface(
                    "eth0",
                    None,
                    InterfaceKind::Regular,
                    true,
                    2,
                    vec![
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 10, 25), 24).unwrap()),
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 1, 5), 16).unwrap()),
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 1), 15).unwrap()),
                        IpNet::V6 {
                            net: Ipv6Net::new("fe80::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                            scope_id: 2,
                            flags: Ipv6AddrFlags::default(),
                        },
                        IpNet::V6 {
                            net: Ipv6Net::new("fd00:10::25".parse::<Ipv6Addr>().unwrap(), 64)
                                .unwrap(),
                            scope_id: 0,
                            flags: Ipv6AddrFlags::default(),
                        },
                    ],
                ),
                make_iface(
                    "lo",
                    None,
                    InterfaceKind::Regular,
                    false,
                    1,
                    vec![
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap()),
                        IpNet::V6 {
                            net: Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).unwrap(),
                            scope_id: 0,
                            flags: Ipv6AddrFlags::default(),
                        },
                    ],
                ),
            ],
            Some("eth0".to_string()),
        );

        let wildcard_locals = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 4433),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 4433),
        ];

        // State-backed collection: PrivateLan (default eth0 -> docker0) -> Public (external) -> Overlay (wg0, tailscale0)
        let snapshot = TcpAddressSnapshot::from_interfaces(state);
        let external = Some(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 9)),
            4433,
        ));
        let advertised: Vec<SocketAddr> = snapshot
            .candidates(&wildcard_locals, external)
            .iter()
            .map(|c| TcpTransport::socket_addr(c).expect("tcp addr"))
            .collect();

        assert_eq!(
            advertised,
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 25)), 4433),
                SocketAddr::new(IpAddr::V6("fd00:10::25".parse::<Ipv6Addr>().unwrap()), 4433),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)), 4433),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 9)), 4433),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 2)), 4433),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 5)), 4433),
            ]
        );

        // Explicit loopback bind remains usable for local tests
        let explicit_lo = [SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4433)];
        let lo_ads: Vec<SocketAddr> = snapshot
            .candidates(&explicit_lo, None)
            .iter()
            .map(|c| TcpTransport::socket_addr(c).expect("tcp addr"))
            .collect();
        assert_eq!(lo_ads, vec![explicit_lo[0]]);
    }

    #[tokio::test]
    async fn batch_write_gso_and_poll_recv_delivers_multiple_packets() {
        let server = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let client = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));

        let mut server_ep = server.bind().expect("bind server");
        let client_ep = client.bind().expect("bind client");
        let client_sender = client_ep.create_sender();

        let server_addr = server.bound_socket_addr().expect("server addr");
        let server_custom = TcpTransport::address(server_addr);

        let mut expected: Vec<Vec<u8>> = Vec::new();
        for i in 0..8u8 {
            let payload = vec![i + 1; 64];
            expected.push(payload.clone());
            let transmit = Transmit::new(&payload, None);
            std::future::poll_fn(|cx| client_sender.poll_send(cx, &server_custom, None, &transmit))
                .await
                .expect("send frame");
        }
        // Also send a GSO-segmented transmit that must split into 3 frames: 50, 50, 20 bytes.
        let mut gso_payload = Vec::with_capacity(120);
        gso_payload.extend_from_slice(&[0xA1; 50]);
        gso_payload.extend_from_slice(&[0xB2; 50]);
        gso_payload.extend_from_slice(&[0xC3; 20]);
        expected.push(vec![0xA1; 50]);
        expected.push(vec![0xB2; 50]);
        expected.push(vec![0xC3; 20]);
        let gso_transmit = Transmit::new(&gso_payload, Some(50));
        std::future::poll_fn(|cx| client_sender.poll_send(cx, &server_custom, None, &gso_transmit))
            .await
            .expect("send gso transmit");

        // Wait briefly so the server's TCP reader enqueues the burst before poll_recv.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut received: Vec<Vec<u8>> = Vec::new();
        let mut saw_multi_packet_poll = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while received.len() < expected.len() && tokio::time::Instant::now() < deadline {
            let mut storage = vec![vec![0u8; MAX_FRAME]; 16];
            let mut bufs: Vec<io::IoSliceMut<'_>> = storage
                .iter_mut()
                .map(|slot| io::IoSliceMut::new(slot.as_mut_slice()))
                .collect();
            let mut metas = vec![noq_udp::RecvMeta::default(); 16];
            let mut infos = vec![RecvInfo::new(server_custom.clone(), None); 16];
            let count = tokio::time::timeout(
                Duration::from_secs(1),
                std::future::poll_fn(|cx| {
                    server_ep.poll_recv(cx, &mut bufs, &mut metas, &mut infos)
                }),
            )
            .await
            .expect("poll_recv timeout")
            .expect("poll_recv ok");
            if count > 1 {
                saw_multi_packet_poll = true;
            }
            for i in 0..count {
                received.push(storage[i][..metas[i].len].to_vec());
            }
        }
        assert_eq!(received, expected);
        assert!(
            saw_multi_packet_poll,
            "expected poll_recv to deliver multiple frames in a single call"
        );
    }

    #[test]
    fn gso_holds_byte_credit_through_the_last_write() {
        let waker = futures_util::task::noop_waker();
        let cx = Context::from_waker(&waker);
        let credit = Arc::new(ByteCredit::default());
        let traffic = Arc::new(Traffic::default());
        let payload = vec![0x42; MAX_FRAME * 10];
        let transmit = Transmit::new(&payload, Some(MAX_FRAME));
        let mut queued = Vec::new();
        while let Some(packet) = QueuedPacket::try_new(&transmit, &credit, &traffic, &cx) {
            queued.push(packet);
        }
        assert_eq!(queued.len(), OUTBOUND_QUEUE_DEPTH / 10);
        queued.pop();
        assert!(QueuedPacket::try_new(&transmit, &credit, &traffic, &cx).is_some());
        drop(queued);
        assert_eq!(credit.used.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn paused_consumer_cannot_pin_unbudgeted_read_slabs() {
        let local = SocketAddr::from(([127, 0, 0, 1], 4000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let slabs = Arc::new(tokio::sync::Semaphore::new(1));
        for count in [1, 5] {
            let frame = [&1200u16.to_be_bytes()[..], &[0x23; 1200]].concat();
            let input = frame.repeat(count);
            read_framed_packets(
                &mut input.as_slice(),
                local,
                local,
                &tx,
                &slabs,
                &Arc::new(Traffic::default()),
                PARTIAL_FRAME_TIMEOUT,
                None,
                || true,
            )
            .await
            .unwrap();
            assert_eq!(slabs.available_permits(), usize::from(count == 1));
            for _ in 0..count {
                assert_eq!(&rx.try_recv().unwrap().bytes[..], &frame[2..]);
            }
            assert_eq!(slabs.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn read_framed_packets_survives_idle_beyond_partial_timeout_and_rejects_stalled_half_frame()
     {
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        let (incoming_tx, mut incoming_rx) = tokio::sync::mpsc::channel(32);
        let traffic = Arc::new(Traffic::default());
        let peer = SocketAddr::from(([127, 0, 0, 1], 4001));
        let local = SocketAddr::from(([127, 0, 0, 1], 4000));
        let partial_timeout = Duration::from_millis(80);
        let reader_task = tokio::spawn(async move {
            read_framed_packets(
                &mut reader,
                peer,
                local,
                &incoming_tx,
                &Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
                &traffic,
                partial_timeout,
                None,
                || false,
            )
            .await
        });

        // Stay completely idle for 4x the partial-frame timeout; idle waiting must NOT fail.
        tokio::time::sleep(partial_timeout * 4).await;
        assert!(
            !reader_task.is_finished(),
            "idle reader must not disconnect before receiving any frame header"
        );

        // Send two coalesced frames in a single write after the long idle gap.
        let mut coalesced = Vec::new();
        let f1 = b"after-long-idle-one";
        let f2 = b"after-long-idle-two";
        coalesced.extend_from_slice(&(f1.len() as u16).to_be_bytes());
        coalesced.extend_from_slice(f1);
        coalesced.extend_from_slice(&(f2.len() as u16).to_be_bytes());
        coalesced.extend_from_slice(f2);
        writer.write_all(&coalesced).await.expect("write frames");

        let p1 = tokio::time::timeout(Duration::from_secs(1), incoming_rx.recv())
            .await
            .expect("recv p1 timeout")
            .expect("p1");
        let p2 = tokio::time::timeout(Duration::from_secs(1), incoming_rx.recv())
            .await
            .expect("recv p2 timeout")
            .expect("p2");
        assert_eq!(p1.bytes.as_ref(), f1);
        assert_eq!(p2.bytes.as_ref(), f2);

        // Now stall mid-frame (header claims 16 bytes, only 3 bytes arrive): must hit partial timeout.
        writer
            .write_all(&[0, 16, 1, 2, 3])
            .await
            .expect("write partial frame");
        let err = tokio::time::timeout(partial_timeout * 5, reader_task)
            .await
            .expect("partial frame should time out promptly")
            .expect("join reader")
            .expect_err("partial frame must return TimedOut");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("partial frame"),
            "unexpected error: {err}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn path_abandoned_closes_retained_circuit_and_spares_pending_handshake() {
        let server =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let client =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let _server_ep = server.bind().expect("bind server");
        let client_ep = client.bind().expect("bind client");
        let client_sender = client_ep.create_sender();

        let server_addr = server.bound_socket_addr().expect("server addr");
        let server_custom = TcpTransport::address(server_addr);
        let mut lease = client.prime(server_addr).expect("prime circuit");

        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < ready_deadline
            && (!client.has_circuit(server_addr) || server.active_circuits() == 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(client.has_circuit(server_addr));
        assert_eq!(server.active_circuits(), 1);

        // While the lease is still pending (handshake in flight), path_abandoned must NOT kill it.
        client_sender.path_abandoned(&server_custom);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            client.has_circuit(server_addr),
            "pending handshake lease should not be closed by path_abandoned"
        );

        // Once committed/retained, path_abandoned must close the underlying circuit on both peers.
        lease.mark_retained();
        client_sender.path_abandoned(&server_custom);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline
            && (client.active_circuits() > 0 || server.active_circuits() > 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            client.active_circuits(),
            0,
            "client circuit should close on path_abandoned even while retained lease is held"
        );
        assert_eq!(
            server.active_circuits(),
            0,
            "server circuit should receive EOF and exit after peer path_abandoned"
        );
        drop(lease);
    }

    #[tokio::test]
    async fn configure_tcp_stream_enables_nodelay_and_keepalive() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let (client, server) = tokio::try_join!(TcpStream::connect(addr), async {
            let (stream, _) = listener.accept().await?;
            Ok::<TcpStream, io::Error>(stream)
        })
        .expect("connect pair");
        configure_tcp_stream(&client).expect("configure client");
        configure_tcp_stream(&server).expect("configure server");
        assert!(client.nodelay().expect("client nodelay"));
        assert!(server.nodelay().expect("server nodelay"));
        assert!(
            socket2::SockRef::from(&client)
                .keepalive()
                .expect("client keepalive")
        );
        assert!(
            socket2::SockRef::from(&server)
                .keepalive()
                .expect("server keepalive")
        );
    }

    #[tokio::test]
    async fn gso_rejects_excessive_segments_and_accepts_bounded_burst() {
        let server = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let client = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let mut server_ep = server.bind().expect("bind server");
        let client_ep = client.bind().expect("bind client");
        let client_sender = client_ep.create_sender();
        let server_custom = TcpTransport::address(server.bound_socket_addr().expect("server addr"));

        let oversized_payload = vec![0x5Au8; (MAX_GSO_SEGMENTS + 1) * 64];
        let oversized = Transmit::new(&oversized_payload, Some(64));
        let err = std::future::poll_fn(|cx| {
            client_sender.poll_send(cx, &server_custom, None, &oversized)
        })
        .await
        .expect_err("GSO payload exceeding MAX_GSO_SEGMENTS must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        assert_eq!(client_ep.max_transmit_segments().get(), 10);
        // Keep accepting legacy bounded batches even above our advertised limit.
        let max_payload = vec![0xA5u8; MAX_GSO_SEGMENTS * MAX_FRAME];
        let max_gso = Transmit::new(&max_payload, Some(MAX_FRAME));
        std::future::poll_fn(|cx| client_sender.poll_send(cx, &server_custom, None, &max_gso))
            .await
            .expect("GSO payload at MAX_GSO_SEGMENTS must succeed");

        let mut received = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while received < MAX_GSO_SEGMENTS && tokio::time::Instant::now() < deadline {
            let mut storage = vec![vec![0u8; MAX_FRAME]; 16];
            let mut bufs: Vec<io::IoSliceMut<'_>> = storage
                .iter_mut()
                .map(|slot| io::IoSliceMut::new(slot.as_mut_slice()))
                .collect();
            let mut metas = vec![noq_udp::RecvMeta::default(); 16];
            let mut infos = vec![RecvInfo::new(server_custom.clone(), None); 16];
            let count = tokio::time::timeout(
                Duration::from_secs(1),
                std::future::poll_fn(|cx| {
                    server_ep.poll_recv(cx, &mut bufs, &mut metas, &mut infos)
                }),
            )
            .await
            .expect("poll_recv timeout")
            .expect("poll_recv ok");
            for i in 0..count {
                assert_eq!(metas[i].len, MAX_FRAME);
                assert!(storage[i][..MAX_FRAME].iter().all(|&b| b == 0xA5));
            }
            received += count;
        }
        assert_eq!(received, MAX_GSO_SEGMENTS);
    }

    #[tokio::test]
    async fn unassociated_inbound_times_out_even_after_frames_until_quic_associated() {
        use std::sync::atomic::AtomicBool;

        let peer = SocketAddr::from(([127, 0, 0, 1], 4011));
        let local = SocketAddr::from(([127, 0, 0, 1], 4010));
        let unassoc_timeout = Duration::from_millis(80);
        let partial_timeout = Duration::from_millis(80);

        // 1. Silent unassociated inbound stream must time out at unassociated_timeout.
        let (_writer_silent, mut reader_silent) = tokio::io::duplex(4096);
        let (incoming_tx, _incoming_rx) = tokio::sync::mpsc::channel(8);
        let traffic = Arc::new(Traffic::default());
        let err = tokio::time::timeout(
            unassoc_timeout * 5,
            read_framed_packets(
                &mut reader_silent,
                peer,
                local,
                &incoming_tx,
                &Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
                &traffic,
                partial_timeout,
                Some(unassoc_timeout),
                || false,
            ),
        )
        .await
        .expect("unassociated inbound stream should time out promptly")
        .expect_err("silent unassociated inbound stream must return TimedOut");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("unassociated"),
            "unexpected error: {err}"
        );

        // 2. Sending complete frames WITHOUT QUIC association must STILL time out at unassociated_timeout.
        let (mut writer_garbage, mut reader_garbage) = tokio::io::duplex(4096);
        let (incoming_tx, mut incoming_rx) = tokio::sync::mpsc::channel(8);
        let traffic = Arc::new(Traffic::default());
        let task = tokio::spawn(async move {
            read_framed_packets(
                &mut reader_garbage,
                peer,
                local,
                &incoming_tx,
                &Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
                &traffic,
                partial_timeout,
                Some(unassoc_timeout),
                || false,
            )
            .await
        });
        let f1 = b"first-frame";
        writer_garbage
            .write_all(&(f1.len() as u16).to_be_bytes())
            .await
            .unwrap();
        writer_garbage.write_all(f1).await.unwrap();
        let p1 = tokio::time::timeout(Duration::from_secs(1), incoming_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p1.bytes.as_ref(), f1);

        let err = tokio::time::timeout(unassoc_timeout * 5, task)
            .await
            .expect("unassociated stream after frames must still time out")
            .unwrap()
            .expect_err("unassociated stream must return TimedOut");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("unassociated"),
            "unexpected error: {err}"
        );

        // 3. Once genuinely QUIC-associated, unidirectional idle beyond timeout must NOT disconnect.
        let associated = Arc::new(AtomicBool::new(false));
        let associated_check = associated.clone();
        let (mut writer_assoc, mut reader_assoc) = tokio::io::duplex(4096);
        let (incoming_tx, mut incoming_rx) = tokio::sync::mpsc::channel(8);
        let traffic = Arc::new(Traffic::default());
        let task = tokio::spawn(async move {
            read_framed_packets(
                &mut reader_assoc,
                peer,
                local,
                &incoming_tx,
                &Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
                &traffic,
                partial_timeout,
                Some(unassoc_timeout),
                move || associated_check.load(Ordering::Acquire),
            )
            .await
        });
        writer_assoc
            .write_all(&(f1.len() as u16).to_be_bytes())
            .await
            .unwrap();
        writer_assoc.write_all(f1).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), incoming_rx.recv())
            .await
            .unwrap()
            .unwrap();
        // QUIC validates and associates the channel before the deadline.
        associated.store(true, Ordering::Release);

        tokio::time::sleep(unassoc_timeout * 4).await;
        assert!(
            !task.is_finished(),
            "associated channel must survive unidirectional idle beyond unassociated_timeout"
        );
        let f2 = b"after-idle";
        writer_assoc
            .write_all(&(f2.len() as u16).to_be_bytes())
            .await
            .unwrap();
        writer_assoc.write_all(f2).await.unwrap();
        let p = tokio::time::timeout(Duration::from_secs(1), incoming_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.bytes.as_ref(), f2);
        drop(writer_assoc);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unauthenticated_inbound_cannot_preempt_in_flight_outbound_dial() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic.clone()).with_punching();
        let _endpoint = transport.bind().unwrap();

        // Peer accepts TCP socket but stalls preface so the outbound dial stays in flight.
        let peer_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer_address = peer_listener.local_addr().unwrap();
        let _lease = transport.prime(peer_address).unwrap();
        let (_stalled_peer_conn, _) = peer_listener.accept().await.unwrap();

        // An unauthenticated inbound connection from an ephemeral port spoofing peer_address
        // in its preface must NOT preempt the pending outbound channel or fire dial_cancel.
        let mut rogue = TcpStream::connect(transport.bound_addr().unwrap())
            .await
            .unwrap();
        let mut preface = [0; 6];
        rogue.read_exact(&mut preface).await.unwrap();
        rogue.write_all(&encode(peer_address)).await.unwrap();

        let closed = tokio::time::timeout(Duration::from_secs(1), rogue.read(&mut [0]))
            .await
            .expect("rogue inbound connection should be rejected promptly");
        assert!(
            matches!(closed, Ok(0))
                || closed.as_ref().is_err_and(|e| matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                )),
            "rogue inbound must be closed without preempting: {closed:?}"
        );

        // Verify the in-flight outbound channel's dial_cancel was NOT triggered.
        let shared = transport.shared.lock().unwrap().upgrade().unwrap();
        let channel = shared
            .channels
            .lock()
            .unwrap()
            .get(&peer_address)
            .cloned()
            .expect("pending outbound channel must still exist");
        let ch = channel.lock().unwrap();
        assert!(
            !*ch.dial_cancel.borrow(),
            "unauthenticated inbound must not trigger dial_cancel on in-flight outbound dial"
        );
        assert!(ch.dial_in_flight, "outbound dial must remain in flight");
        assert!(
            ch.pending_queue.is_some(),
            "outbound pending_queue must not be stolen"
        );
        // Different IP spoofing preface is rejected with PermissionDenied.
        let spoofed_ip = SocketAddr::from(([10, 0, 0, 9], peer_address.port()));
        assert_eq!(
            ch.allows_inbound_attach(spoofed_ip, peer_address)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Exact simultaneous-open peer tuple is permitted to take over.
        assert!(ch.allows_inbound_attach(peer_address, peer_address).is_ok());
    }

    #[tokio::test]
    async fn bound_socket_addr_for_family_selects_matching_family_listener() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic);
        let _endpoint = transport.bind().unwrap();
        assert!(transport.bound_socket_addr_for_family(false).is_some());
        assert!(transport.bound_socket_addr_for_family(true).is_none());
    }

    #[test]
    fn remove_inactive_channel_preserves_active_and_replacement_channels() {
        let (incoming, _rx) = tokio::sync::mpsc::channel(4);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let shared = Shared {
            locals: vec![SocketAddr::from(([127, 0, 0, 1], 4000))],
            network_changed: tokio::sync::Notify::new(),
            channels: Mutex::new(HashMap::new()),
            pending_paths: Mutex::new(PendingPaths::default()),
            incoming,
            pinned_slabs: Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
            inbound_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CIRCUITS)),
            shutdown,
            traffic: Arc::new(Traffic::default()),
            punching: false,
            reuse_local_port: false,
            observations: Arc::new(TcpObservations::default()),
        };
        let peer = SocketAddr::from(([127, 0, 0, 1], 4500));

        // Active channel must NOT be removed by an older inactive dial cleanup.
        let (tx1, rx1) = mpsc::channel(4);
        let active_ch = channel(tx1, rx1);
        active_ch.lock().unwrap().active = true;
        shared
            .channels
            .lock()
            .unwrap()
            .insert(peer, active_ch.clone());
        assert!(!remove_inactive_channel(&shared, peer, &active_ch));
        assert!(
            shared
                .channels
                .lock()
                .unwrap()
                .get(&peer)
                .is_some_and(|cur| Arc::ptr_eq(cur, &active_ch))
        );

        // Dying older inactive channel must NOT remove a newly-installed replacement channel.
        let (tx_old, rx_old) = mpsc::channel(4);
        let old_ch = channel(tx_old, rx_old);
        let (tx_new, rx_new) = mpsc::channel(4);
        let new_ch = channel(tx_new, rx_new);
        shared.channels.lock().unwrap().insert(peer, new_ch.clone());
        assert!(remove_inactive_channel(&shared, peer, &old_ch));
        assert!(
            shared
                .channels
                .lock()
                .unwrap()
                .get(&peer)
                .is_some_and(|cur| Arc::ptr_eq(cur, &new_ch))
        );

        // Inactive channel that is still installed with no prep owners is removed cleanly.
        assert!(remove_inactive_channel(&shared, peer, &new_ch));
        assert!(!shared.channels.lock().unwrap().contains_key(&peer));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn path_abandoned_during_pending_lease_retires_circuit_when_lease_finishes() {
        let server =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let client =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let _server_ep = server.bind().expect("bind server");
        let client_ep = client.bind().expect("bind client");
        let client_sender = client_ep.create_sender();

        let server_addr = server.bound_socket_addr().expect("server addr");
        let server_custom = TcpTransport::address(server_addr);

        // Case 1: path_abandoned arrives while lease is pending; a newly committed
        // path (retain_in_transport) takes over and keeps the circuit alive until a
        // subsequent path_abandoned retires it.
        let lease = client.prime(server_addr).expect("prime circuit");
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < ready_deadline
            && (!client.has_circuit(server_addr) || server.active_circuits() == 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(client.has_circuit(server_addr));
        assert_eq!(server.active_circuits(), 1);

        client_sender.path_abandoned(&server_custom);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            client.has_circuit(server_addr),
            "pending lease must stay alive until preparation finishes"
        );

        lease.retain_in_transport();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            client.has_circuit(server_addr),
            "committed takeover must clear older pending abandon_requested"
        );
        assert_eq!(server.active_circuits(), 1);

        client_sender.path_abandoned(&server_custom);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline
            && (client.active_circuits() > 0 || server.active_circuits() > 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(client.active_circuits(), 0);
        assert_eq!(server.active_circuits(), 0);

        // Case 2: two pending leases both fail without opening/committing a path after
        // path_abandoned on an established circuit. The second prime() must NOT clear
        // abandon_requested, so dropping the last lease must immediately retire the circuit.
        let lease1 = client.prime(server_addr).expect("first prime circuit");
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < ready_deadline
            && (!client.has_circuit(server_addr) || server.active_circuits() == 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lease1.channel.lock().unwrap().established_data = true;
        client_sender.path_abandoned(&server_custom);
        let lease2 = client.prime(server_addr).expect("second prime circuit");
        drop(lease1);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            client.has_circuit(server_addr),
            "circuit must stay alive while second pending lease is still in flight"
        );
        drop(lease2);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline
            && (client.active_circuits() > 0 || server.active_circuits() > 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(client.active_circuits(), 0);
        assert_eq!(server.active_circuits(), 0);
    }

    #[test]
    fn concurrent_pending_path_commit_and_isolation_preserve_ordinary_routes() {
        let pending_paths: Mutex<PendingPaths<bool>> = Mutex::new(PendingPaths::default());
        let conn_id = 42;
        let peer_a = SocketAddr::from(([127, 0, 0, 1], 4100));
        let peer_b = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 4101));
        let ordinary_vpn = SocketAddr::from(([172, 29, 195, 110], 65151));

        // Opener A and B register concurrently on the same connection.
        register_pending_route(&pending_paths, conn_id, peer_a, |open| *open, || true);
        register_pending_route(&pending_paths, conn_id, peer_b, |open| *open, || true);
        {
            let paths = pending_paths.lock().unwrap();
            let state = paths.routes.get(&conn_id).expect("entry present");
            assert!(state.active_peers.contains_key(&peer_a));
            assert!(state.active_peers.contains_key(&peer_b));
            assert!(!state.active_peers.contains_key(&ordinary_vpn));
        }

        // Committing A promotes A without disturbing B or blocking unrelated ordinary routes.
        commit_pending_route(&pending_paths, conn_id, peer_a);
        {
            let paths = pending_paths.lock().unwrap();
            let state = paths.routes.get(&conn_id).expect("entry preserved");
            assert!(!state.active_peers.contains_key(&peer_a));
            assert!(state.committed_peers.contains(&peer_a));
            assert!(state.active_peers.contains_key(&peer_b));
        }

        // Responder-side drop of uncommitted B rejects ONLY peer_b, never poisoning ordinary routes.
        drop_pending_route(&pending_paths, conn_id, peer_b, false);
        {
            let paths = pending_paths.lock().unwrap();
            let state = paths.routes.get(&conn_id).expect("entry kept for peer_b");
            assert!(state.rejected_peers.contains(&peer_b));
            assert!(!state.rejected_peers.contains(&ordinary_vpn));
            assert!(state.committed_peers.contains(&peer_a));
        }

        // Opener-side failed attempt with no committed or rejected peers cleans up cleanly.
        let conn_id_2 = 99;
        register_pending_route(&pending_paths, conn_id_2, peer_a, |open| *open, || true);
        drop_pending_route(&pending_paths, conn_id_2, peer_a, true);
        assert!(!pending_paths.lock().unwrap().routes.contains_key(&conn_id_2));
    }

    #[test]
    fn concurrent_punch_and_responder_failure_do_not_block_ordinary_tcp_or_leak_punch_listener() {
        let pending_paths: Mutex<PendingPaths<bool>> = Mutex::new(PendingPaths::default());
        let conn_id = 777;
        let punch_peer = SocketAddr::from(([127, 0, 0, 1], 45001));
        let ordinary_peer = SocketAddr::from(([127, 0, 0, 1], 45002));
        let rewritten_nat_peer = SocketAddr::from(([127, 0, 0, 1], 45003));

        let qualify = |peer, from_punch_listener| {
            let paths = pending_paths.lock().unwrap();
            qualify_pending_path(from_punch_listener, paths.routes.get(&conn_id), peer)
        };

        // 1. Register an in-flight punch on conn_id.
        register_pending_route(&pending_paths, conn_id, punch_peer, |open| *open, || true);
        assert_eq!(
            qualify(punch_peer, false),
            CustomPathQualification::ValidationOnly
        );
        // Unrelated ordinary direct TCP candidate on the same connection must stay qualified.
        assert_eq!(
            qualify(ordinary_peer, false),
            CustomPathQualification::QualifiedShared
        );

        // 2. Responder drops uncommitted punch_peer: punch_peer stays ValidationOnly against late
        // probes, while ordinary_peer remains QualifiedShared (no server-side poisoning).
        drop_pending_route(&pending_paths, conn_id, punch_peer, false);
        assert_eq!(
            qualify(punch_peer, false),
            CustomPathQualification::ValidationOnly
        );
        assert_eq!(
            qualify(ordinary_peer, false),
            CustomPathQualification::QualifiedShared
        );

        // 3. Inbound channel accepted on a round punch listener with a NAT-rewritten source port
        // must remain ValidationOnly until explicitly committed.
        assert_eq!(
            qualify(rewritten_nat_peer, true),
            CustomPathQualification::ValidationOnly
        );
        commit_pending_route(&pending_paths, conn_id, rewritten_nat_peer);
        assert_eq!(
            qualify(rewritten_nat_peer, true),
            CustomPathQualification::QualifiedShared
        );
    }

    #[tokio::test]
    async fn poll_recv_resets_stale_ecn_and_metadata_fields() {
        let server = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let client = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()));
        let mut server_ep = server.bind().expect("bind server");
        let client_ep = client.bind().expect("bind client");
        let client_sender = client_ep.create_sender();
        let server_custom = TcpTransport::address(server.bound_socket_addr().expect("server addr"));

        let payload = b"ecn-reset-check";
        let transmit = Transmit::new(payload, None);
        std::future::poll_fn(|cx| client_sender.poll_send(cx, &server_custom, None, &transmit))
            .await
            .expect("send payload");

        let mut buf = [0u8; 64];
        let mut bufs = [io::IoSliceMut::new(&mut buf)];
        let mut stale = noq_udp::RecvMeta::default();
        stale.ecn = Some(noq_udp::EcnCodepoint::Ce);
        stale.dst_ip = Some(std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
        stale.stride = 999;
        let mut metas = [stale];
        let mut infos = [RecvInfo::new(server_custom, None)];

        let count = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| server_ep.poll_recv(cx, &mut bufs, &mut metas, &mut infos)),
        )
        .await
        .expect("poll_recv timeout")
        .expect("poll_recv ok");
        assert_eq!(count, 1);
        assert_eq!(metas[0].len, payload.len());
        assert_eq!(metas[0].stride, payload.len());
        assert_eq!(metas[0].ecn, None);
        assert_eq!(metas[0].dst_ip, None);
        assert_eq!(&buf[..payload.len()], payload);
    }

    #[test]
    fn transient_accept_errors_are_distinguished_from_fatal_errors() {
        assert!(is_transient_accept_error(&io::Error::from(
            io::ErrorKind::ConnectionAborted
        )));
        assert!(is_transient_accept_error(&io::Error::from(
            io::ErrorKind::Interrupted
        )));
        assert!(is_transient_accept_error(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
        assert!(is_transient_accept_error(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        #[cfg(unix)]
        {
            for errno in [
                rustix::io::Errno::MFILE,
                rustix::io::Errno::NFILE,
                rustix::io::Errno::NOBUFS,
                rustix::io::Errno::NOMEM,
                rustix::io::Errno::PROTO,
                rustix::io::Errno::CONNABORTED,
                rustix::io::Errno::INTR,
                rustix::io::Errno::AGAIN,
                rustix::io::Errno::NETDOWN,
                rustix::io::Errno::NOPROTOOPT,
                rustix::io::Errno::HOSTDOWN,
                rustix::io::Errno::HOSTUNREACH,
                rustix::io::Errno::OPNOTSUPP,
                rustix::io::Errno::NETUNREACH,
            ] {
                assert!(
                    is_transient_accept_error(&io::Error::from_raw_os_error(errno.raw_os_error())),
                    "expected transient accept error for {errno:?}"
                );
            }
            #[cfg(target_os = "linux")]
            assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
                rustix::io::Errno::NONET.raw_os_error()
            )));
            assert!(!is_transient_accept_error(&io::Error::from_raw_os_error(
                rustix::io::Errno::BADF.raw_os_error()
            )));
        }
        assert!(!is_transient_accept_error(&io::Error::from(
            io::ErrorKind::InvalidInput
        )));
    }

    #[test]
    fn outbound_packets_never_associate_channel_until_authoritative_path_associated() {
        let (incoming_tx, _incoming_rx) = tokio::sync::mpsc::channel(8);
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let local = SocketAddr::from(([127, 0, 0, 1], 4000));
        let peer = SocketAddr::from(([127, 0, 0, 1], 4001));
        let shared = Arc::new(Shared {
            locals: vec![local],
            network_changed: tokio::sync::Notify::new(),
            channels: Mutex::new(HashMap::new()),
            pending_paths: Mutex::new(PendingPaths::default()),
            incoming: incoming_tx,
            pinned_slabs: Arc::new(tokio::sync::Semaphore::new(PINNED_SLAB_LIMIT)),
            inbound_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CIRCUITS)),
            shutdown: shutdown_tx,
            traffic: Arc::new(Traffic::default()),
            punching: false,
            reuse_local_port: false,
            observations: Arc::new(TcpObservations::default()),
        });
        let (sender_tx, _sender_rx) = mpsc::channel(OUTBOUND_QUEUE_DEPTH);
        let ch = channel(sender_tx, _sender_rx);
        ch.lock().unwrap().active = true;
        shared.channels.lock().unwrap().insert(peer, ch.clone());

        let tcp_sender = TcpSender(shared.clone());
        let custom = CustomAddr::from_parts(TRANSPORT_ID, &encode(peer));
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        // Sending Stateless Resets or 1-RTT short headers (e.g. pre-handshake
        // CONNECTION_CLOSE / 0.5-RTT packets) must NEVER mark an inbound channel
        // associated via packet-header heuristics.
        for byte in [0xC0u8, 0xE0, 0x40, 0x41, 0x42] {
            let mut payload = vec![byte; 48];
            payload[1..9].copy_from_slice(&[0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80]);
            let transmit = Transmit::new(&payload, None);
            assert!(matches!(
                tcp_sender.poll_send(&mut cx, &custom, None, &transmit),
                Poll::Ready(Ok(()))
            ));
            assert!(
                !ch.lock().unwrap().is_associated(),
                "outbound packet (first byte {byte:#x}) must not associate inbound circuit"
            );
        }

        // A path_associated signal for a different transport ID must be ignored.
        let other_transport = CustomAddr::from_parts(TRANSPORT_ID + 1, custom.data());
        tcp_sender.path_associated(&other_transport);
        assert!(!ch.lock().unwrap().is_associated());

        // Only the authoritative CustomSender::path_associated callback from iroh's
        // established connection/path layer associates the active circuit.
        tcp_sender.path_associated(&custom);
        assert!(ch.lock().unwrap().is_associated());

        // Paired path_abandoned closes and removes the circuit.
        tcp_sender.path_abandoned(&custom);
        assert!(!shared.channels.lock().unwrap().contains_key(&peer));
        assert!(*ch.lock().unwrap().cancel.borrow());
    }

    #[tokio::test]
    async fn unauthenticated_inbound_cannot_squat_third_party_channel_via_preface() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic).with_punching();
        let _endpoint = transport.bind().unwrap();

        // Rogue client connects from a local ephemeral socket and claims an arbitrary
        // third-party address in the untrusted TCP preface.
        let spoofed_remote = SocketAddr::from(([198, 51, 100, 77], 4433));
        let mut rogue = TcpStream::connect(transport.bound_addr().unwrap())
            .await
            .unwrap();
        let rogue_socket_addr = rogue.local_addr().unwrap();
        let mut preface = [0; 6];
        rogue.read_exact(&mut preface).await.unwrap();
        rogue.write_all(&encode(spoofed_remote)).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && transport.active_circuits() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(transport.active_circuits(), 1);
        assert!(
            !transport.has_circuit(spoofed_remote),
            "untrusted preface must not register or squat a channel under third-party remote"
        );
        assert!(
            transport.has_circuit(rogue_socket_addr),
            "new unauthenticated inbound circuit must be keyed by its real socket_peer"
        );
        drop(rogue);
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn bind_punch_listener_uses_fresh_ephemeral_ports_and_accepts_into_primed_channel() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic).with_punching();
        let _endpoint = transport.bind().unwrap();
        let global_addr = transport.bound_socket_addr().unwrap();

        let round_one = transport.bind_punch_listener(global_addr).unwrap();
        let round_two = transport.bind_punch_listener(global_addr).unwrap();
        assert_ne!(round_one.local_addr().port(), global_addr.port());
        assert_ne!(round_two.local_addr().port(), global_addr.port());
        assert_ne!(round_one.local_addr().port(), round_two.local_addr().port());

        // An inbound peer connecting to the per-round listener must attach to the
        // channel primed from that exact per-round source and report binding_is_live.
        let peer_socket = TcpSocket::new_v4().unwrap();
        peer_socket
            .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap();
        let peer_addr = peer_socket.local_addr().unwrap();
        let lease = transport
            .prime_from(peer_addr, round_one.local_addr())
            .unwrap();
        let mut peer_stream = peer_socket.connect(round_one.local_addr()).await.unwrap();
        let mut preface = [0; 6];
        peer_stream.read_exact(&mut preface).await.unwrap();
        assert_eq!(decode(&preface).unwrap(), round_one.local_addr());
        peer_stream.write_all(&encode(peer_addr)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !lease.binding_is_live(round_one.local_addr()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("inbound connection on per-round listener must satisfy binding_is_live");

        let dropped_addr = round_two.local_addr();
        drop(round_two);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if TcpStream::connect(dropped_addr).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropping TcpRoundListener must close its listening socket");

        drop((peer_stream, lease, round_one));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn ordinary_outbound_channel_uses_ephemeral_port_instead_of_global_listener() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic).with_punching();
        let _endpoint = transport.bind().unwrap();
        let global_addr = transport.bound_socket_addr().unwrap();
        let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer_addr = peer.local_addr().unwrap();

        let shared = transport.shared.lock().unwrap().upgrade().unwrap();
        let _channel = ensure_channel(&shared, peer_addr).unwrap();
        let (_stream, source) = peer.accept().await.unwrap();
        assert_ne!(
            source.port(),
            global_addr.port(),
            "ordinary non-punch TCP dials must use an OS ephemeral port to avoid TIME_WAIT reuse collisions"
        );
    }

    #[tokio::test]
    async fn wildcard_listener_reports_concrete_socket_local_ip_on_recv() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::UNSPECIFIED, traffic);
        let mut endpoint = transport.bind().unwrap();
        let listener_port = transport.bound_socket_addr().unwrap().port();
        let connect_target = SocketAddr::from((Ipv4Addr::LOCALHOST, listener_port));

        let mut peer_stream = TcpStream::connect(connect_target).await.unwrap();
        let mut server_preface = [0u8; 6];
        peer_stream.read_exact(&mut server_preface).await.unwrap();
        peer_stream
            .write_all(&encode(peer_stream.local_addr().unwrap()))
            .await
            .unwrap();
        let payload = b"hello-tcp-local-ip";
        let len = (payload.len() as u16).to_be_bytes();
        peer_stream.write_all(&len).await.unwrap();
        peer_stream.write_all(payload).await.unwrap();

        let mut buf = [0u8; 256];
        let mut meta = [noq_udp::RecvMeta::default()];
        let mut info = [RecvInfo::new(TcpTransport::address(connect_target), None)];
        let count = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                let mut slices = [std::io::IoSliceMut::new(&mut buf)];
                endpoint.poll_recv(cx, &mut slices, &mut meta, &mut info)
            }),
        )
        .await
        .expect("timed out waiting for framed TCP datagram")
        .expect("poll_recv failed");
        assert_eq!(count, 1);
        let expected = RecvInfo::new(
            TcpTransport::address(peer_stream.local_addr().unwrap()),
            Some(TcpTransport::address(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                listener_port,
            )))),
        );
        assert_eq!(
            format!("{:?}", info[0]),
            format!("{expected:?}"),
            "wildcard TCP listener must report the connected socket's concrete local IP (not 0.0.0.0) so routed scope classification sees the real interface IP"
        );
    }

    #[tokio::test]
    async fn remove_channel_evicts_consumed_queue_even_with_pending_preparation_lease() {
        let traffic = Arc::new(Traffic::default());
        let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic).with_punching();
        let _endpoint = transport.bind().unwrap();
        let peer_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();

        let lease = transport.prime(peer_addr).unwrap();
        let (mut accepted, _) = peer_listener.accept().await.unwrap();
        let mut preface = [0u8; 6];
        accepted.read_exact(&mut preface).await.unwrap();
        accepted.write_all(&encode(peer_addr)).await.unwrap();

        let shared = transport.shared.lock().unwrap().upgrade().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if lease.channel.lock().unwrap().active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("primed TCP circuit should activate after preface exchange");

        // Close the accepted socket while `lease` is still held as an uncommitted
        // preparation lease (`owners == 1 && !established_data`). `run_stream`
        // already consumed and dropped `pending_queue`, so `remove_channel` MUST
        // evict the closed channel instead of leaving a BrokenPipe zombie entry.
        drop(accepted);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let evicted = shared
                    .channels
                    .lock()
                    .unwrap()
                    .get(&peer_addr)
                    .is_none_or(|current| !Arc::ptr_eq(current, &lease.channel));
                if evicted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closed stream with consumed pending_queue must be evicted even while preparation lease lives");

        let replacement = ensure_channel(&shared, peer_addr).unwrap();
        assert!(!Arc::ptr_eq(&replacement, &lease.channel));
        assert!(!replacement.lock().unwrap().sender.is_closed());
        drop(lease);
    }

    #[tokio::test]
    async fn reverse_dial_advertising_active_outbound_listener_opens_separate_inbound_circuit() {
        let traffic = Arc::new(Traffic::default());
        let transport_a = TcpTransport::new(Ipv4Addr::LOCALHOST, traffic).with_punching();
        let _endpoint_a = transport_a.bind().unwrap();
        let shared_a = transport_a.shared.lock().unwrap().upgrade().unwrap();
        let addr_a = shared_a.locals[0];

        let listener_b = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();

        let outbound_to_b = ensure_channel(&shared_a, addr_b).unwrap();
        let (mut b_accepted, _) = listener_b.accept().await.unwrap();
        let mut preface = [0u8; 6];
        b_accepted.read_exact(&mut preface).await.unwrap();
        b_accepted.write_all(&encode(addr_b)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if outbound_to_b.lock().unwrap().active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("outbound circuit A -> B should become active");

        // Now B initiates an ordinary reverse dial from an ephemeral port to A,
        // advertising `addr_b` in its TCP preface while `shared_a.channels[addr_b]`
        // is already active (`pending_queue == None`).
        let mut reverse_from_b = TcpStream::connect(addr_a).await.unwrap();
        let reverse_ephemeral = reverse_from_b.local_addr().unwrap();
        reverse_from_b.write_all(&encode(addr_b)).await.unwrap();
        let mut reverse_reply = [0u8; 6];
        tokio::time::timeout(
            Duration::from_secs(2),
            reverse_from_b.read_exact(&mut reverse_reply),
        )
        .await
        .expect("reverse dial should not stall")
        .expect("reverse dial should not be rejected as AlreadyExists");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let has_inbound = shared_a
                    .channels
                    .lock()
                    .unwrap()
                    .get(&reverse_ephemeral)
                    .is_some_and(|ch| ch.lock().unwrap().active);
                if has_inbound {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reverse dial should register an active inbound circuit under socket_peer");
        assert!(outbound_to_b.lock().unwrap().active);
    }

    #[tokio::test]
    async fn committed_punch_listener_channel_permits_subsequent_shared_connections() {
        let transport =
            TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default())).with_punching();
        let _ep = transport.bind().expect("bind transport");
        let round_listener = transport
            .bind_punch_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000)))
            .expect("open round punch listener");
        let punch_addr = round_listener.local_addr();

        let mut peer_sock = TcpStream::connect(punch_addr).await.unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();
        peer_sock.write_all(&encode(peer_addr)).await.unwrap();
        let mut preface = [0u8; 6];
        peer_sock.read_exact(&mut preface).await.unwrap();

        let shared = transport.shared.lock().unwrap().upgrade().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if shared
                    .channels
                    .lock()
                    .unwrap()
                    .get(&peer_addr)
                    .is_some_and(|ch| ch.lock().unwrap().active)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("inbound punch listener socket should activate");

        let custom = TcpTransport::address(peer_addr);
        // Before commit, an unrelated shared connection (202) cannot send
        // ordinary application data over an uncommitted punch-listener circuit.
        assert_eq!(
            shared.path_qualification(&custom, 202),
            CustomPathQualification::ValidationOnly
        );

        // Once connection 101 commits the verified circuit, it becomes a normal
        // shared transport channel (`established_data = true, from_punch_listener = false`)
        // for subsequent shared connections (202) as well.
        PendingTcpPath {
            shared: shared.clone(),
            connection_id: 101,
            peer: peer_addr,
            local_opens: false,
            committed: false,
        }
        .commit();
        assert_eq!(
            shared.path_qualification(&custom, 202),
            CustomPathQualification::Unguarded
        );
        let channel = shared
            .channels
            .lock()
            .unwrap()
            .get(&peer_addr)
            .cloned()
            .unwrap();
        let guard = channel.lock().unwrap();
        assert!(guard.established_data);
        assert!(!guard.from_punch_listener);
    }
}

//! Short-lived physical IPv4 bindings inside the existing Endpoint.
//!
//! Noq carries the socket ID independently of the real local IP. The existing
//! pool owns the descriptor; paths and pending packets retain its identity.
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use futures_util::task::{ArcWake, AtomicWaker, waker_ref};
use ipnet::{Ipv4Net, Ipv6Net};
use iroh_base::EndpointId;

use super::{Config, IpSender, IpTransport};
use crate::{
    metrics::SocketMetrics,
    socket::transports::{RecvInfo, Transmit},
};

/// A physical UDP binding in an Endpoint. IDs are never reused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalSocketId(pub(crate) u64);
impl LocalSocketId {
    /// The Endpoint's original IPv4 transport.
    pub const PRIMARY: Self = Self(0);
    /// Whether this is the original physical transport.
    pub fn is_primary(self) -> bool {
        self == Self::PRIMARY
    }
    /// Stable diagnostic identity, distinct from the OS port and fd.
    pub fn get(self) -> u64 {
        self.0
    }
    pub(crate) fn to_noq(self) -> Option<noq::LocalSocketId> {
        (!self.is_primary()).then(|| noq::LocalSocketId::new(self.0))
    }
    pub(crate) fn from_noq(id: noq::LocalSocketId) -> Self {
        Self(id.get())
    }
}

/// Actual kernel binding, with identity separate from its network address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalSocketBinding {
    /// Unique physical binding identity.
    pub id: LocalSocketId,
    /// Bound port and last observed real destination IP, if available.
    pub local_addr: SocketAddr,
}

/// Process-wide unique ID allocator so [`LocalSocketId`]s never collide across endpoints
/// in the same process (e.g. integration tests or multi-endpoint hosts) in [`PINNED_POOL_INTERFACES`].
static NEXT_POOL_SOCKET_ID: AtomicU64 = AtomicU64::new(0);

/// Process-wide lookup from `noq::LocalSocketId::get()` to OS egress interface index for
/// interface-pinned [`PoolSocket`]s, used by per-path MTU hints and route-backed scope scoring.
static PINNED_POOL_INTERFACES: LazyLock<RwLock<HashMap<u64, u32>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

#[derive(Debug)]
pub(crate) struct PoolSocket {
    pub(crate) id: LocalSocketId,
    pub(crate) remote: EndpointId,
    pub(crate) connection_id: usize,
    io: Mutex<Option<SocketIo>>,
    pool: Weak<PoolState>,
    real_ip: Mutex<Option<IpAddr>>,
    pinned_ip: Mutex<Option<IpAddr>>,
    pinned_interface_index: Option<u32>,
    port: u16,
    retained: AtomicBool,
    path_used: AtomicBool,
}
#[derive(Debug)]
struct SocketIo {
    transport: IpTransport,
    sender: IpSender,
}
impl PoolSocket {
    pub(crate) fn max_transmit_segments(&self) -> std::num::NonZeroUsize {
        self.io
            .lock()
            .expect("pool IO")
            .as_ref()
            .map_or(std::num::NonZeroUsize::MIN, |io| {
                io.transport.max_transmit_segments()
            })
    }

    pub(crate) fn mark_path_used(&self) {
        self.path_used.store(true, Ordering::Release);
    }
    pub(crate) fn has_used_path(&self) -> bool {
        self.path_used.load(Ordering::Acquire)
    }
    pub(crate) fn retain(&self) {
        self.retained.store(true, Ordering::Release);
        if let Some(io) = self.io.lock().expect("pool IO").as_ref() {
            io.transport.set_default_buffer_sizes();
        }
    }
    pub(crate) fn pinned_interface_index(&self) -> Option<u32> {
        self.pinned_interface_index
    }
    pub(crate) fn pinned_interface_for_noq_socket(id: noq::LocalSocketId) -> Option<u32> {
        PINNED_POOL_INTERFACES
            .read()
            .expect("pinned pool interfaces")
            .get(&id.get())
            .copied()
    }
    pub(crate) fn close(&self) {
        self.io.lock().expect("pool IO").take();
        if self.pinned_interface_index.is_some() {
            PINNED_POOL_INTERFACES
                .write()
                .expect("pinned pool interfaces")
                .remove(&self.id.get());
        }
        if let Some(pool) = self.pool.upgrade() {
            pool.remove(self.id);
        }
    }
    pub(crate) fn close_if_pending(&self) {
        if !self.retained.load(Ordering::Acquire) {
            self.close();
        }
    }
    pub(crate) fn is_live(&self) -> bool {
        self.io.lock().expect("pool IO").is_some()
    }
    pub(crate) fn binding(&self) -> LocalSocketBinding {
        LocalSocketBinding {
            id: self.id,
            local_addr: SocketAddr::new(
                self.pinned_ip
                    .lock()
                    .expect("pool pinned IP")
                    .or(*self.real_ip.lock().expect("pool real IP"))
                    .unwrap_or(Ipv4Addr::UNSPECIFIED.into()),
                self.port,
            ),
        }
    }
    pub(crate) fn pin(&self, local: SocketAddr) -> io::Result<()> {
        if local.port() != self.port
            || local.is_ipv6() != self.binding().local_addr.is_ipv6()
            || local.ip().is_unspecified()
        {
            return Err(io::Error::other(
                "winner has invalid physical destination binding",
            ));
        }
        let mut pinned = self.pinned_ip.lock().expect("pool pinned IP");
        if pinned.is_some_and(|ip| ip != local.ip()) {
            return Err(io::Error::other(
                "winner binding already pinned to another interface",
            ));
        }
        *pinned = Some(local.ip());
        Ok(())
    }
    pub(crate) fn is_pinned(&self) -> bool {
        self.pinned_ip.lock().expect("pool pinned IP").is_some()
    }
    pub(crate) fn poll_probe(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddr,
        bytes: &[u8],
        ttl: u8,
        source: Option<IpAddr>,
    ) -> Poll<io::Result<bool>> {
        let mut io = self.io.lock().expect("pool IO");
        let Some(io) = io.as_mut() else {
            return Poll::Ready(Err(io::Error::other("UDP binding closed")));
        };
        let pinned = *self.pinned_ip.lock().expect("pool pinned IP");
        if let (Some(pin), Some(requested)) = (pinned, source)
            && pin.to_canonical() != requested.to_canonical()
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "probe source differs from pinned interface",
            )));
        }
        io.sender
            .poll_send_probe_from_dedicated(cx, remote, bytes, ttl, source.or(pinned))
    }
    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddr,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        // The descriptor chooses the port and the authenticated winner chooses
        // its real source IP.
        let mut io = self.io.lock().expect("pool IO");
        let Some(io) = io.as_mut() else {
            return Poll::Ready(Err(io::Error::other("UDP binding closed")));
        };
        let source = *self.pinned_ip.lock().expect("pool pinned IP");
        if source.is_none() {
            return Poll::Ready(Err(io::Error::other("UDP winner interface not pinned")));
        }
        Pin::new(&mut io.sender).poll_send(cx, remote, source, transmit)
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut io = self.io.lock().expect("pool IO");
        let Some(io) = io.as_mut() else {
            return Poll::Pending;
        };
        let result = io.transport.poll_recv(cx, bufs, metas, infos);
        if let Poll::Ready(Ok(n)) = result {
            let bound_ip = io.transport.local_addr.get().ip().to_canonical();
            let fallback_ip = (!bound_ip.is_unspecified()).then_some(bound_ip);
            for (meta, info) in metas[..n].iter_mut().zip(&mut infos[..n]) {
                let actual_ip = meta.dst_ip.map(|ip| ip.to_canonical()).or(fallback_ip);
                let pinned = *self.pinned_ip.lock().expect("pool pinned IP");
                if pinned.is_some() && pinned != actual_ip {
                    tracing::debug!(
                        local_socket_id = self.id.get(),
                        ?actual_ip,
                        ?pinned,
                        "discard packet addressed to another winner interface"
                    );
                    meta.len = 0;
                    meta.stride = 0;
                    continue;
                }
                // bind_full enables destination-address metadata. Keep its real
                // interface and pass the socket ID as independent I/O metadata.
                // Fall back to the explicitly bound interface IP if the OS/driver
                // degraded IP_PKTINFO and omitted meta.dst_ip.
                if let Some(ip) = actual_ip {
                    *self.real_ip.lock().expect("pool real IP") = Some(ip);
                }
                info.ip_binding = Some(LocalSocketBinding {
                    id: self.id,
                    local_addr: SocketAddr::new(
                        actual_ip.unwrap_or(Ipv4Addr::UNSPECIFIED.into()),
                        self.port,
                    ),
                });
            }
        }
        result
    }
}

impl Drop for PoolSocket {
    fn drop(&mut self) {
        if self.pinned_interface_index.is_some() {
            PINNED_POOL_INTERFACES
                .write()
                .expect("pinned pool interfaces")
                .remove(&self.id.get());
        }
        if let Some(pool) = self.pool.upgrade() {
            pool.remove(self.id);
        }
    }
}

#[derive(Debug)]
struct Registration {
    socket: Weak<PoolSocket>,
    ready: Arc<SocketReady>,
}

#[derive(Debug, Default)]
struct PoolState {
    sockets: Mutex<BTreeMap<LocalSocketId, Registration>>,
    ready: Mutex<VecDeque<LocalSocketId>>,
    recv_waker: AtomicWaker,
}

impl PoolState {
    fn remove(&self, id: LocalSocketId) {
        if let Some(entry) = self.sockets.lock().expect("socket pool").remove(&id) {
            entry.ready.active.store(false, Ordering::Release);
        }
        self.ready
            .lock()
            .expect("ready sockets")
            .retain(|queued| *queued != id);
    }
}

#[derive(Debug)]
struct SocketReady {
    id: LocalSocketId,
    pool: Weak<PoolState>,
    queued: AtomicBool,
    active: AtomicBool,
}

impl ArcWake for SocketReady {
    fn wake_by_ref(this: &Arc<Self>) {
        if !this.queued.swap(true, Ordering::AcqRel)
            && let Some(pool) = this.pool.upgrade()
        {
            let mut queue = pool.ready.lock().expect("ready sockets");
            if this.active.load(Ordering::Acquire) {
                queue.push_back(this.id);
                drop(queue);
                pool.recv_waker.wake();
            }
        }
    }
}

/// Weak registry: only a live round or its original Connection owns descriptors.
/// The receive queue holds readiness identities without retaining descriptors.
#[derive(Debug, Default)]
pub(crate) struct SocketPool {
    state: Arc<PoolState>,
    #[cfg(feature = "miocube-test-hooks")]
    force_ttl_unavailable: AtomicBool,
}
impl std::fmt::Display for SocketPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IPv4ListenerPool")
    }
}
impl SocketPool {
    const MAX_SOCKETS: usize = 1024;
    pub(crate) fn register_recv_waker(&self, cx: &Context<'_>) {
        self.state.recv_waker.register(cx.waker());
    }
    pub(crate) fn has_sockets(&self) -> bool {
        !self.state.sockets.lock().expect("socket pool").is_empty()
    }
    pub(crate) fn bind_on(
        &self,
        source: Option<IpAddr>,
        remote: EndpointId,
        connection_id: usize,
        metrics: Arc<SocketMetrics>,
    ) -> io::Result<Arc<PoolSocket>> {
        self.bind_on_interface(source, None, remote, connection_id, metrics)
    }

    pub(crate) fn bind_on_interface(
        &self,
        source: Option<IpAddr>,
        pinned_interface: Option<(u32, Option<String>)>,
        remote: EndpointId,
        connection_id: usize,
        metrics: Arc<SocketMetrics>,
    ) -> io::Result<Arc<PoolSocket>> {
        let mut sockets = self.state.sockets.lock().expect("socket pool");
        if sockets.len() >= Self::MAX_SOCKETS {
            return Err(io::Error::other("Endpoint UDP listener capacity exhausted"));
        }
        let config = match source.unwrap_or(Ipv4Addr::UNSPECIFIED.into()) {
            IpAddr::V4(source) => Config::V4 {
                ip_net: Ipv4Net::new(source, 0).expect("IPv4 network"),
                port: 0,
                is_required: true,
                is_default: false,
            },
            IpAddr::V6(source) => Config::V6 {
                ip_net: Ipv6Net::new(source, 0).expect("IPv6 network"),
                scope_id: if source.is_unicast_link_local() {
                    pinned_interface.as_ref().map_or(0, |(idx, _)| *idx)
                } else {
                    0
                },
                port: 0,
                is_required: true,
                is_default: false,
            },
        };
        let transport = IpTransport::bind_pool_with_interface(config, metrics, pinned_interface)?;
        let pinned_interface_index = transport.pinned_interface_index();
        let port = transport.local_addr.get().port();
        let sender = transport.create_sender();
        #[cfg(feature = "miocube-test-hooks")]
        if self.force_ttl_unavailable.load(Ordering::Acquire) {
            sender.test_force_ttl_unavailable();
        }
        let id = LocalSocketId(
            NEXT_POOL_SOCKET_ID
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| io::Error::other("UDP socket IDs exhausted"))?
                + 1,
        );
        if let Some(ifindex) = pinned_interface_index {
            PINNED_POOL_INTERFACES
                .write()
                .expect("pinned pool interfaces")
                .insert(id.get(), ifindex);
        }
        let socket = Arc::new(PoolSocket {
            id,
            remote,
            connection_id,
            io: Mutex::new(Some(SocketIo { transport, sender })),
            pool: Arc::downgrade(&self.state),
            real_ip: Mutex::new(source),
            pinned_ip: Mutex::new(None),
            pinned_interface_index,
            port,
            retained: AtomicBool::new(false),
            path_used: AtomicBool::new(false),
        });
        let ready = Arc::new(SocketReady {
            id,
            pool: Arc::downgrade(&self.state),
            queued: AtomicBool::new(false),
            active: AtomicBool::new(true),
        });
        sockets.insert(
            id,
            Registration {
                socket: Arc::downgrade(&socket),
                ready: ready.clone(),
            },
        );
        drop(sockets);
        SocketReady::wake_by_ref(&ready);
        Ok(socket)
    }
    pub(crate) fn get(&self, id: LocalSocketId) -> Option<Arc<PoolSocket>> {
        let socket = self
            .state
            .sockets
            .lock()
            .expect("socket pool")
            .get(&id)?
            .socket
            .upgrade()?;
        socket.is_live().then_some(socket)
    }
    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) fn test_force_ttl_unavailable(&self) {
        self.force_ttl_unavailable.store(true, Ordering::Release);
        let sockets = self
            .state
            .sockets
            .lock()
            .expect("socket pool")
            .values()
            .filter_map(|entry| entry.socket.upgrade())
            .collect::<Vec<_>>();
        for socket in sockets {
            if let Some(io) = socket.io.lock().expect("pool IO").as_mut() {
                io.sender.test_force_ttl_unavailable();
            }
        }
    }
    pub(crate) fn actual_ip(&self, id: LocalSocketId) -> Option<IpAddr> {
        let ip = self.get(id)?.binding().local_addr.ip();
        (!ip.is_unspecified()).then_some(ip)
    }
    /// Close pending rounds on a network change and retired interface bindings.
    /// A retained winner remains usable when its actual interface still exists.
    pub(crate) fn on_network_change(
        &self,
        actual_ips: &std::collections::HashSet<IpAddr>,
        forced: bool,
    ) {
        let sockets = self
            .state
            .sockets
            .lock()
            .expect("socket pool")
            .values()
            .filter_map(|entry| entry.socket.upgrade())
            .collect::<Vec<_>>();
        for socket in sockets {
            let ip = socket.binding().local_addr.ip();
            if !ip.is_unspecified() && !actual_ips.contains(&ip) {
                socket.close();
            } else if forced {
                socket.close_if_pending();
            }
        }
    }
    pub(crate) fn poll_send(
        &self,
        cx: &mut Context<'_>,
        id: LocalSocketId,
        source: Option<IpAddr>,
        remote: SocketAddr,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(socket) = self.get(id) else {
            return Poll::Ready(Err(io::Error::other("UDP binding no longer live")));
        };
        if source.is_some_and(|ip| ip.to_canonical() != socket.binding().local_addr.ip()) {
            return Poll::Ready(Err(io::Error::other(
                "UDP source differs from pinned interface",
            )));
        }
        socket.poll_send(cx, remote, transmit)
    }
    pub(crate) fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.state.recv_waker.register(cx.waker());
        let attempts = self.state.ready.lock().expect("ready sockets").len();
        for _ in 0..attempts {
            let Some(id) = self.state.ready.lock().expect("ready sockets").pop_front() else {
                break;
            };
            let registered = {
                let sockets = self.state.sockets.lock().expect("socket pool");
                sockets.get(&id).and_then(|entry| {
                    entry
                        .socket
                        .upgrade()
                        .map(|socket| (socket, entry.ready.clone()))
                })
            };
            let Some((socket, ready)) = registered else {
                continue;
            };
            ready.queued.store(false, Ordering::Release);
            let waker = waker_ref(&ready);
            let mut socket_cx = Context::from_waker(&waker);
            if let Poll::Ready(result) = socket.poll_recv(&mut socket_cx, bufs, metas, infos) {
                // A socket can still have another batch buffered after this one.
                SocketReady::wake_by_ref(&ready);
                return Poll::Ready(result);
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_test_socket_id() -> LocalSocketId {
        LocalSocketId(NEXT_POOL_SOCKET_ID.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn dummy_pool_socket(id: LocalSocketId, pinned_interface_index: Option<u32>) -> PoolSocket {
        if let Some(ifindex) = pinned_interface_index {
            PINNED_POOL_INTERFACES
                .write()
                .expect("pinned pool interfaces")
                .insert(id.get(), ifindex);
        }
        PoolSocket {
            id,
            remote: iroh_base::SecretKey::from_bytes(&[1u8; 32]).public(),
            connection_id: 1,
            io: Mutex::new(None),
            pool: Weak::new(),
            real_ip: Mutex::new(None),
            pinned_ip: Mutex::new(None),
            pinned_interface_index,
            port: 0,
            retained: AtomicBool::new(false),
            path_used: AtomicBool::new(false),
        }
    }

    #[test]
    fn pinned_interface_lookup_and_cleanup_on_close_and_drop() {
        assert_eq!(
            crate::pinned_interface_for_local_socket(LocalSocketId::PRIMARY),
            None
        );

        let unpinned_id = next_test_socket_id();
        let unpinned = dummy_pool_socket(unpinned_id, None);
        assert_eq!(crate::pinned_interface_for_local_socket(unpinned_id), None);
        drop(unpinned);

        let close_id = next_test_socket_id();
        let to_close = dummy_pool_socket(close_id, Some(42));
        assert_eq!(crate::pinned_interface_for_local_socket(close_id), Some(42));
        to_close.close();
        assert_eq!(crate::pinned_interface_for_local_socket(close_id), None);
        drop(to_close);

        let drop_id = next_test_socket_id();
        let to_drop = dummy_pool_socket(drop_id, Some(77));
        assert_eq!(crate::pinned_interface_for_local_socket(drop_id), Some(77));
        drop(to_drop);
        assert_eq!(crate::pinned_interface_for_local_socket(drop_id), None);
    }
}

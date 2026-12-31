#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(windows)]
use std::os::windows::io::{AsSocket, BorrowedSocket};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc, RwLock, RwLockReadGuard, TryLockError,
        atomic::{AtomicBool, AtomicU32},
    },
    task::{Context, Poll},
};

use atomic_waker::AtomicWaker;
use noq_udp::Transmit;
use tokio::io::Interest;
use tracing::{debug, trace, warn};

use super::IpFamily;

mod egress;
mod traversal;

pub use self::egress::{
    UdpEgressRoute, egress_udp_payload_cap_for_interface, resolve_udp_egress,
};
pub(crate) use self::egress::{UdpEgressVerdict, resolve_udp_egress_verdict};

#[cfg(any(windows, test))]
const ROUTE_VERDICT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct CachedRouteVerdict {
    epoch: u64,
    local: SocketAddr,
    dst_ip: std::net::IpAddr,
    source: Option<std::net::IpAddr>,
    allowed: bool,
    at: std::time::Instant,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct RouteVerdictCache {
    entries: [Option<CachedRouteVerdict>; 8],
}

#[cfg(any(windows, test))]
impl RouteVerdictCache {
    fn matches_key(
        entry: &CachedRouteVerdict,
        epoch: u64,
        local: SocketAddr,
        dst_ip: std::net::IpAddr,
        source: Option<std::net::IpAddr>,
    ) -> bool {
        entry.epoch == epoch
            && entry.local == local
            && entry.dst_ip == dst_ip
            && entry.source == source
    }

    fn is_live(entry: &CachedRouteVerdict, now: std::time::Instant, epoch: u64) -> bool {
        entry.epoch == epoch && now.saturating_duration_since(entry.at) < ROUTE_VERDICT_CACHE_TTL
    }

    fn lookup(
        &mut self,
        now: std::time::Instant,
        epoch: u64,
        local: SocketAddr,
        dst_ip: std::net::IpAddr,
        source: Option<std::net::IpAddr>,
    ) -> Option<bool> {
        let idx = self.entries.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|entry| Self::matches_key(entry, epoch, local, dst_ip, source))
        })?;
        let entry = self.entries[idx]?;
        if now.saturating_duration_since(entry.at) >= ROUTE_VERDICT_CACHE_TTL {
            self.entries[idx] = None;
            return None;
        }
        if idx > 0 {
            self.entries[..=idx].rotate_right(1);
        }
        Some(entry.allowed)
    }

    fn insert(
        &mut self,
        now: std::time::Instant,
        epoch: u64,
        local: SocketAddr,
        dst_ip: std::net::IpAddr,
        source: Option<std::net::IpAddr>,
        allowed: bool,
    ) {
        let verdict = CachedRouteVerdict {
            epoch,
            local,
            dst_ip,
            source,
            allowed,
            at: now,
        };
        if let Some(idx) = self.entries.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|entry| Self::matches_key(entry, epoch, local, dst_ip, source))
        }) {
            self.entries[idx] = Some(verdict);
            if idx > 0 {
                self.entries[..=idx].rotate_right(1);
            }
            return;
        }
        if let Some(idx) = self.entries.iter().position(|slot| {
            slot.as_ref()
                .is_none_or(|entry| !Self::is_live(entry, now, epoch))
        }) {
            self.entries[idx] = Some(verdict);
            if idx > 0 {
                self.entries[..=idx].rotate_right(1);
            }
            return;
        }
        self.entries.rotate_right(1);
        self.entries[0] = Some(verdict);
    }
}

// Reuse query channel, scratch, and short-TTL Windows route verdicts keyed by
// `virtual_network_exclusion_epoch()` so hot-path QUIC sends do not call
// `GetBestRoute2` + `ConvertInterfaceLuidToAlias/NameW` under `noq::Connection` lock.
#[derive(Default)]
struct RouteQuery {
    #[cfg(target_os = "linux")]
    socket: Option<netlink_sys::Socket>,
    #[cfg(target_os = "linux")]
    sequence: u32,
    #[cfg(target_os = "linux")]
    buffer: Vec<u8>,
    #[cfg(windows)]
    verdict_cache: RouteVerdictCache,
    pinned_verdict: Option<(u64, u32, bool)>,
}

fn check_egress(
    local: SocketAddr,
    dst: SocketAddr,
    explicit: Option<std::net::IpAddr>,
    pinned_interface_index: Option<u32>,
) -> io::Result<()> {
    check_route(
        &mut RouteQuery::default(),
        local,
        dst,
        explicit,
        pinned_interface_index,
    )
}

// Use a route lookup for the actual UDP tuple. Checking which interface
// *owns* the source address is not sufficient on a weak-host IP stack.
#[cfg(any(target_os = "linux", windows))]
fn check_route(
    query: &mut RouteQuery,
    local: SocketAddr,
    dst: SocketAddr,
    explicit: Option<std::net::IpAddr>,
    pinned_interface_index: Option<u32>,
) -> io::Result<()> {
    if let Some(pinned_idx) = pinned_interface_index {
        return egress::check_pinned_interface_allowed(query, pinned_idx, local, dst, explicit);
    }
    use crate::address_scope::{excluded_egress, exclusions_active, is_excluded_virtual_ip};
    let epoch = crate::address_scope::virtual_network_exclusion_epoch();
    if !exclusions_active() {
        return Ok(());
    }
    let source = explicit
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified())
        .or_else(|| (!local.ip().is_unspecified()).then(|| local.ip().to_canonical()));
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UDP route enters an excluded virtual network",
        )
    };
    if is_excluded_virtual_ip(dst.ip())
        || is_excluded_virtual_ip(local.ip())
        || source.is_some_and(is_excluded_virtual_ip)
    {
        return Err(denied());
    }
    #[cfg(windows)]
    let dst_ip = dst.ip().to_canonical();
    #[cfg(windows)]
    if let Some(allowed) = query.verdict_cache.lookup(
        std::time::Instant::now(),
        epoch,
        local,
        dst_ip,
        source,
    ) && epoch == crate::address_scope::virtual_network_exclusion_epoch()
    {
        return if allowed { Ok(()) } else { Err(denied()) };
    }
    let (index, names, actual) = udp_route(query, local, dst, source)?;
    let blocked = is_excluded_virtual_ip(actual)
        || excluded_egress(index, &[&names.0, &names.1])
        || epoch != crate::address_scope::virtual_network_exclusion_epoch();
    #[cfg(windows)]
    if epoch == crate::address_scope::virtual_network_exclusion_epoch() {
        query.verdict_cache.insert(
            std::time::Instant::now(),
            epoch,
            local,
            dst_ip,
            source,
            !blocked,
        );
    }
    if blocked {
        return Err(denied());
    }
    Ok(())
}

/// Best-effort local UDP payload capacity (`interface_mtu - IP/UDP headers`) for
/// routing packets to `dst` from optional `source`.
///
/// Used purely as a 0-RTT hint when the local egress interface MTU is smaller than
/// standard QUIC `BASE_PLPMTU` (1200B), such as a 1214B VPN tunnel. Returns `None`
/// if unavailable; callers fall back to reactive `EMSGSIZE` / RFC 8899 probing.
pub fn egress_udp_payload_cap(
    dst: SocketAddr,
    source: Option<std::net::IpAddr>,
) -> Option<u16> {
    let canonical_ip = dst.ip().to_canonical();
    if canonical_ip.is_loopback() || canonical_ip.is_unspecified() {
        return None;
    }
    let header_overhead: u32 = if canonical_ip.is_ipv4() { 28 } else { 48 };
    let mtu = egress_interface_mtu(SocketAddr::new(canonical_ip, dst.port()), source)?;
    if !(576..=65_535).contains(&mtu) {
        return None;
    }
    u16::try_from(mtu.saturating_sub(header_overhead)).ok()
}

#[cfg(target_os = "linux")]
fn egress_interface_mtu(dst: SocketAddr, source: Option<std::net::IpAddr>) -> Option<u32> {
    let local = if dst.is_ipv4() {
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
    };
    let (_index, (name, _), _actual) =
        udp_route(&mut RouteQuery::default(), local, dst, source).ok()?;
    let raw = std::fs::read_to_string(format!("/sys/class/net/{name}/mtu")).ok()?;
    raw.trim().parse::<u32>().ok()
}

#[cfg(windows)]
fn egress_interface_mtu(dst: SocketAddr, source: Option<std::net::IpAddr>) -> Option<u32> {
    use windows::Win32::{
        NetworkManagement::IpHelper::{
            GetBestRoute2, GetIpInterfaceEntry, InitializeIpInterfaceEntry, MIB_IPFORWARD_ROW2,
            MIB_IPINTERFACE_ROW,
        },
        Networking::WinSock::SOCKADDR_INET,
    };
    let source = source
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified() && ip.is_ipv4() == dst.is_ipv4())
        .map(|ip| SOCKADDR_INET::from(SocketAddr::new(ip, 0)));
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut selected = SOCKADDR_INET::default();
    let status = unsafe {
        GetBestRoute2(
            None,
            0,
            source.as_ref().map(std::ptr::from_ref),
            &dst.into(),
            0,
            &mut route,
            &mut selected,
        )
    };
    if status.0 != 0 {
        return None;
    }
    let mut iface = MIB_IPINTERFACE_ROW::default();
    unsafe {
        InitializeIpInterfaceEntry(&mut iface);
        iface.Family = selected.si_family;
    }
    iface.InterfaceLuid = route.InterfaceLuid;
    let status = unsafe { GetIpInterfaceEntry(&mut iface) };
    if status.0 != 0 {
        return None;
    }
    Some(iface.NlMtu)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn egress_interface_mtu(_dst: SocketAddr, _source: Option<std::net::IpAddr>) -> Option<u32> {
    None
}

#[cfg(not(any(target_os = "linux", windows)))]
fn check_route(
    query: &mut RouteQuery,
    local: SocketAddr,
    dst: SocketAddr,
    explicit: Option<std::net::IpAddr>,
    pinned_interface_index: Option<u32>,
) -> io::Result<()> {
    if let Some(pinned_idx) = pinned_interface_index {
        return egress::check_pinned_interface_allowed(query, pinned_idx, local, dst, explicit);
    }
    use crate::address_scope::is_excluded_virtual_ip;
    if [Some(local.ip()), Some(dst.ip()), explicit]
        .into_iter()
        .flatten()
        .any(is_excluded_virtual_ip)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn udp_route(
    query: &mut RouteQuery,
    local: SocketAddr,
    dst: SocketAddr,
    source: Option<std::net::IpAddr>,
) -> io::Result<(u32, (String, String), std::net::IpAddr)> {
    use netlink_packet_core::{NLM_F_REQUEST, NetlinkMessage, NetlinkPayload};
    use netlink_packet_route::{
        AddressFamily, RouteNetlinkMessage,
        route::{RouteAddress, RouteAttribute, RouteMessage},
    };
    let ip = dst.ip().to_canonical();
    let mut route = RouteMessage::default();
    route.header.address_family = if ip.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    route.header.destination_prefix_length = if ip.is_ipv4() { 32 } else { 128 };
    route.attributes.extend([
        RouteAttribute::Destination(ip.into()),
        RouteAttribute::IpProto(17),
        RouteAttribute::Sport(local.port()),
        RouteAttribute::Dport(dst.port()),
    ]);
    if let Some(source) = source {
        route.header.source_prefix_length = route.header.destination_prefix_length;
        route.attributes.push(RouteAttribute::Source(source.into()));
    }
    if let SocketAddr::V6(v6) = dst
        && v6.scope_id() != 0
    {
        route.attributes.push(RouteAttribute::Oif(v6.scope_id()));
    }
    let mut req = NetlinkMessage::from(RouteNetlinkMessage::GetRoute(route));
    req.header.flags = NLM_F_REQUEST;
    query.sequence = query.sequence.wrapping_add(1);
    req.header.sequence_number = query.sequence;
    req.finalize();
    // Discard the socket on any failure: a delayed reply cannot satisfy a later send.
    let sock = match query.socket.take() {
        Some(socket) => socket,
        None => netlink_sys::Socket::new(netlink_sys::protocols::NETLINK_ROUTE)?,
    };
    let buffer = &mut query.buffer;
    buffer.resize(req.buffer_len(), 0);
    req.serialize(buffer);
    sock.send_to(buffer, &netlink_sys::SocketAddr::new(0, 0), 0)?;
    buffer.clear();
    buffer.reserve(4096);
    let (_, origin) = sock
        .recv_from(buffer, libc::MSG_DONTWAIT)
        .map_err(|e| io::Error::other(format!("UDP route lookup: {e}")))?;
    let no_route = || io::Error::other("cannot determine kernel UDP egress");
    if origin.port_number() != 0 {
        return Err(no_route());
    }
    let msg =
        NetlinkMessage::<RouteNetlinkMessage>::deserialize(buffer).map_err(io::Error::other)?;
    if msg.header.sequence_number != query.sequence {
        return Err(no_route());
    }
    let NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewRoute(route)) = msg.payload else {
        return Err(no_route());
    };
    let mut index = None;
    let mut actual = source;
    for attr in route.attributes {
        match attr {
            RouteAttribute::Oif(i) => index = Some(i),
            RouteAttribute::PrefSource(RouteAddress::Inet(ip)) if source.is_none() => {
                actual = Some(ip.into())
            }
            RouteAttribute::PrefSource(RouteAddress::Inet6(ip)) if source.is_none() => {
                actual = Some(ip.into())
            }
            _ => {}
        }
    }
    let index = index.ok_or_else(no_route)?;
    let mut name = [0; libc::IF_NAMESIZE];
    if unsafe { libc::if_indextoname(index, name.as_mut_ptr()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let actual = actual.ok_or_else(no_route)?;
    query.socket = Some(sock);
    Ok((index, (name, String::new()), actual))
}

#[cfg(windows)]
fn udp_route(
    _query: &mut RouteQuery,
    local: SocketAddr,
    dst: SocketAddr,
    source: Option<std::net::IpAddr>,
) -> io::Result<(u32, (String, String), std::net::IpAddr)> {
    use windows::Win32::{
        NetworkManagement::IpHelper::{
            ConvertInterfaceLuidToAlias, ConvertInterfaceLuidToNameW, GetBestRoute2,
            MIB_IPFORWARD_ROW2,
        },
        Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_INET},
    };
    let dst = if dst.ip() == dst.ip().to_canonical() {
        dst
    } else {
        SocketAddr::new(dst.ip().to_canonical(), dst.port())
    };
    let source = source.map(|ip| SOCKADDR_INET::from(SocketAddr::new(ip, local.port())));
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut selected = SOCKADDR_INET::default();
    let ok = |status: windows::Win32::Foundation::WIN32_ERROR| {
        if status.0 == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status.0 as i32))
        }
    };
    ok(unsafe {
        GetBestRoute2(
            None,
            0,
            source.as_ref().map(std::ptr::from_ref),
            &dst.into(),
            0,
            &mut route,
            &mut selected,
        )
    })?;
    if route.Metric >= 4096 {
        return Err(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "Windows route metric >= 4096 indicates unreachable next-hop neighbor",
        ));
    }
    let actual = unsafe {
        match selected.si_family {
            AF_INET => std::net::IpAddr::V4(selected.Ipv4.sin_addr.into()),
            AF_INET6 => std::net::IpAddr::V6(selected.Ipv6.sin6_addr.into()),
            _ => return Err(io::Error::other("unknown UDP source family")),
        }
    };
    let mut alias = [0; 257];
    let mut name = [0; 257];
    ok(unsafe { ConvertInterfaceLuidToAlias(&route.InterfaceLuid, &mut alias) })?;
    ok(unsafe { ConvertInterfaceLuidToNameW(&route.InterfaceLuid, &mut name) })?;
    Ok((
        route.InterfaceIndex,
        (
            egress::decode_utf16_nul(&alias),
            egress::decode_utf16_nul(&name),
        ),
        actual,
    ))
}

// Keep the gate inside try_io: readiness may have been lost since the previous poll.
fn submit(
    socket: &tokio::net::UdpSocket,
    state: &noq_udp::UdpSocketState,
    transmit: &Transmit<'_>,
    confirmed: bool,
    pinned_interface_index: Option<u32>,
) -> io::Result<()> {
    submit_with_route(
        socket,
        state,
        transmit,
        confirmed,
        &mut RouteQuery::default(),
        pinned_interface_index,
    )
}

fn submit_with_route(
    socket: &tokio::net::UdpSocket,
    state: &noq_udp::UdpSocketState,
    transmit: &Transmit<'_>,
    _confirmed: bool,
    query: &mut RouteQuery,
    pinned_interface_index: Option<u32>,
) -> io::Result<()> {
    socket.try_io(Interest::WRITABLE, || {
        check_route(
            query,
            socket.local_addr()?,
            transmit.destination,
            transmit.src_ip,
            pinned_interface_index,
        )?;
        state.try_send(socket.into(), transmit)
    })
}

/// Wrapper around a tokio UDP socket.
#[derive(Debug)]
pub struct UdpSocket {
    socket: RwLock<SocketState>,
    recv_waker: AtomicWaker,
    send_waker: AtomicWaker,
    /// Set to true, when an error occurred, that means we need to rebind the socket.
    is_broken: AtomicBool,
    /// Optional OS interface index this socket is pinned to for egress (`0` = unpinned).
    pinned_interface_index: AtomicU32,
    /// Serializes temporary socket-level `IP_TTL` / `IPV6_UNICAST_HOPS` overrides on dedicated
    /// traversal pool sockets so concurrent callers cannot leak a reduced TTL onto each other.
    dedicated_ttl_lock: std::sync::Mutex<()>,
    #[cfg(feature = "miocube-test-hooks")]
    ttl_unavailable: AtomicBool,
}

/// UDP socket read/write buffer size (7MB). The value of 7MB is chosen as it
/// is the max supported by a default configuration of macOS. Some platforms will silently clamp the value.
const SOCKET_BUFFER_SIZE: usize = 7 << 20;

/// Opts the socket in to receiving on restricted interfaces.
///
/// Apple delivers traffic arriving on restricted interfaces, AWDL (`awdl0`)
/// among them, only to sockets that set `SO_RECV_ANYIF`. Without it a peer
/// dialing our `fe80::…%awdl0` address never reaches us, even though the link
/// itself works.
#[cfg(target_vendor = "apple")]
fn set_recv_anyif(socket: &socket2::Socket) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    /// From `<sys/socket.h>`; not exported by `libc`.
    const SO_RECV_ANYIF: libc::c_int = 0x1104;
    let one: libc::c_int = 1;
    // SAFETY: the fd is open for the lifetime of `socket`, and `optval` points
    // to a `c_int` of the length passed.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_RECV_ANYIF,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(
    rustdoc::broken_intra_doc_links,
    reason = "AsFd and AsSocket are only conditionally imported based on the target"
)]
/// A socket that is about to be bound, handed to the hook set with
/// [`BindOptions::configure_socket`].
///
/// It implements [`AsFd`] on unix and [`AsSocket`] on Windows, which is what
/// socket wrappers take, so the hook can set options with the socket crate of
/// its choice: `socket2::SockRef::from(&socket)`, or plain `libc::setsockopt`
/// on the raw fd.
#[derive(Debug)]
pub struct SocketRef<'a>(&'a socket2::Socket);

#[cfg(unix)]
impl AsFd for SocketRef<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(windows)]
impl AsSocket for SocketRef<'_> {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.0.as_socket()
    }
}

/// The hook set with [`BindOptions::configure_socket`].
type Configurator = Arc<dyn Fn(SocketRef<'_>, IpFamily) -> io::Result<()> + Send + Sync>;

/// Default socket buffer size for temporary traversal pool sockets (64 KiB).
///
/// A single birthday-attack round can bind up to 256 temporary sockets; using the
/// 7 MiB QUIC throughput buffer on each would request ~3.58 GiB from the kernel.
/// Winning sockets enlarge back to [`SOCKET_BUFFER_SIZE`] on retention.
pub const POOL_SOCKET_BUFFER_SIZE: usize = 64 * 1024;

/// Options to bind a [`UdpSocket`] with.
///
/// Used by [`UdpSocket::bind_with`]. The default options match what the other
/// `bind_*` constructors use.
#[derive(derive_more::Debug, Default, Clone)]
pub struct BindOptions {
    #[debug(skip)]
    configure: Option<Configurator>,
    buffer_size: Option<usize>,
    pinned_interface: Option<(u32, Option<String>)>,
}

impl BindOptions {
    /// Creates the default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the initial `SO_RCVBUF` / `SO_SNDBUF` size requested on bind.
    pub fn buffer_size(mut self, size: usize) -> Self {
        self.buffer_size = Some(size);
        self
    }

    /// Pins this socket's egress traffic to a specific OS network interface.
    ///
    /// Applied on initial bind and on every automatic rebind. Fails closed with
    /// [`io::ErrorKind::PermissionDenied`] if the requested interface matches an
    /// excluded virtual interface.
    pub fn bind_interface(
        mut self,
        interface_index: u32,
        interface_name: Option<String>,
    ) -> Self {
        self.pinned_interface = Some((interface_index, interface_name));
        self
    }

    /// Sets a hook to run on the socket just before it is bound.
    ///
    /// This is the escape hatch for socket options this crate does not model
    /// itself, like `SO_MARK` on Linux or `IP_BOUND_IF` on Apple platforms. The
    /// hook runs on every bind, including the rebinds [`UdpSocket`] does to
    /// recover from network changes, since each of those creates a new socket.
    /// That also lets the hook pick up state that changed in between, like the
    /// interface the default route now points at.
    ///
    /// An error from the hook fails the bind, rather than leaving a socket that
    /// silently missed its configuration.
    ///
    /// ```no_run
    /// use std::net::{Ipv4Addr, SocketAddr};
    ///
    /// use netwatch::{BindOptions, UdpSocket};
    ///
    /// let opts = BindOptions::new().configure_socket(|socket, _family| {
    ///     socket2::SockRef::from(&socket).set_recv_buffer_size(1 << 20)
    /// });
    /// let socket = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), opts)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn configure_socket(
        mut self,
        configure: impl Fn(SocketRef<'_>, IpFamily) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(configure));
        self
    }
}

impl UdpSocket {
    /// Bind only Ipv4 on any interface.
    pub fn bind_v4(port: u16) -> io::Result<Self> {
        Self::bind(IpFamily::V4, port)
    }

    /// Bind only Ipv6 on any interface.
    pub fn bind_v6(port: u16) -> io::Result<Self> {
        Self::bind(IpFamily::V6, port)
    }

    /// Bind only Ipv4 on localhost.
    pub fn bind_local_v4(port: u16) -> io::Result<Self> {
        Self::bind_local(IpFamily::V4, port)
    }

    /// Bind only Ipv6 on localhost.
    pub fn bind_local_v6(port: u16) -> io::Result<Self> {
        Self::bind_local(IpFamily::V6, port)
    }

    /// Bind to the given port only on localhost.
    pub fn bind_local(network: IpFamily, port: u16) -> io::Result<Self> {
        let addr = SocketAddr::new(network.local_addr(), port);
        Self::bind_with(addr, BindOptions::default())
    }

    /// Bind to the given port and listen on all interfaces.
    pub fn bind(network: IpFamily, port: u16) -> io::Result<Self> {
        let addr = SocketAddr::new(network.unspecified_addr(), port);
        Self::bind_with(addr, BindOptions::default())
    }

    /// Bind to any provided [`SocketAddr`].
    pub fn bind_full(addr: impl Into<SocketAddr>) -> io::Result<Self> {
        Self::bind_with(addr, BindOptions::default())
    }

    /// Bind to any provided [`SocketAddr`], using the given [`BindOptions`].
    pub fn bind_with(addr: impl Into<SocketAddr>, opts: BindOptions) -> io::Result<Self> {
        let socket = SocketState::bind(
            addr.into(),
            opts.configure,
            opts.buffer_size,
            opts.pinned_interface,
        )?;
        let pinned_interface_index = AtomicU32::new(socket.pinned_interface_index().unwrap_or(0));

        Ok(UdpSocket {
            socket: RwLock::new(socket),
            recv_waker: AtomicWaker::default(),
            send_waker: AtomicWaker::default(),
            is_broken: AtomicBool::new(false),
            pinned_interface_index,
            dedicated_ttl_lock: std::sync::Mutex::new(()),
            #[cfg(feature = "miocube-test-hooks")]
            ttl_unavailable: AtomicBool::new(false),
        })
    }

    /// Returns the OS interface index this socket is pinned to, if any.
    pub fn pinned_interface_index(&self) -> Option<u32> {
        let idx = self
            .pinned_interface_index
            .load(std::sync::atomic::Ordering::Acquire);
        (idx != 0).then_some(idx)
    }

    /// Enlarges this socket's kernel send/receive buffers to [`SOCKET_BUFFER_SIZE`].
    ///
    /// Used when a temporary traversal pool socket wins and is promoted to carry QUIC traffic.
    pub fn set_default_buffer_sizes(&self) {
        let guard = self.socket.read().unwrap();
        if let Ok((socket, _)) = guard.try_get_connected() {
            let sock_ref = socket2::SockRef::from(socket);
            if let Err(err) = sock_ref.set_recv_buffer_size(SOCKET_BUFFER_SIZE) {
                debug!(
                    "failed to enlarge recv_buffer_size to {}: {:?}",
                    SOCKET_BUFFER_SIZE, err
                );
            }
            if let Err(err) = sock_ref.set_send_buffer_size(SOCKET_BUFFER_SIZE) {
                debug!(
                    "failed to enlarge send_buffer_size to {}: {:?}",
                    SOCKET_BUFFER_SIZE, err
                );
            }
        }
    }

    /// Is the socket broken and needs a rebind?
    pub fn is_broken(&self) -> bool {
        self.is_broken.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Marks this socket as needing a rebind
    fn mark_broken(&self) {
        self.is_broken
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Rebind the underlying socket.
    pub fn rebind(&self) -> io::Result<()> {
        {
            let mut guard = self.socket.write().unwrap();
            guard.rebind()?;
            self.pinned_interface_index.store(
                guard.pinned_interface_index().unwrap_or(0),
                std::sync::atomic::Ordering::Release,
            );

            // Clear errors
            self.is_broken
                .store(false, std::sync::atomic::Ordering::Release);

            drop(guard);
        }

        // wakeup
        self.wake_all();

        Ok(())
    }

    /// Receives a single datagram message on the socket from the remote address
    /// to which it is connected. On success, returns the number of bytes read.
    ///
    /// The function must be called with valid byte array `buf` of sufficient
    /// size to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    ///
    /// The [`connect`] method will connect this socket to a remote address.
    /// This method will fail if the socket is not connected.
    ///
    /// [`connect`]: method@Self::connect
    pub fn recv<'a, 'b>(&'b self, buffer: &'a mut [u8]) -> RecvFut<'a, 'b> {
        RecvFut {
            socket: self,
            buffer,
        }
    }

    /// Receives a single datagram message on the socket. On success, returns
    /// the number of bytes read and the origin.
    ///
    /// The function must be called with valid byte array `buf` of sufficient
    /// size to hold the message bytes. If a message is too long to fit in the
    /// supplied buffer, excess bytes may be discarded.
    pub fn recv_from<'a, 'b>(&'b self, buffer: &'a mut [u8]) -> RecvFromFut<'a, 'b> {
        RecvFromFut {
            socket: self,
            buffer,
        }
    }

    /// Sends data on the socket to the remote address that the socket is
    /// connected to.
    ///
    /// The [`connect`] method will connect this socket to a remote address.
    /// This method will fail if the socket is not connected.
    ///
    /// [`connect`]: method@Self::connect
    ///
    /// # Return
    ///
    /// On success, the number of bytes sent is returned, otherwise, the
    /// encountered error is returned.
    pub fn send<'a, 'b>(&'b self, buffer: &'a [u8]) -> SendFut<'a, 'b> {
        SendFut {
            socket: self,
            buffer,
        }
    }

    /// Sends data on the socket to the given address. On success, returns the
    /// number of bytes written.
    pub fn send_to<'a, 'b>(&'b self, buffer: &'a [u8], to: SocketAddr) -> SendToFut<'a, 'b> {
        SendToFut {
            socket: self,
            buffer,
            to,
        }
    }

    /// Connects the UDP socket setting the default destination for send() and
    /// limiting packets that are read via `recv` from the address specified in
    /// `addr`.
    pub fn connect(&self, addr: SocketAddr) -> io::Result<()> {
        trace!(%addr, "connecting");
        let guard = self.socket.read().unwrap();
        let (socket_tokio, _state) = guard.try_get_connected()?;

        let sock_ref = socket2::SockRef::from(&socket_tokio);
        sock_ref.connect(&socket2::SockAddr::from(addr))?;

        Ok(())
    }

    /// Validate the route used by a traversal submission, including a wildcard bind.
    pub fn check_physical_egress(
        &self,
        remote: SocketAddr,
        source: Option<std::net::IpAddr>,
    ) -> io::Result<()> {
        check_egress(
            self.local_addr()?,
            remote,
            source,
            self.pinned_interface_index(),
        )
    }

    /// Returns the local address of this socket.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        let guard = self.socket.read().unwrap();
        let (socket, _state) = guard.try_get_connected()?;

        socket.local_addr()
    }

    /// Closes the socket, and waits for the underlying `libc::close` call to be finished.
    pub async fn close(&self) {
        let socket = self.socket.write().unwrap().close();
        self.wake_all();
        if let Some((sock, _)) = socket {
            let std_sock = sock.into_std();
            let res = tokio::runtime::Handle::current()
                .spawn_blocking(move || {
                    // Calls libc::close, which can block
                    drop(std_sock);
                })
                .await;
            if let Err(err) = res {
                warn!("failed to close socket: {:?}", err);
            }
        }
    }

    /// Check if this socket is closed.
    pub fn is_closed(&self) -> bool {
        self.socket.read().unwrap().is_closed()
    }

    /// Handle potential read errors, updating internal state.
    ///
    /// Returns `Some(error)` if the error is fatal otherwise `None.
    fn handle_read_error(&self, error: io::Error) -> Option<io::Error> {
        match error.kind() {
            io::ErrorKind::NotConnected => {
                // This indicates the underlying socket is broken, and we should attempt to rebind it
                self.mark_broken();
                None
            }
            // A transient receive error leaves the socket healthy with the next datagram still queued,
            // so we drop the error poll again rather than surface a spurious failure.
            _ if is_transient_read_error(&error) => None,
            _ => Some(error),
        }
    }

    /// Handle potential write errors, updating internal state.
    ///
    /// Returns `Some(error)` if the error is fatal otherwise `None.
    fn handle_write_error(&self, error: io::Error) -> Option<io::Error> {
        match error.kind() {
            io::ErrorKind::BrokenPipe => {
                // This indicates the underlying socket is broken, and we should attempt to rebind it
                self.mark_broken();
                None
            }
            _ => Some(error),
        }
    }

    /// Try to get a read lock for the sockets, but don't block for trying to acquire it.
    fn poll_read_socket(
        &self,
        waker: &AtomicWaker,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<RwLockReadGuard<'_, SocketState>> {
        let guard = match self.socket.try_read() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(e)) => panic!("socket lock poisoned: {e}"),
            Err(TryLockError::WouldBlock) => {
                waker.register(cx.waker());

                match self.socket.try_read() {
                    Ok(guard) => {
                        // we're actually fine, no need to cause a spurious wakeup
                        waker.take();
                        guard
                    }
                    Err(TryLockError::Poisoned(e)) => panic!("socket lock poisoned: {e}"),
                    Err(TryLockError::WouldBlock) => {
                        // Ok fine, we registered our waker, the lock is really closed,
                        // we can return pending.
                        return Poll::Pending;
                    }
                }
            }
        };
        Poll::Ready(guard)
    }

    fn wake_all(&self) {
        self.recv_waker.wake();
        self.send_waker.wake();
    }

    /// Checks if the socket needs a rebind, and if so does it.
    ///
    /// Returns an error if the rebind is needed, but failed.
    fn maybe_rebind(&self) -> io::Result<()> {
        if !self.is_broken() {
            return Ok(());
        }

        let mut guard = self.socket.write().unwrap_or_else(|e| e.into_inner());

        // Re-check after acquiring the write lock — another caller may have
        // already completed the rebind while we were waiting.
        if !self.is_broken() {
            return Ok(());
        }

        guard.rebind()?;
        self.pinned_interface_index.store(
            guard.pinned_interface_index().unwrap_or(0),
            std::sync::atomic::Ordering::Release,
        );
        self.is_broken
            .store(false, std::sync::atomic::Ordering::Release);
        drop(guard);
        self.wake_all();
        Ok(())
    }

    /// Poll for writable
    pub fn poll_writable(&self, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Err(err) = self.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard = std::task::ready!(self.poll_read_socket(&self.send_waker, cx));
            let (socket, _state) = guard.try_get_connected()?;

            match socket.poll_send_ready(cx) {
                Poll::Pending => {
                    self.send_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => return Poll::Ready(Ok(())),
                Poll::Ready(Err(err)) => {
                    if let Some(err) = self.handle_write_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }

    /// Send a noq based `Transmit`.
    pub fn try_send_noq(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        loop {
            self.maybe_rebind()?;

            let guard = match self.socket.try_read() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(e)) => {
                    panic!("lock poisoned: {e:?}");
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "locked"));
                }
            };
            let (socket, state) = guard.try_get_connected()?;

            // TODO: `send` is deprecated, but `try_send` surfaces all I/O errors, which noq treats as fatal.
            #[allow(deprecated)]
            let res = submit(socket, state, transmit, false, self.pinned_interface_index());

            match res {
                Ok(()) => return Ok(()),
                Err(err) => match self.handle_write_error(err) {
                    Some(err) => return Err(err),
                    None => {
                        continue;
                    }
                },
            }
        }
    }

    /// poll send a noq based `Transmit`.
    pub fn poll_send_noq(&self, cx: &mut Context, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Err(err) = self.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard = n0_future::ready!(self.poll_read_socket(&self.send_waker, cx));
            let (socket, state) = guard.try_get_connected()?;

            match socket.poll_send_ready(cx) {
                Poll::Pending => {
                    self.send_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    // TODO: `send` is deprecated, but `try_send` surfaces all I/O errors, which noq treats as fatal.
                    #[allow(deprecated)]
                    let res = submit(socket, state, transmit, false, self.pinned_interface_index());
                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }

                        if let Some(err) = self.handle_write_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = self.handle_write_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }

    /// noq based `poll_recv`
    pub fn poll_recv_noq(
        &self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [noq_udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            if let Err(err) = self.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard = n0_future::ready!(self.poll_read_socket(&self.recv_waker, cx));
            let (socket, state) = guard.try_get_connected()?;

            match socket.poll_recv_ready(cx) {
                Poll::Pending => {
                    self.recv_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    // We are ready to read, continue
                }
                Poll::Ready(Err(err)) => match self.handle_read_error(err) {
                    Some(err) => return Poll::Ready(Err(err)),
                    None => {
                        continue;
                    }
                },
            }

            let res = socket.try_io(Interest::READABLE, || state.recv(socket.into(), bufs, meta));
            match res {
                Ok(count) => {
                    for meta in meta.iter().take(count) {
                        trace!(
                            src = %meta.addr,
                            len = meta.len,
                            count = meta.len.checked_div(meta.stride).unwrap_or(0),
                            dst = %meta.dst_ip.map(|x| x.to_string()).unwrap_or_default(),
                            "UDP recv"
                        );
                    }
                    return Poll::Ready(Ok(count));
                }
                Err(err) => {
                    // ignore spurious wakeups
                    if err.kind() == io::ErrorKind::WouldBlock {
                        continue;
                    }
                    match self.handle_read_error(err) {
                        Some(err) => return Poll::Ready(Err(err)),
                        None => {
                            continue;
                        }
                    }
                }
            }
        }
    }

    /// Creates a [`UdpSender`] sender.
    pub fn create_sender(self: Arc<Self>) -> UdpSender {
        UdpSender::new(self)
    }

    /// Whether transmitted datagrams might get fragmented by the IP layer
    ///
    /// Returns `false` on targets which employ e.g. the `IPV6_DONTFRAG` socket option.
    pub fn may_fragment(&self) -> bool {
        let guard = self.socket.read().unwrap();
        guard.may_fragment()
    }

    /// The maximum amount of segments which can be transmitted if a platform
    /// supports Generic Send Offload (GSO).
    ///
    /// This is 1 if the platform doesn't support GSO. Subject to change if errors are detected
    /// while using GSO.
    pub fn max_gso_segments(&self) -> NonZeroUsize {
        let guard = self.socket.read().unwrap();
        guard.max_gso_segments()
    }

    /// The number of segments to read when GRO is enabled. Used as a factor to
    /// compute the receive buffer size.
    ///
    /// Returns 1 if the platform doesn't support GRO.
    pub fn gro_segments(&self) -> NonZeroUsize {
        let guard = self.socket.read().unwrap();
        guard.gro_segments()
    }
}

/// `WSAENETRESET` (Winsock error 10052).
///
/// On a UDP socket Windows returns this from a recv when a previously sent datagram
/// could not be delivered because its TTL expired in transit, which the network
/// reports back as an ICMP Time Exceeded message. It describes the fate of that one
/// datagram, not the state of the socket: the socket stays usable and the error is
/// cleared once read, so the next recv proceeds normally. The Rust standard library
/// does not map this code to an [`io::ErrorKind`] (unlike `WSAECONNRESET`), so we match
/// it by its raw OS value.
#[cfg(windows)]
const WSAENETRESET: i32 = 10052;

/// Whether a read error is a transient condition that should be retried rather than
/// surfaced to the caller as a failure.
///
/// On Windows the stack reports the fate of a *previously sent* datagram against the
/// next recv on the same socket, so an ICMP reply surfaces as a recv error even though
/// the socket is healthy. `WSAECONNRESET` reports an ICMP Port Unreachable, meaning the
/// destination had no listener. `WSAENETRESET` reports an ICMP Time Exceeded, meaning a
/// datagram's TTL expired in transit. Both are transient for the same reason: each
/// describes a single datagram and is delivered exactly once, so reading it clears the
/// condition and the following recv returns real data.
///
/// We treat `ConnectionReset` as transient on every platform, not only Windows:
/// ECONNRESET is undefined in QUIC and can be injected by an attacker, so
/// it must never tear down the receive path.
#[allow(clippy::needless_bool)]
fn is_transient_read_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::ConnectionReset {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(WSAENETRESET) {
        return true;
    }
    false
}

/// Receive future
#[derive(Debug)]
pub struct RecvFut<'a, 'b> {
    socket: &'b UdpSocket,
    buffer: &'a mut [u8],
}

impl Future for RecvFut<'_, '_> {
    type Output = io::Result<usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let Self { socket, buffer } = &mut *self;

        loop {
            if let Err(err) = socket.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard = n0_future::ready!(socket.poll_read_socket(&socket.recv_waker, cx));
            let (inner_socket, _state) = guard.try_get_connected()?;

            match inner_socket.poll_recv_ready(cx) {
                Poll::Pending => {
                    self.socket.recv_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    let res = inner_socket.try_recv(buffer);
                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }
                        if let Some(err) = socket.handle_read_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = socket.handle_read_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }
}

/// Receive future
#[derive(Debug)]
pub struct RecvFromFut<'a, 'b> {
    socket: &'b UdpSocket,
    buffer: &'a mut [u8],
}

impl Future for RecvFromFut<'_, '_> {
    type Output = io::Result<(usize, SocketAddr)>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let Self { socket, buffer } = &mut *self;

        loop {
            if let Err(err) = socket.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard = n0_future::ready!(socket.poll_read_socket(&socket.recv_waker, cx));
            let (inner_socket, _state) = guard.try_get_connected()?;

            match inner_socket.poll_recv_ready(cx) {
                Poll::Pending => {
                    self.socket.recv_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    let res = inner_socket.try_recv_from(buffer);
                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }
                        if let Some(err) = socket.handle_read_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = socket.handle_read_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }
}

/// Send future
#[derive(Debug)]
pub struct SendFut<'a, 'b> {
    socket: &'b UdpSocket,
    buffer: &'a [u8],
}

impl Future for SendFut<'_, '_> {
    type Output = io::Result<usize>;

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        loop {
            if let Err(err) = self.socket.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard =
                n0_future::ready!(self.socket.poll_read_socket(&self.socket.send_waker, cx));
            let (socket, _state) = guard.try_get_connected()?;

            match socket.poll_send_ready(cx) {
                Poll::Pending => {
                    self.socket.send_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    check_egress(
                        socket.local_addr()?,
                        socket.peer_addr()?,
                        None,
                        self.socket.pinned_interface_index(),
                    )?;
                    let res = socket.try_send(self.buffer);
                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }
                        if let Some(err) = self.socket.handle_write_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = self.socket.handle_write_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }
}

/// Send future
#[derive(Debug)]
pub struct SendToFut<'a, 'b> {
    socket: &'b UdpSocket,
    buffer: &'a [u8],
    to: SocketAddr,
}

impl Future for SendToFut<'_, '_> {
    type Output = io::Result<usize>;

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        loop {
            if let Err(err) = self.socket.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard =
                n0_future::ready!(self.socket.poll_read_socket(&self.socket.send_waker, cx));
            let (socket, _state) = guard.try_get_connected()?;

            match socket.poll_send_ready(cx) {
                Poll::Pending => {
                    self.socket.send_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    check_egress(
                        socket.local_addr()?,
                        self.to,
                        None,
                        self.socket.pinned_interface_index(),
                    )?;
                    let res = socket.try_send_to(self.buffer, self.to);
                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }

                        if let Some(err) = self.socket.handle_write_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = self.socket.handle_write_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }
}

#[derive(derive_more::Debug)]
enum SocketState {
    Connected {
        socket: tokio::net::UdpSocket,
        state: noq_udp::UdpSocketState,
        /// The addr we are binding to.
        addr: SocketAddr,
        /// The hook to rerun when rebinding, if any.
        #[debug(skip)]
        configure: Option<Configurator>,
        buffer_size: Option<usize>,
        pinned_interface: Option<(u32, Option<String>)>,
    },
    Closed {
        /// The addr to rebind to when recovering.
        addr: SocketAddr,
        /// The hook to rerun when rebinding, if any.
        #[debug(skip)]
        configure: Option<Configurator>,
        buffer_size: Option<usize>,
        pinned_interface: Option<(u32, Option<String>)>,
        last_max_gso_segments: NonZeroUsize,
        last_gro_segments: NonZeroUsize,
        last_may_fragment: bool,
    },
}

impl SocketState {
    fn try_get_connected(&self) -> io::Result<(&tokio::net::UdpSocket, &noq_udp::UdpSocketState)> {
        match self {
            Self::Connected {
                socket,
                state,
                addr: _,
                configure: _,
                buffer_size: _,
                pinned_interface: _,
            } => Ok((socket, state)),
            Self::Closed { .. } => {
                warn!("socket closed");
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "socket closed"))
            }
        }
    }

    fn pinned_interface_index(&self) -> Option<u32> {
        let pinned = match self {
            Self::Connected {
                pinned_interface, ..
            }
            | Self::Closed {
                pinned_interface, ..
            } => pinned_interface,
        };
        pinned.as_ref().and_then(|(idx, _)| (*idx != 0).then_some(*idx))
    }

    fn bind(
        addr: SocketAddr,
        configure: Option<Configurator>,
        buffer_size: Option<usize>,
        mut pinned_interface: Option<(u32, Option<String>)>,
    ) -> io::Result<Self> {
        if let Some((idx, ref name)) = pinned_interface {
            egress::ensure_pinned_interface_allowed(idx, name.as_deref())?;
        }

        let network = IpFamily::from(addr.ip());
        let socket = socket2::Socket::new(
            network.into(),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;

        let requested_buf = buffer_size.unwrap_or(SOCKET_BUFFER_SIZE);
        if let Err(err) = socket.set_recv_buffer_size(requested_buf) {
            debug!(
                "failed to set recv_buffer_size to {}: {:?}",
                requested_buf, err
            );
        }
        if let Err(err) = socket.set_send_buffer_size(requested_buf) {
            debug!(
                "failed to set send_buffer_size to {}: {:?}",
                requested_buf, err
            );
        }
        if network == IpFamily::V6 {
            // Avoid dualstack
            socket.set_only_v6(true)?;
        }
        #[cfg(target_vendor = "apple")]
        if let Err(err) = set_recv_anyif(&socket) {
            debug!("failed to set SO_RECV_ANYIF: {:?}", err);
        }

        if let Some((idx, name)) = &mut pinned_interface {
            let resolved =
                egress::apply_pinned_interface(&socket, network, *idx, name.as_deref())?;
            *idx = resolved.get();
        }

        // Let the caller configure the socket before it is bound. An error here
        // fails the bind: a socket that silently missed its configuration would
        // send traffic where the caller did not want it.
        if let Some(configure) = &configure {
            configure(SocketRef(&socket), network)?;
        }

        // Binding must happen before calling noq, otherwise `local_addr`
        // is not yet available on all OSes.
        socket.bind(&addr.into())?;

        // Ensure nonblocking
        socket.set_nonblocking(true)?;

        let socket: std::net::UdpSocket = socket.into();

        // Convert into tokio UdpSocket
        let socket = tokio::net::UdpSocket::from_std(socket)?;
        let socket_ref = noq_udp::UdpSockRef::from(&socket);
        let socket_state = noq_udp::UdpSocketState::new(socket_ref)?;

        let local_addr = socket.local_addr()?;
        if addr.port() != 0 && local_addr.port() != addr.port() {
            return Err(io::Error::other(format!(
                "wrong port bound: {:?}: wanted: {} got {}",
                network,
                addr.port(),
                local_addr.port(),
            )));
        }

        Ok(Self::Connected {
            socket,
            state: socket_state,
            addr: local_addr,
            configure,
            buffer_size,
            pinned_interface,
        })
    }

    fn rebind(&mut self) -> io::Result<()> {
        let (addr, configure, buffer_size, pinned_interface) = match self {
            Self::Connected {
                addr,
                configure,
                buffer_size,
                pinned_interface,
                ..
            }
            | Self::Closed {
                addr,
                configure,
                buffer_size,
                pinned_interface,
                ..
            } => (*addr, configure.clone(), *buffer_size, pinned_interface.clone()),
        };
        debug!("rebinding {}", addr);

        // Transition to Closed first to drop the old socket.
        // This is needed so the port is released before we try to bind again.
        if let Self::Connected { state, .. } = self {
            *self = SocketState::Closed {
                addr,
                configure: configure.clone(),
                buffer_size,
                pinned_interface: pinned_interface.clone(),
                last_max_gso_segments: state.max_gso_segments(),
                last_gro_segments: state.gro_segments(),
                last_may_fragment: state.may_fragment(),
            };
        }

        match Self::bind(addr, configure, buffer_size, pinned_interface) {
            Ok(new_state) => {
                *self = new_state;
                Ok(())
            }
            Err(err) => {
                // Stay in Closed state but allow future rebind attempts
                debug!("rebind failed, will retry on next attempt: {}", err);
                Err(err)
            }
        }
    }

    fn is_closed(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }

    fn close(&mut self) -> Option<(tokio::net::UdpSocket, noq_udp::UdpSocketState)> {
        match self {
            Self::Connected {
                state,
                addr,
                configure,
                buffer_size,
                pinned_interface,
                ..
            } => {
                let s = SocketState::Closed {
                    addr: *addr,
                    configure: configure.clone(),
                    buffer_size: *buffer_size,
                    pinned_interface: pinned_interface.clone(),
                    last_max_gso_segments: state.max_gso_segments(),
                    last_gro_segments: state.gro_segments(),
                    last_may_fragment: state.may_fragment(),
                };
                let Self::Connected { socket, state, .. } = std::mem::replace(self, s) else {
                    unreachable!("just checked");
                };
                Some((socket, state))
            }
            Self::Closed { .. } => None,
        }
    }

    fn may_fragment(&self) -> bool {
        match self {
            Self::Connected { state, .. } => state.may_fragment(),
            Self::Closed {
                last_may_fragment, ..
            } => *last_may_fragment,
        }
    }

    fn max_gso_segments(&self) -> NonZeroUsize {
        match self {
            Self::Connected { state, .. } => state.max_gso_segments(),
            Self::Closed {
                last_max_gso_segments,
                ..
            } => *last_max_gso_segments,
        }
    }

    fn gro_segments(&self) -> NonZeroUsize {
        match self {
            Self::Connected { state, .. } => state.gro_segments(),
            Self::Closed {
                last_gro_segments, ..
            } => *last_gro_segments,
        }
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        if let Some((socket, _)) = self.socket.write().unwrap().close()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            // No wakeup after dropping write lock here, since we're getting dropped.
            // this will be empty if `close` was called before
            let std_sock = socket.into_std();
            handle.spawn_blocking(move || {
                // Calls libc::close, which can block
                drop(std_sock);
            });
        }
    }
}

/// A reusable sender for a UDP socket.
pub struct UdpSender {
    socket: Arc<UdpSocket>,
    route: RouteQuery,
    #[cfg(test)]
    fail_receive_after_ready: bool,
}

impl Clone for UdpSender {
    fn clone(&self) -> Self {
        self.socket.clone().create_sender()
    }
}

impl std::fmt::Debug for UdpSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UdpSender")
    }
}

impl UdpSender {
    fn new(socket: Arc<UdpSocket>) -> Self {
        Self {
            socket,
            route: RouteQuery::default(),
            #[cfg(test)]
            fail_receive_after_ready: false,
        }
    }

    /// The maximum number of segments that can be sent in a single [`noq_udp::Transmit`].
    ///
    /// Reads the underlying socket's current value, see [`UdpSocket::max_gso_segments`]. It can
    /// drop after the sender is created, e.g. to 1 when the kernel refuses a segmented send.
    pub fn max_transmit_segments(&self) -> NonZeroUsize {
        self.socket.max_gso_segments()
    }

    /// Async sending
    pub fn send<'a, 'b>(&self, transmit: &'a noq_udp::Transmit<'b>) -> SendFutNoq<'a, 'b> {
        SendFutNoq {
            socket: self.socket.clone(),
            transmit,
        }
    }

    /// Poll send
    pub fn poll_send(
        self: Pin<&mut Self>,
        transmit: &noq_udp::Transmit,
        cx: &mut Context,
    ) -> Poll<io::Result<()>> {
        self.poll_send_inner(transmit, cx, false)
    }

    /// Poll a datagram submission and report errors from the underlying socket.
    pub fn poll_send_confirmed(
        self: Pin<&mut Self>,
        transmit: &noq_udp::Transmit,
        cx: &mut Context,
    ) -> Poll<io::Result<()>> {
        self.poll_send_inner(transmit, cx, true)
    }

    fn poll_send_inner(
        self: Pin<&mut Self>,
        transmit: &noq_udp::Transmit,
        cx: &mut Context,
        confirm_submission: bool,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            this.socket.maybe_rebind()?;
            let guard =
                n0_future::ready!(this.socket.poll_read_socket(&this.socket.send_waker, cx));
            let (socket, state) = guard.try_get_connected()?;
            let ready = socket.poll_send_ready(cx);
            if ready.is_pending() {
                this.socket.send_waker.register(cx.waker());
            }
            #[cfg(test)]
            if ready.is_ready() && std::mem::take(&mut this.fail_receive_after_ready) {
                let _ = this
                    .socket
                    .handle_read_error(io::ErrorKind::NotConnected.into());
            }
            // Receive may have invalidated this generation after maybe_rebind.
            // Always drop the reader before attempting repair at loop entry.
            if this.socket.is_broken() {
                continue;
            }
            if let Err(error) = std::task::ready!(ready) {
                if let Some(error) = this.socket.handle_write_error(error) {
                    return Poll::Ready(Err(error));
                }
                continue;
            }
            let result = submit_with_route(
                socket,
                state,
                transmit,
                confirm_submission,
                &mut this.route,
                this.socket.pinned_interface_index(),
            );

            match result {
                // We thought the socket was writable, but it wasn't, then retry so that either another
                // `writable().await` call determines that the socket is indeed not writable and
                // registers us for a wakeup, or the send succeeds if this really was just a
                // transient failure.
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                // In all other cases, either propagate the error or we're Ok
                _ => return Poll::Ready(result),
            }
        }
    }

    /// Best effort sending
    // TODO: `send` is deprecated, but `try_send` surfaces all I/O errors, which noq treats as fatal.
    #[allow(deprecated)]
    pub fn try_send(&self, transmit: &noq_udp::Transmit) -> io::Result<()> {
        self.socket.maybe_rebind()?;

        match self.socket.socket.try_read() {
            Ok(guard) => {
                let (socket, state) = guard.try_get_connected()?;
                submit(
                    socket,
                    state,
                    transmit,
                    false,
                    self.socket.pinned_interface_index(),
                )
            }
            Err(TryLockError::Poisoned(e)) => panic!("socket lock poisoned: {e}"),
            Err(TryLockError::WouldBlock) => {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "locked"))
            }
        }
    }
}

/// Send future noq
#[derive(Debug)]
pub struct SendFutNoq<'a, 'b> {
    socket: Arc<UdpSocket>,
    transmit: &'a noq_udp::Transmit<'b>,
}

impl Future for SendFutNoq<'_, '_> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        loop {
            if let Err(err) = self.socket.maybe_rebind() {
                return Poll::Ready(Err(err));
            }

            let guard =
                n0_future::ready!(self.socket.poll_read_socket(&self.socket.send_waker, cx));
            let (socket, state) = guard.try_get_connected()?;

            match socket.poll_send_ready(cx) {
                Poll::Pending => {
                    self.socket.send_waker.register(cx.waker());
                    return Poll::Pending;
                }
                Poll::Ready(Ok(())) => {
                    // TODO: `send` is deprecated, but `try_send` surfaces all I/O errors, which noq treats as fatal.
                    #[allow(deprecated)]
                    let res = submit(
                        socket,
                        state,
                        self.transmit,
                        false,
                        self.socket.pinned_interface_index(),
                    );

                    if let Err(err) = res {
                        if err.kind() == io::ErrorKind::WouldBlock {
                            continue;
                        }
                        if let Some(err) = self.socket.handle_write_error(err) {
                            return Poll::Ready(Err(err));
                        }
                        continue;
                    }
                    return Poll::Ready(res);
                }
                Poll::Ready(Err(err)) => {
                    if let Some(err) = self.socket.handle_write_error(err) {
                        return Poll::Ready(Err(err));
                    }
                    continue;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_vendor = "apple")]
    use std::net::Ipv6Addr;
    use std::{
        net::Ipv4Addr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use testresult::TestResult;

    use super::*;

    #[test]
    fn route_verdict_cache_hits_within_ttl_and_expires_at_boundary() {
        use std::{
            net::IpAddr,
            time::{Duration, Instant},
        };

        let mut cache = RouteVerdictCache::default();
        let t0 = Instant::now();
        let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4000));
        let other_local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4001));
        let allowed_dst = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
        let denied_dst = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20));
        let source = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));

        cache.insert(t0, 1, local, allowed_dst, None, true);
        cache.insert(t0, 1, local, denied_dst, source, false);

        // Hits immediately and right before TTL expiry for both allow and deny verdicts.
        assert_eq!(cache.lookup(t0, 1, local, allowed_dst, None), Some(true));
        assert_eq!(cache.lookup(t0, 1, local, denied_dst, source), Some(false));
        let just_before = t0 + ROUTE_VERDICT_CACHE_TTL - Duration::from_millis(1);
        assert_eq!(
            cache.lookup(just_before, 1, local, allowed_dst, None),
            Some(true)
        );
        assert_eq!(
            cache.lookup(just_before, 1, local, denied_dst, source),
            Some(false)
        );

        // Key components (local, source) must not collide.
        assert_eq!(cache.lookup(t0, 1, other_local, allowed_dst, None), None);
        assert_eq!(cache.lookup(t0, 1, local, allowed_dst, source), None);
        assert_eq!(cache.lookup(t0, 1, local, denied_dst, None), None);

        // Hits must not extend TTL: exact TTL boundary and after TTL must miss.
        let at_expiry = t0 + ROUTE_VERDICT_CACHE_TTL;
        assert_eq!(cache.lookup(at_expiry, 1, local, allowed_dst, None), None);
        assert_eq!(
            cache.lookup(
                at_expiry + Duration::from_secs(1),
                1,
                local,
                denied_dst,
                source,
            ),
            None
        );

        // Re-inserting an existing key updates both verdict and timestamp in place.
        let t1 = at_expiry + Duration::from_secs(2);
        cache.insert(t1, 1, local, allowed_dst, None, true);
        cache.insert(
            t1 + Duration::from_millis(500),
            1,
            local,
            allowed_dst,
            None,
            false,
        );
        assert_eq!(
            cache.lookup(
                t1 + Duration::from_millis(600),
                1,
                local,
                allowed_dst,
                None,
            ),
            Some(false)
        );
    }

    #[test]
    fn route_verdict_cache_invalidates_immediately_on_epoch_change() {
        use std::{
            net::IpAddr,
            time::{Duration, Instant},
        };

        let mut cache = RouteVerdictCache::default();
        let t0 = Instant::now();
        let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 5000));
        let peer_a = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
        let peer_b = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 2));

        for i in 1u8..=8 {
            let dst = IpAddr::V4(Ipv4Addr::new(203, 0, 113, i));
            cache.insert(t0, 7, local, dst, None, i % 2 == 1);
        }
        assert_eq!(cache.lookup(t0, 7, local, peer_a, None), Some(true));
        assert_eq!(cache.lookup(t0, 7, local, peer_b, None), Some(false));

        // Any change in exclusion epoch invalidates all prior verdicts immediately.
        assert_eq!(cache.lookup(t0, 8, local, peer_a, None), None);
        assert_eq!(cache.lookup(t0, 8, local, peer_b, None), None);

        // Fresh verdicts under the new epoch reclaim stale slots and serve immediately.
        let t1 = t0 + Duration::from_millis(10);
        cache.insert(t1, 8, local, peer_a, None, false);
        assert_eq!(cache.lookup(t1, 8, local, peer_a, None), Some(false));
        assert_eq!(cache.lookup(t1, 8, local, peer_b, None), None);
    }

    #[test]
    fn route_verdict_cache_avoids_multi_destination_thrashing_and_evicts_lru_past_capacity() {
        use std::{
            net::IpAddr,
            time::{Duration, Instant},
        };

        let mut cache = RouteVerdictCache::default();
        let t0 = Instant::now();
        let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 6000));
        let lan_peer = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let relay = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));

        // Alternating sends between LAN peer and relay stay hot without thrashing.
        cache.insert(t0, 3, local, lan_peer, None, true);
        cache.insert(t0, 3, local, relay, None, true);
        for _ in 0..16 {
            assert_eq!(cache.lookup(t0, 3, local, lan_peer, None), Some(true));
            assert_eq!(cache.lookup(t0, 3, local, relay, None), Some(true));
        }

        // Fill all 8 slots with distinct destinations.
        let mut cache = RouteVerdictCache::default();
        let dsts: Vec<IpAddr> = (0u8..10)
            .map(|i| IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10 + i)))
            .collect();
        for (i, &dst) in dsts[..8].iter().enumerate() {
            cache.insert(t0, 3, local, dst, None, i % 2 == 0);
        }
        for (i, &dst) in dsts[..8].iter().enumerate() {
            assert_eq!(cache.lookup(t0, 3, local, dst, None), Some(i % 2 == 0));
        }
        // Order from MRU to LRU is now [7, 6, 5, 4, 3, 2, 1, 0]; promote 0 to MRU so 1 becomes LRU.
        assert_eq!(cache.lookup(t0, 3, local, dsts[0], None), Some(true));

        // Inserting a 9th distinct destination evicts LRU (dsts[1]) and preserves promoted dsts[0].
        cache.insert(t0, 3, local, dsts[8], None, true);
        assert_eq!(cache.lookup(t0, 3, local, dsts[8], None), Some(true));
        assert_eq!(cache.lookup(t0, 3, local, dsts[0], None), Some(true));
        assert_eq!(cache.lookup(t0, 3, local, dsts[1], None), None);
        for (i, &dst) in dsts[2..8].iter().enumerate() {
            assert_eq!(
                cache.lookup(t0, 3, local, dst, None),
                Some((i + 2) % 2 == 0)
            );
        }

        // Expired slots are reclaimed before evicting any fresh entry even if recently touched.
        let mut cache = RouteVerdictCache::default();
        cache.insert(t0, 3, local, dsts[0], None, true);
        let t1 = t0 + Duration::from_secs(1);
        for &dst in &dsts[1..8] {
            cache.insert(t1, 3, local, dst, None, true);
        }
        // Promote dsts[0] to MRU while still fresh.
        assert_eq!(
            cache.lookup(t1 + Duration::from_millis(500), 3, local, dsts[0], None),
            Some(true)
        );
        // At t0 + TTL, dsts[0] is expired while dsts[1..8] remain fresh.
        let t2 = t0 + ROUTE_VERDICT_CACHE_TTL;
        cache.insert(t2, 3, local, dsts[9], None, false);
        assert_eq!(cache.lookup(t2, 3, local, dsts[9], None), Some(false));
        assert_eq!(cache.lookup(t2, 3, local, dsts[0], None), None);
        for &dst in &dsts[1..8] {
            assert_eq!(cache.lookup(t2, 3, local, dst, None), Some(true));
        }
    }

    #[test]
    fn egress_rechecks_mapped_destinations_and_explicit_sources() {
        use crate::address_scope::{
            VirtualNetworkExclusionSpec, register_virtual_network_exclusion,
        };
        let blocked = Ipv4Addr::new(192, 0, 2, 183);
        let source = Ipv4Addr::new(192, 0, 2, 184);
        let guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            ipv4_cidrs: vec![(blocked, 32)],
            ..Default::default()
        });
        let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 3333));
        let mapped = SocketAddr::from((blocked.to_ipv6_mapped(), 3478));
        assert_eq!(
            check_egress(local, mapped, None, None).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        guard.update(VirtualNetworkExclusionSpec {
            ipv4_cidrs: vec![(source, 32)],
            ..Default::default()
        });
        assert_eq!(
            check_egress(local, mapped, Some(source.into()), None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn pinned_interface_bind_and_egress_fail_closed_on_exclusions() {
        use crate::address_scope::{
            VirtualNetworkExclusionSpec, register_virtual_network_exclusion,
        };

        let blocked_ip = Ipv4Addr::new(192, 0, 2, 201);
        let allowed_ip = Ipv4Addr::new(192, 0, 2, 202);
        let excluded_idx = 4_000_000_111u32;
        let other_idx = 4_000_000_112u32;

        // Reserved MioCube virtual interface name must be denied even with no exclusion guard
        // and even when interface_index is 0.
        let opts = BindOptions::new().bind_interface(999, Some("miocube0".to_string()));
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("reserved miocube interface must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let opts = BindOptions::new().bind_interface(0, Some("miocube0".to_string()));
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("reserved miocube interface with zero index must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Zero interface index without a resolvable OS interface must never bind or store Some(0).
        let opts = BindOptions::new().bind_interface(0, None);
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("zero interface index without name must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let opts = BindOptions::new().bind_interface(
            0,
            Some("nonexistent-miocube-test-iface-999".to_string()),
        );
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("zero interface index with unknown name must fail");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ),
            "unexpected error kind: {:?}",
            err.kind()
        );

        // Driver description matching MioCube Wintun must be excluded even with generic name/alias.
        assert!(egress::is_excluded_interface(
            0,
            Some("ethernet_1"),
            Some("Ethernet 2"),
            Some("MioCube Wintun Tunnel"),
        ));

        let guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            interface_names: vec!["custom-excluded-tun".to_string()],
            interface_indices: vec![excluded_idx],
            ipv4_cidrs: vec![(blocked_ip, 32)],
            ..Default::default()
        });

        let opts = BindOptions::new().bind_interface(excluded_idx, Some("eth99".to_string()));
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("registered excluded interface index must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let opts =
            BindOptions::new().bind_interface(other_idx, Some("CUSTOM-EXCLUDED-TUN".to_string()));
        let err = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)
            .expect_err("registered excluded interface name must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Excluded dst/source IP return Excluded from verdict API and None from legacy wrapper.
        assert_eq!(
            resolve_udp_egress_verdict(SocketAddr::from((blocked_ip, 4000)), None),
            UdpEgressVerdict::Excluded
        );
        assert_eq!(
            resolve_udp_egress_verdict(
                SocketAddr::from((allowed_ip, 4000)),
                Some(blocked_ip.into()),
            ),
            UdpEgressVerdict::Excluded
        );
        assert_eq!(
            resolve_udp_egress(SocketAddr::from((blocked_ip, 4000)), None),
            None
        );
        assert_eq!(
            resolve_udp_egress(
                SocketAddr::from((allowed_ip, 4000)),
                Some(blocked_ip.into()),
            ),
            None
        );
        assert_eq!(egress_udp_payload_cap_for_interface(0, false), None);
        assert_eq!(
            egress_udp_payload_cap_for_interface(excluded_idx, false),
            None
        );

        // Pinned route check rejects zero index, excluded dst/source/interface, and updates when epoch advances.
        let mut query = RouteQuery::default();
        let local = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4000));
        let allowed_dst = SocketAddr::from((allowed_ip, 4000));
        let blocked_dst = SocketAddr::from((blocked_ip, 4000));
        assert_eq!(
            egress::check_pinned_interface_allowed(&mut query, 0, local, allowed_dst, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            egress::check_pinned_interface_allowed(&mut query, other_idx, local, blocked_dst, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            egress::check_pinned_interface_allowed(
                &mut query,
                other_idx,
                local,
                allowed_dst,
                Some(blocked_ip.into()),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            egress::check_pinned_interface_allowed(
                &mut query,
                excluded_idx,
                local,
                allowed_dst,
                None
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(
            egress::check_pinned_interface_allowed(&mut query, other_idx, local, allowed_dst, None)
                .is_ok()
        );

        // Adding `other_idx` to exclusions must immediately invalidate the cached pinned verdict.
        guard.update(VirtualNetworkExclusionSpec {
            interface_indices: vec![other_idx],
            ..Default::default()
        });
        assert_eq!(
            egress::check_pinned_interface_allowed(&mut query, other_idx, local, allowed_dst, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[tokio::test]
    async fn test_reconnect() -> TestResult {
        let (s_b, mut r_b) = tokio::sync::mpsc::channel(16);
        let handle_a = tokio::task::spawn(async move {
            let socket = UdpSocket::bind_local(IpFamily::V4, 0)?;
            let addr = socket.local_addr()?;
            s_b.send(addr).await?;
            println!("socket bound to {addr:?}");

            let mut buffer = [0u8; 16];
            for i in 0..100 {
                println!("-- tick {i}");
                let read = socket.recv_from(&mut buffer).await;
                match read {
                    Ok((count, addr)) => {
                        println!("got {:?}", &buffer[..count]);
                        println!("sending {:?} to {:?}", &buffer[..count], addr);
                        socket.send_to(&buffer[..count], addr).await?;
                    }
                    Err(err) => {
                        eprintln!("error reading: {err:?}");
                    }
                }
            }
            socket.close().await;
            Ok::<_, testresult::TestError>(())
        });

        let socket = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let first_addr = socket.local_addr()?;
        println!("socket2 bound to {:?}", socket.local_addr()?);
        let addr = r_b.recv().await.unwrap();

        let mut buffer = [0u8; 16];
        for i in 0u8..100 {
            println!("round one - {i}");
            socket.send_to(&[i][..], addr).await?;
            let (count, from) = socket.recv_from(&mut buffer).await?;
            assert_eq!(addr, from);
            assert_eq!(count, 1);
            assert_eq!(buffer[0], i);

            // check for errors
            assert!(!socket.is_broken());

            // rebind
            socket.rebind()?;

            // check that the socket has the same address as before
            assert_eq!(socket.local_addr()?, first_addr);
        }

        handle_a.await.ok();

        Ok(())
    }

    #[tokio::test]
    async fn test_configure_socket_runs_on_every_bind() -> TestResult {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let opts = BindOptions::new().configure_socket(move |socket, family| {
            assert_eq!(family, IpFamily::V4);
            // The hook gets a real socket, before it is bound.
            socket2::SockRef::from(&socket).set_reuse_address(true)?;
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let socket = UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts)?;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "hook did not run on bind");

        socket.rebind()?;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "hook did not run again on rebind"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_configure_socket_error_fails_the_bind() -> TestResult {
        let opts =
            BindOptions::new().configure_socket(|_socket, _family| Err(io::Error::other("nope")));

        assert!(
            UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), opts).is_err(),
            "a failing hook must fail the bind"
        );

        Ok(())
    }

    #[cfg(target_vendor = "apple")]
    #[tokio::test]
    async fn test_bind_sets_recv_anyif() -> TestResult {
        use std::os::fd::AsRawFd;

        // The hook runs after netwatch's own options, so it sees what bind set.
        let opts = BindOptions::new().configure_socket(|socket, _family| {
            let mut value: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `value` and `len` are valid for writes of the sizes given.
            let rc = unsafe {
                libc::getsockopt(
                    socket.as_fd().as_raw_fd(),
                    libc::SOL_SOCKET,
                    0x1104,
                    (&mut value as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            assert_eq!(value, 1, "SO_RECV_ANYIF not set");
            Ok(())
        });
        UdpSocket::bind_with(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)), opts.clone())?;
        UdpSocket::bind_with(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), opts)?;

        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn route_query_reuses_channel_but_requests_each_tuple() -> TestResult {
        use std::os::fd::AsRawFd;
        let mut query = RouteQuery::default();
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 1234));
        udp_route(&mut query, local, local, None)?;
        let fd = query.socket.as_ref().unwrap().as_raw_fd();
        udp_route(
            &mut query,
            local,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5678)),
            None,
        )?;
        assert_eq!(query.sequence, 2);
        assert_eq!(query.socket.unwrap().as_raw_fd(), fd);
        Ok(())
    }

    #[tokio::test]
    async fn sender_recovers_from_receive_failure() -> TestResult {
        let socket = Arc::new(UdpSocket::bind_local(IpFamily::V4, 0)?);
        let peer = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let mut sender = socket.clone().create_sender();
        let tx = Transmit {
            destination: peer.local_addr()?,
            contents: b"ok",
            src_ip: None,
            segment_size: None,
            ecn: None,
        };
        sender.fail_receive_after_ready = true;
        std::future::poll_fn(|cx| Pin::new(&mut sender).poll_send_confirmed(&tx, cx)).await?;
        assert!(!sender.fail_receive_after_ready);
        assert!(!socket.is_broken());
        assert_eq!(peer.recv_from(&mut [0; 2]).await?.0, 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_udp_mark_broken() -> TestResult {
        let socket_a = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let addr_a = socket_a.local_addr()?;
        println!("socket bound to {addr_a:?}");

        let socket_b = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let addr_b = socket_b.local_addr()?;
        println!("socket bound to {addr_b:?}");

        let handle = tokio::task::spawn(async move {
            let mut buffer = [0u8; 16];
            for _ in 0..2 {
                match socket_b.recv_from(&mut buffer).await {
                    Ok((count, addr)) => {
                        println!("got {:?} from {:?}", &buffer[..count], addr);
                    }
                    Err(err) => {
                        eprintln!("error recv: {err:?}");
                    }
                }
            }
        });
        socket_a.send_to(&[0][..], addr_b).await?;
        socket_a.mark_broken();
        assert!(socket_a.is_broken());
        socket_a.send_to(&[0][..], addr_b).await?;
        assert!(!socket_a.is_broken());

        handle.await?;
        Ok(())
    }

    /// Regression test for the Windows behavior handled by [`is_transient_read_error`].
    ///
    /// A recv call must survive an ICMP error caused by an earlier send on the same socket.
    ///
    /// On Windows, sending a UDP datagram to a port with no listener draws an ICMP
    /// port-unreachable, and the OS reports it against the *next* recv on that socket as
    /// WSAECONNRESET. Before the fix our recv loop surfaced that error, so a perfectly
    /// good datagram waiting behind it was lost and the recv failed. After the fix the
    /// error is ignored and the real datagram is delivered.
    ///
    /// This only exercises the bug on Windows. Other platforms do not deliver the ICMP
    /// error to an unconnected recv, so the recv just returns the datagram and the test
    /// passes whether or not the fix is present.
    #[tokio::test]
    async fn test_recv_survives_icmp_unreachable_from_prior_send() -> TestResult {
        use std::time::Duration;

        // The socket under test, plus a legitimate peer to deliver a real datagram.
        let receiver = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let receiver_addr = receiver.local_addr()?;
        let sender = UdpSocket::bind_local(IpFamily::V4, 0)?;
        let sender_addr = sender.local_addr()?;

        // A definitely-closed port: bind a socket, take its address, then close it.
        let closed_addr = {
            let tmp = UdpSocket::bind_local(IpFamily::V4, 0)?;
            let addr = tmp.local_addr()?;
            tmp.close().await;
            addr
        };

        // The receiver pokes the closed port. On Windows the ICMP port-unreachable that
        // comes back arms WSAECONNRESET against the receiver's next recv.
        receiver.send_to(b"void", closed_addr).await?;

        // Give the ICMP reply time to arrive, so the error is pending before the real
        // datagram and the recv.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The peer sends a real datagram that the receiver must deliver.
        sender.send_to(b"hello", receiver_addr).await?;

        // Before the fix this recv returns WSAECONNRESET on Windows instead of "hello".
        let mut buf = [0u8; 16];
        let (n, from) = tokio::time::timeout(Duration::from_secs(5), receiver.recv_from(&mut buf))
            .await
            .expect("recv must not hang")?;

        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from, sender_addr);

        Ok(())
    }
}

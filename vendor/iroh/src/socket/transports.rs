use std::{
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6},
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use iroh_base::{CustomAddr, EndpointId, RelayUrl, TransportAddr};
use iroh_relay::RelayMap;
use n0_watcher::Watcher;
use relay::{RelayNetworkChangeSender, RelaySender};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{debug, error, instrument, trace, warn};

use super::{Socket, mapped_addrs::MultipathMappedAddr};
use crate::{
    endpoint::RelayStatus,
    metrics::EndpointMetrics,
    net_report::Report,
    socket::mapped_addrs::{AddrMap, CustomMappedAddr},
};

pub(crate) mod custom;
#[cfg(not(wasm_browser))]
mod ip;
#[path = "transports_miocube.rs"]
mod miocube_ext;
mod relay;
#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
pub use self::relay::verify_relay_send_route_does_not_substitute_other_active_relay;
#[cfg(not(wasm_browser))]
pub(crate) use miocube_ext::{ExactRelayBootstrap, QadSubmission};
pub(crate) use miocube_ext::{PathBinding, RelayBootstrap};

use custom::{CustomEndpoint, CustomSender, CustomTransport};

#[cfg(not(wasm_browser))]
pub(crate) use self::ip::Config as IpConfig;
#[cfg(not(wasm_browser))]
use self::ip::{IpNetworkChangeSender, IpTransports, IpTransportsSender};
#[cfg(not(wasm_browser))]
pub use self::ip::{LocalSocketBinding, LocalSocketId};
#[cfg(not(wasm_browser))]
pub(crate) use self::ip::{PoolSocket, SocketPool};
pub(crate) use self::relay::{
    HomeRelayWatch, RelayActorConfig, RelayConnectionFailure, RelayConnectionState, RelayTransport,
};

/// How many times all transports may error on `poll_recv` before we give up.
///
/// Once all transports errored for this many times in a row, we give up and forward
/// the error to noq, which will kill the endpoint driver then.
const MAX_CONSECUTIVE_RECV_ERRORS: usize = 8;

/// Manages the different underlying data transports that the socket can support.
#[derive(Debug)]
pub(crate) struct Transports {
    #[cfg(not(wasm_browser))]
    ip: IpTransports,
    relay: Vec<RelayTransport>,
    custom: Vec<Box<dyn CustomEndpoint>>,

    next_recv_lane: usize,
    /// Cache for per-packet recv info, to speed up access
    recv_infos: [RecvInfo; noq_udp::BATCH_SIZE],
    consecutive_total_recv_failures: usize,
}

/// Combined watcher type for all ip transports
type IpTransportsWatcher = n0_watcher::Join<SocketAddr, n0_watcher::Direct<SocketAddr>>;
/// Combined watcher type for all custom transports
type CustomTransportsWatcher =
    n0_watcher::Join<Vec<CustomAddr>, n0_watcher::Direct<Vec<CustomAddr>>>;
/// Combined watcher type for all relay transports
type RelayTransportsWatcher = n0_watcher::Join<
    Option<(RelayUrl, EndpointId)>,
    n0_watcher::Map<n0_watcher::Direct<Option<RelayStatus>>, Option<(RelayUrl, EndpointId)>>,
>;

pub(super) type HomeRelayWatcher = n0_watcher::Map<
    n0_watcher::Join<Option<RelayStatus>, n0_watcher::Direct<Option<RelayStatus>>>,
    Vec<RelayStatus>,
>;

#[cfg(not(wasm_browser))]
/// Combined watcher type for all transports, custom, relay and ip
pub(crate) type LocalAddrsWatch = n0_watcher::Map<
    n0_watcher::Tuple<
        n0_watcher::Tuple<IpTransportsWatcher, CustomTransportsWatcher>,
        RelayTransportsWatcher,
    >,
    Vec<Addr>,
>;

/// Type for watching relay and custom transports only, no ip
#[cfg(wasm_browser)]
pub(crate) type LocalAddrsWatch =
    n0_watcher::Map<n0_watcher::Tuple<CustomTransportsWatcher, RelayTransportsWatcher>, Vec<Addr>>;

/// Available transport configurations.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub(crate) enum TransportConfig {
    /// IP based transport
    #[cfg(not(wasm_browser))]
    Ip {
        /// The actual IP Config
        config: ip::Config,
        /// Was this added explicitly by the user.
        is_user_defined: bool,
    },
    /// Relay transport
    Relay {
        /// The [`RelayMap`] used for this relay.
        relay_map: RelayMap,
        /// Was this added explicitly by the user.
        is_user_defined: bool,
    },
    /// Custom transport factory.
    #[cfg_attr(not(feature = "unstable-custom-transports"), allow(dead_code))]
    Custom(Arc<dyn CustomTransport>),
}

impl TransportConfig {
    /// Configures a default IPv4 transport, listening on `0.0.0.0:0`.
    #[cfg(not(wasm_browser))]
    pub(crate) fn default_ipv4() -> Self {
        use std::net::Ipv4Addr;

        use ipnet::Ipv4Net;

        Self::Ip {
            config: ip::Config::V4 {
                ip_net: Ipv4Net::new(Ipv4Addr::UNSPECIFIED, 0).expect("checked"),
                port: 0,
                is_required: true,
                is_default: false,
            },
            is_user_defined: false,
        }
    }

    /// Configures a default IPv6 transport, listening on `[::]:0`.
    #[cfg(not(wasm_browser))]
    pub(crate) fn default_ipv6() -> Self {
        use ipnet::Ipv6Net;

        Self::Ip {
            config: ip::Config::V6 {
                ip_net: Ipv6Net::new(Ipv6Addr::UNSPECIFIED, 0).expect("checked"),
                scope_id: 0,
                port: 0,
                is_required: false,
                is_default: false,
            },
            is_user_defined: false,
        }
    }

    /// Is this a default IPv4 configuration
    #[cfg(not(wasm_browser))]
    pub(crate) fn is_ipv4_default(&self) -> bool {
        match self {
            Self::Ip { config, .. } => config.is_default() && config.is_ipv4(),
            _ => false,
        }
    }

    /// Is this a default IPv6 configuration
    #[cfg(not(wasm_browser))]
    pub(crate) fn is_ipv6_default(&self) -> bool {
        match self {
            Self::Ip { config, .. } => config.is_default() && config.is_ipv6(),
            _ => false,
        }
    }

    /// Is this configuration set by the user.
    pub(crate) fn is_user_defined(&self) -> bool {
        match self {
            #[cfg(not(wasm_browser))]
            Self::Ip {
                is_user_defined, ..
            } => *is_user_defined,
            Self::Relay {
                is_user_defined, ..
            } => *is_user_defined,
            Self::Custom(_) => true,
        }
    }
}

impl Transports {
    /// Binds the  transports.
    pub(crate) fn bind(
        configs: &[TransportConfig],
        relay_actor_config: RelayActorConfig,
        metrics: &EndpointMetrics,
        shutdown_token: CancellationToken,
        portmapper_config: &crate::endpoint::PortmapperConfig,
        network_monitor: &netwatch::netmon::Monitor,
    ) -> io::Result<Self> {
        #[cfg(not(wasm_browser))]
        let ip_configs = {
            let mut ip_configs = Vec::new();

            // user defined overrides defaults
            let has_ipv4_default = configs
                .iter()
                .any(|t| t.is_ipv4_default() && t.is_user_defined());
            let has_ipv6_default = configs
                .iter()
                .any(|t| t.is_ipv6_default() && t.is_user_defined());
            for config in configs {
                if let TransportConfig::Ip {
                    config,
                    is_user_defined,
                } = config
                {
                    if !is_user_defined
                        && (config.is_ipv4() && has_ipv4_default
                            || config.is_ipv6() && has_ipv6_default)
                    {
                        continue;
                    }
                    ip_configs.push(*config);
                }
            }
            ip_configs
        };
        #[cfg(not(wasm_browser))]
        let ip = IpTransports::bind(ip_configs.into_iter(), metrics)?;

        let relay = configs
            .iter()
            .filter(|t| matches!(t, TransportConfig::Relay { .. }))
            .map(|_c| RelayTransport::new(relay_actor_config.clone(), shutdown_token.child_token()))
            .collect();

        let mut custom = Vec::new();
        for config in configs.iter().filter_map(|t| {
            if let TransportConfig::Custom(config) = t {
                Some(config)
            } else {
                None
            }
        }) {
            let resource = config.resource();
            if let Some((url, usage)) = &resource
                && !relay_actor_config.resource_policy.allows(url, *usage)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "auxiliary transport resource is forbidden",
                ));
            }
            let transport = config.bind_with_network_monitor(
                portmapper_config,
                &relay_actor_config.resource_policy,
                network_monitor,
            )?;
            custom.push(Box::new(custom::ResourceBoundEndpoint {
                inner: transport,
                resource,
                policy: relay_actor_config.resource_policy.clone(),
            }) as Box<dyn CustomEndpoint>);
        }

        Ok(Self {
            #[cfg(not(wasm_browser))]
            ip,
            relay,
            custom,
            next_recv_lane: Default::default(),
            recv_infos: Default::default(),
            consecutive_total_recv_failures: 0,
        })
    }

    pub(crate) fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        sock: &Socket,
        owned: &mut [Option<bytes::BytesMut>],
    ) -> Poll<io::Result<usize>> {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");
        assert!(bufs.len() <= noq_udp::BATCH_SIZE, "too many buffers");
        if sock.is_closed() {
            return Poll::Pending;
        }

        match self.inner_poll_recv(cx, bufs, metas, owned)? {
            Poll::Pending => Poll::Pending,
            Poll::Ready(0) => Poll::Ready(Ok(0)),
            Poll::Ready(n) => {
                sock.process_datagrams(&mut bufs[..n], &mut metas[..n], &self.recv_infos[..n]);
                Poll::Ready(Ok(n))
            }
        }
    }

    /// Tries to recv data, on all available transports.
    fn inner_poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        owned: &mut [Option<bytes::BytesMut>],
    ) -> Poll<io::Result<usize>> {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");

        let batch_len = bufs.len();
        let mut total_polled = 0;
        let mut total_errors = 0;
        let mut return_ready = false;

        macro_rules! poll_transport {
            ($transport:expr) => {
                poll_transport!($transport, poll_recv);
            };
            ($transport:expr, $method:ident $(, $slots:expr)?) => {
                total_polled += 1;
                match $transport.$method(cx, bufs, metas, &mut self.recv_infos[..batch_len] $(, $slots)?) {
                    Poll::Pending => {}
                    Poll::Ready(Ok(0)) => {
                        return_ready = true;
                    }
                    Poll::Ready(Ok(n)) => {
                        // Once a transport has data ready, we return directly.
                        self.consecutive_total_recv_failures = 0;
                        return Poll::Ready(Ok(n));
                    }
                    Poll::Ready(Err(err)) => {
                        // We don't set `has_poll_ready` to `true` here, because if we did,
                        // a single always-failing transport would put us into a hot loop
                        // where `poll_recv` would be called right away again and again even if
                        // the non-failing transports are all pending.
                        total_errors += 1;
                        debug!(transport = %$transport, "recv error: {err:#}");
                    }
                }
            };
        }

        #[cfg(not(wasm_browser))]
        self.ip.pool.register_recv_waker(cx);

        // Resume immediately after the last lane that delivered a batch. A busy
        // pair of transports must not exclude the other ready transports.
        let custom_end = self.custom.len();
        let relay_end = custom_end + self.relay.len();
        #[cfg(not(wasm_browser))]
        let lane_count = relay_end + self.ip.len() + 1; // last lane is the dynamic socket pool
        #[cfg(wasm_browser)]
        let lane_count = relay_end;
        for _ in 0..lane_count {
            let lane = self.next_recv_lane;
            self.next_recv_lane = if lane + 1 == lane_count { 0 } else { lane + 1 };
            if lane < custom_end {
                poll_transport!(self.custom[custom_end - 1 - lane]);
            } else if lane < relay_end {
                poll_transport!(self.relay[lane - custom_end], poll_recv_owned, owned);
            } else {
                #[cfg(not(wasm_browser))]
                if lane + 1 < lane_count {
                    poll_transport!(self.ip.get_mut(lane - relay_end));
                } else if self.ip.pool.has_sockets() {
                    poll_transport!(self.ip.pool);
                }
            }
        }

        if total_polled == total_errors {
            // All transports errored.
            self.consecutive_total_recv_failures += 1;
            debug!(
                "All transports failed to receive ({} remaining)",
                MAX_CONSECUTIVE_RECV_ERRORS.wrapping_sub(self.consecutive_total_recv_failures)
            );
            if self.consecutive_total_recv_failures >= MAX_CONSECUTIVE_RECV_ERRORS {
                warn!("All transports failed to receive. QUIC endpoint will be shutdown.");
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::NetworkDown,
                    "All transports failed to receive",
                )))
            } else {
                Poll::Ready(Ok(0))
            }
        } else {
            // At least one transport is pending or returned Ok(0).
            self.consecutive_total_recv_failures = 0;
            if return_ready {
                Poll::Ready(Ok(0))
            } else {
                Poll::Pending
            }
        }
    }

    /// Returns a list of all currently known local addresses.
    ///
    /// For IP based transports this is the [`SocketAddr`] of the socket,
    /// for relay transports, this is the home relay.
    pub(crate) fn local_addrs(&self) -> Vec<Addr> {
        self.local_addrs_watch().get()
    }

    pub(super) fn home_relay_watch(&self) -> HomeRelayWatcher {
        n0_watcher::Join::new(self.relay.iter().map(|t| t.my_relay_status()))
            .map(|v| v.into_iter().flatten().collect())
    }

    #[cfg(not(wasm_browser))]
    /// Watch for all currently known local addresses, including IP based transports.
    pub(crate) fn local_addrs_watch(&self) -> LocalAddrsWatch {
        let ips = n0_watcher::Join::new(self.ip.iter().map(|t| t.local_addr_watch()));
        let relays = n0_watcher::Join::new(self.relay.iter().map(|t| t.local_addr_watch()));
        let custom = n0_watcher::Join::new(self.custom.iter().map(|t| t.watch_local_addrs()));

        ips.or(custom).or(relays).map(|((ips, custom), relays)| {
            let ips = ips.into_iter().map(Addr::from);
            let custom = custom.into_iter().flatten().map(Addr::from);
            let relays = relays
                .into_iter()
                .flatten()
                .map(|(relay_url, endpoint_id)| Addr::Relay(relay_url, endpoint_id));
            ips.chain(custom).chain(relays).collect()
        })
    }

    #[cfg(wasm_browser)]
    /// Watch for all currently known local addresses, excluding IP based transports.
    pub(crate) fn local_addrs_watch(&self) -> LocalAddrsWatch {
        let relays = n0_watcher::Join::new(self.relay.iter().map(|t| t.local_addr_watch()));
        let custom = n0_watcher::Join::new(self.custom.iter().map(|t| t.watch_local_addrs()));
        custom.or(relays).map(|(custom, relays)| {
            let custom = custom.into_iter().flatten().map(Addr::from);
            let relays = relays
                .into_iter()
                .flatten()
                .map(|(relay_url, endpoint_id)| Addr::Relay(relay_url, endpoint_id));
            custom.chain(relays).collect()
        })
    }

    /// Returns the bound addresses for IP based transports
    #[cfg(not(wasm_browser))]
    pub(crate) fn ip_bind_addrs(&self) -> Vec<SocketAddr> {
        self.ip.iter().map(|t| t.bind_addr()).collect()
    }

    fn custom_max_transmit_segments(&self) -> Option<NonZeroUsize> {
        self.custom.iter().map(|t| t.max_transmit_segments()).min()
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn max_receive_segments(&self) -> NonZeroUsize {
        // `max_receive_segments` controls the size of the `RecvMeta` buffer
        // that noq creates. Having buffers slightly bigger than necessary
        // isn't terrible, and makes sure a single socket can read the maximum
        // amount with a single poll. We considered adding these numbers instead,
        // but we never get data from both sockets at the same time in `poll_recv`
        // and it's impossible and unnecessary to be refactored that way.

        let res = self.ip.iter().map(|t| t.max_receive_segments()).max();
        res.unwrap_or(NonZeroUsize::MIN)
    }

    #[cfg(wasm_browser)]
    pub(crate) fn max_receive_segments(&self) -> NonZeroUsize {
        NonZeroUsize::MIN
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn may_fragment(&self) -> bool {
        self.ip.iter().any(|t| t.may_fragment())
    }

    #[cfg(wasm_browser)]
    pub(crate) fn may_fragment(&self) -> bool {
        false
    }

    pub(crate) fn create_sender(&self) -> TransportsSender {
        #[cfg(not(wasm_browser))]
        let ip = self.ip.create_sender();

        let relay = self.relay.iter().map(|t| t.create_sender()).collect();
        let custom = self
            .custom
            .iter()
            .map(|t| (t.create_sender(), t.max_transmit_segments()))
            .collect();
        let custom_max_transmit_segments = self.custom_max_transmit_segments();

        TransportsSender {
            #[cfg(not(wasm_browser))]
            ip,
            relay,
            custom,
            custom_max_transmit_segments,
        }
    }

    /// Handles potential changes to the underlying network conditions.
    pub(crate) fn create_network_change_sender(&self) -> NetworkChangeSender {
        NetworkChangeSender {
            custom: self
                .custom
                .iter()
                .map(|transport| transport.create_sender())
                .collect(),
            #[cfg(not(wasm_browser))]
            ip: self
                .ip
                .iter()
                .map(|t| t.create_network_change_sender())
                .collect(),
            relay: self
                .relay
                .iter()
                .map(|t| t.create_network_change_sender())
                .collect(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct NetworkChangeSender {
    custom: Vec<Arc<dyn custom::CustomSender>>,
    #[cfg(not(wasm_browser))]
    ip: Vec<IpNetworkChangeSender>,
    relay: Vec<RelayNetworkChangeSender>,
}

impl NetworkChangeSender {
    pub(crate) fn on_network_change(&self, report: &Report) {
        #[cfg(not(wasm_browser))]
        for ip in &self.ip {
            ip.on_network_change(report);
        }

        for relay in &self.relay {
            relay.on_network_change(report);
        }
    }

    /// Triggers an immediate relay connection health check after a network change.
    ///
    /// Uses RTT-based timeout for faster detection of broken connections.
    pub(crate) fn check_relay_connection(&self) {
        for relay in &self.relay {
            relay.check_connection_after_network_change();
        }
    }
}

/// An outgoing packet
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub struct Transmit<'a> {
    pub(crate) ecn: Option<noq_udp::EcnCodepoint>,
    /// Packet contents
    pub contents: &'a [u8],
    /// Optional segment size for GSO
    pub segment_size: Option<usize>,
}

impl<'a> Transmit<'a> {
    fn datagram_count(&self) -> usize {
        match self.segment_size {
            None => 1,
            Some(size) => self.contents.len().div_ceil(size),
        }
    }
}

/// An outgoing packet that can be sent across channels.
#[derive(Debug, Clone)]
pub(crate) struct OwnedTransmit {
    pub(crate) ecn: Option<noq_udp::EcnCodepoint>,
    pub(crate) contents: Bytes,
    pub(crate) segment_size: Option<usize>,
}

impl From<&noq_udp::Transmit<'_>> for OwnedTransmit {
    fn from(source: &noq_udp::Transmit<'_>) -> Self {
        Self {
            ecn: source.ecn,
            contents: Bytes::copy_from_slice(source.contents),
            segment_size: source.segment_size,
        }
    }
}

/// Transports address.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Addr {
    /// An IP address, should always be stored in its canonical form.
    Ip(SocketAddr),
    /// A relay address.
    Relay(RelayUrl, EndpointId),
    /// A custom transport address.
    Custom(CustomAddr),
}

impl fmt::Debug for Addr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Addr::Ip(addr) => write!(f, "Ip({addr})"),
            Addr::Relay(url, node_id) => write!(f, "Relay({url}, {})", node_id.fmt_short()),
            Addr::Custom(custom_addr) => write!(f, "Custom({custom_addr:?})"),
        }
    }
}

/// Per-packet recv data filled in by transports during [`poll_recv`][CustomEndpoint::poll_recv].
///
/// This carries the bits of [`noq_udp::RecvMeta`] that custom transports
/// can't express through `RecvMeta` itself: the remote address as a
/// [`CustomAddr`] and, optionally, the local custom address that received
/// the packet. For IP transports the kernel populates `RecvMeta` directly;
/// for relays the local URL is the remote's relay URL — so for them this
/// struct is filled in only with the remote variant.
///
/// Custom transport authors construct values via [`RecvInfo::new`], which
/// only accepts [`CustomAddr`].
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
#[derive(Clone, Debug, Default)]
pub struct RecvInfo {
    remote: Addr,
    local: Option<CustomAddr>,
    #[cfg(not(wasm_browser))]
    pub(crate) ip_binding: Option<LocalSocketBinding>,
}

impl RecvInfo {
    /// Creates a [`RecvInfo`] from an internal [`Addr`], with no local custom
    /// address. Used by IP and relay recv paths.
    pub(crate) fn from_addr(remote: Addr) -> Self {
        Self {
            remote,
            local: None,
            #[cfg(not(wasm_browser))]
            ip_binding: None,
        }
    }

    pub(crate) fn remote(&self) -> &Addr {
        &self.remote
    }

    pub(crate) fn local(&self) -> Option<&CustomAddr> {
        self.local.as_ref()
    }
}

#[cfg(feature = "unstable-custom-transports")]
impl RecvInfo {
    /// Creates a new [`RecvInfo`] for an incoming packet on a custom transport.
    ///
    /// `remote` is the remote custom address. `local` is the local custom
    /// address that received this packet, if the transport can identify it;
    /// pass `None` otherwise.
    pub fn new(remote: CustomAddr, local: Option<CustomAddr>) -> Self {
        Self {
            remote: Addr::Custom(remote),
            local,
            #[cfg(not(wasm_browser))]
            ip_binding: None,
        }
    }
}

impl Default for Addr {
    fn default() -> Self {
        Self::Ip(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::UNSPECIFIED,
            0,
            0,
            0,
        )))
    }
}

pub(crate) fn canonical_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(addr) => match addr.ip().to_ipv4_mapped() {
            Some(ip) => SocketAddr::new(ip.into(), addr.port()),
            None => SocketAddr::V6(addr),
        },
        addr => addr,
    }
}

impl From<SocketAddr> for Addr {
    fn from(value: SocketAddr) -> Self {
        Self::Ip(canonical_socket_addr(value))
    }
}

impl From<&SocketAddr> for Addr {
    fn from(value: &SocketAddr) -> Self {
        Self::Ip(canonical_socket_addr(*value))
    }
}

impl From<CustomAddr> for Addr {
    fn from(value: CustomAddr) -> Self {
        Self::Custom(value)
    }
}

impl From<(RelayUrl, EndpointId)> for Addr {
    fn from(value: (RelayUrl, EndpointId)) -> Self {
        Self::Relay(value.0, value.1)
    }
}

impl From<Addr> for TransportAddr {
    fn from(value: Addr) -> Self {
        match value {
            Addr::Ip(addr) => TransportAddr::Ip(addr),
            Addr::Relay(url, _) => TransportAddr::Relay(url),
            Addr::Custom(addr) => TransportAddr::Custom(addr),
        }
    }
}

impl Addr {
    pub(crate) fn is_relay(&self) -> bool {
        matches!(self, Self::Relay(..))
    }

    /// Returns `None` if not an `Ip`.
    pub(crate) fn into_socket_addr(self) -> Option<SocketAddr> {
        match self {
            Self::Ip(ip) => Some(ip),
            Self::Relay(..) => None,
            Self::Custom(_) => None,
        }
    }
}

/// The local address of a network path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LocalTransportAddr {
    /// The local IP.
    ///
    /// This is almost always present, only some very old operating systems do not support
    /// it.
    Ip(Option<IpAddr>),
    /// The relay over which this network path is connected.
    Relay(RelayUrl),
    /// The local custom address, if the transport reports one.
    Custom(Option<iroh_base::CustomAddr>),
}

impl LocalTransportAddr {
    /// Converts a local address from noq into a [`LocalTransportAddr`].
    ///
    /// This also needs the `remote_addr`, because currently the meaning of the local_ip as returned
    /// from noq depends on the kind of network path, which we can gather from the remote address.
    ///
    /// The meaning of the local IP is a bit particular:
    ///
    /// * For IP transports, it is the address of the local socket.
    /// * For relay transports, we never set the local_ip in the recv meta.
    ///   We take the relay URL of the remote address here instead.
    /// * For custom transports, the custom transport implementation can set a [`CustomAddr`]
    ///   through [`RecvInfo`], which is passed as a mapped address to noq. So we convert it
    ///   back into the [`CustomAddr`] here.
    pub(super) fn from_noq_local_ip(
        noq_local_ip: Option<IpAddr>,
        remote_addr: &Addr,
        custom_mapped_addrs: &AddrMap<CustomAddr, CustomMappedAddr>,
    ) -> Self {
        match &remote_addr {
            // If the remote is a relay, noq_local_ip will be unset because we never set it for relay transports.
            // We return a [`LocalTransportAddr`] with the relay URL.
            Addr::Relay(url, _endpoint_id) => LocalTransportAddr::Relay(url.clone()),
            // For IP transports, the local_ip as reported from noq is the interface IP (umapped), if known.
            Addr::Ip(_) => LocalTransportAddr::Ip(noq_local_ip),
            // For custom transports, the custom transport implementation can set a `CustomAddr` in `RecvInfo`.
            // The custom addr is converted to a mapped address in `super::Socket::process_datagrams`.
            // We convert back to a `CustomAddr` here.
            Addr::Custom(_) => {
                let addr = noq_local_ip
                    .and_then(|ip_addr| CustomMappedAddr::try_from(ip_addr).ok())
                    .and_then(|custom_mapped_addr| custom_mapped_addrs.lookup(&custom_mapped_addr));
                LocalTransportAddr::Custom(addr)
            }
        }
    }
}

/// The kind of a transport address, used for configuring bias.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub enum AddrKind {
    /// An IPv4 address.
    IpV4,
    /// An IPv6 address.
    IpV6,
    /// A relay address.
    Relay,
    /// A custom transport address with the given id.
    Custom(u64),
}

impl PartialEq<TransportAddr> for Addr {
    fn eq(&self, other: &TransportAddr) -> bool {
        match self {
            Addr::Ip(socket_addr) => {
                matches!(other, TransportAddr::Ip(a) if a == socket_addr)
            }
            Addr::Relay(relay_url, _) => {
                matches!(other, TransportAddr::Relay(a) if a == relay_url)
            }
            Addr::Custom(custom_addr) => {
                matches!(other, TransportAddr::Custom(a) if a == custom_addr)
            }
        }
    }
}

/// Identifies a network path by the combination of remote and local addresses.
///
/// The meaning of the local address is a bit particular:
/// * For IP transports it is the interface IP, if known.
/// * For custom transports it is a custom transport address, if the transport implementation reports one.
/// * For relay transports there is no separate local address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
pub enum FourTuple {
    /// A path over an IP transport.
    Ip {
        /// The remote socket address.
        remote: SocketAddr,
        /// The local interface IP, if the OS reported one.
        local: Option<IpAddr>,
    },
    /// A path over a relay transport.
    Relay {
        /// The URL of the relay server carrying this path.
        url: RelayUrl,
        /// The remote endpoint reached through the relay.
        endpoint_id: EndpointId,
    },
    /// A path over a custom transport.
    Custom {
        /// The remote custom transport address.
        remote: CustomAddr,
        /// The local custom transport address, if the transport reports one.
        local: Option<CustomAddr>,
    },
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl FourTuple {
    /// Creates a four-tuple from a remote address, with no known local address.
    pub fn from_remote(remote: Addr) -> Self {
        match remote {
            Addr::Ip(remote) => Self::Ip {
                remote,
                local: None,
            },
            Addr::Relay(url, endpoint_id) => Self::Relay { url, endpoint_id },
            Addr::Custom(remote) => Self::Custom {
                remote,
                local: None,
            },
        }
    }

    /// Creates a four-tuple from a remote and a local transport address.
    ///
    /// The variant is determined by `remote`. The `local` address is retained only when
    /// it matches that variant. A mismatched `local` is dropped, which cannot happen for
    /// values derived together from the same network path.
    pub fn new(remote: Addr, local: LocalTransportAddr) -> Self {
        match remote {
            Addr::Ip(remote) => Self::Ip {
                remote,
                local: match local {
                    LocalTransportAddr::Ip(local) => local,
                    _ => None,
                },
            },
            Addr::Relay(url, endpoint_id) => Self::Relay { url, endpoint_id },
            Addr::Custom(remote) => Self::Custom {
                remote,
                local: match local {
                    LocalTransportAddr::Custom(local) => local,
                    _ => None,
                },
            },
        }
    }

    /// Returns the remote transport address.
    pub fn remote(&self) -> Addr {
        match self {
            Self::Ip { remote, .. } => Addr::Ip(*remote),
            Self::Relay { url, endpoint_id } => Addr::Relay(url.clone(), *endpoint_id),
            Self::Custom { remote, .. } => Addr::Custom(remote.clone()),
        }
    }

    /// Returns the local transport address.
    pub fn local(&self) -> LocalTransportAddr {
        match self {
            Self::Ip { local, .. } => LocalTransportAddr::Ip(*local),
            Self::Relay { url, .. } => LocalTransportAddr::Relay(url.clone()),
            Self::Custom { local, .. } => LocalTransportAddr::Custom(local.clone()),
        }
    }

    /// Returns `true` if the remote is an IP address.
    pub fn is_ip(&self) -> bool {
        matches!(self, Self::Ip { .. })
    }

    /// Returns `true` if the remote is a relay address.
    pub fn is_relay(&self) -> bool {
        matches!(self, Self::Relay { .. })
    }

    /// Returns the kind of address, for configuring bias.
    pub fn addr_kind(&self) -> AddrKind {
        match self {
            Self::Ip { remote, .. } => match remote {
                SocketAddr::V4(_) => AddrKind::IpV4,
                SocketAddr::V6(_) => AddrKind::IpV6,
            },
            Self::Relay { .. } => AddrKind::Relay,
            Self::Custom { remote, .. } => AddrKind::Custom(remote.id()),
        }
    }
}

impl fmt::Display for FourTuple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FourTuple::Ip { remote, local } => {
                if let Some(local) = local {
                    write!(f, "Ip({local}->{remote})")
                } else {
                    write!(f, "Ip({remote})")
                }
            }
            FourTuple::Relay { url, endpoint_id } => {
                write!(f, "Relay({url}, {})", endpoint_id.fmt_short())
            }
            FourTuple::Custom { remote, local } => {
                if let Some(local) = local {
                    write!(f, "Custom({local}->{remote})")
                } else {
                    write!(f, "Custom({remote})")
                }
            }
        }
    }
}

/// A sender that sends to all our transports.
#[derive(Debug)]
pub(crate) struct TransportsSender {
    #[cfg(not(wasm_browser))]
    ip: IpTransportsSender,
    relay: Vec<RelaySender>,
    custom: Vec<(Arc<dyn CustomSender>, NonZeroUsize)>,
    custom_max_transmit_segments: Option<NonZeroUsize>,
}

impl Clone for TransportsSender {
    fn clone(&self) -> Self {
        Self {
            #[cfg(not(wasm_browser))]
            ip: self.ip.clone(),
            relay: self.relay.clone(),
            custom: self
                .custom
                .iter()
                .map(|(sender, limit)| {
                    (
                        sender
                            .independent_sender()
                            .unwrap_or_else(|| sender.clone()),
                        *limit,
                    )
                })
                .collect(),
            custom_max_transmit_segments: self.custom_max_transmit_segments,
        }
    }
}

impl TransportsSender {
    /// The IP sockets' limit is read on each call: noq-udp lowers it after the kernel refuses a
    /// segmented send.
    fn max_transmit_segments(&self) -> NonZeroUsize {
        #[cfg(not(wasm_browser))]
        let ip = self.ip.max_transmit_segments();
        #[cfg(wasm_browser)]
        let ip = None;
        ip.into_iter()
            .chain(self.custom_max_transmit_segments)
            .min()
            .unwrap_or(NonZeroUsize::MIN)
    }

    pub(crate) fn poll_send(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context,
        network_path: &FourTuple,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_send_inner(
            cx,
            network_path,
            transmit,
            #[cfg(not(wasm_browser))]
            None,
        )
    }
}

/// A [`Transports`] that works with [`MultipathMappedAddr`]s and their IPv6 representation.
///
/// The [`MultipathMappedAddr`]s have an IPv6 representation that Noq uses.  This struct
/// knows about these and maps them back to the transport [`Addr`]s used by the wrapped
/// [`Transports`].
#[derive(Debug)]
pub(crate) struct Transport {
    sock: Arc<Socket>,
    transports: Transports,
}

impl Transport {
    pub(crate) fn new(sock: Arc<Socket>, transports: Transports) -> Self {
        Self { sock, transports }
    }
}

impl noq::AsyncUdpSocket for Transport {
    fn create_sender(&self) -> Pin<Box<dyn noq::UdpSender>> {
        Box::pin(self.sender())
    }

    #[cfg(not(wasm_browser))]
    fn create_sender_with_context(
        &self,
        context: &dyn std::any::Any,
    ) -> Pin<Box<dyn noq::UdpSender>> {
        let mut sender = self.sender();
        sender.exact_relay = context.downcast_ref::<ExactRelayBootstrap>().cloned();
        sender.qad = context.downcast_ref::<QadSubmission>().cloned();
        Box::pin(sender)
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [noq_udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.transports
            .poll_recv(cx, bufs, meta, &self.sock, &mut [])
    }

    fn poll_recv_with_sockets(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [noq_udp::RecvMeta],
        sockets: &mut [Option<noq::LocalSocketId>],
    ) -> Poll<io::Result<usize>> {
        self.poll_recv_with_owned(cx, bufs, meta, sockets, &mut [])
    }

    fn poll_recv_with_owned(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [noq_udp::RecvMeta],
        sockets: &mut [Option<noq::LocalSocketId>],
        owned: &mut [Option<bytes::BytesMut>],
    ) -> Poll<io::Result<usize>> {
        assert_eq!(meta.len(), sockets.len());
        sockets.fill(None);
        let received = self.transports.poll_recv(cx, bufs, meta, &self.sock, owned);
        #[cfg(not(wasm_browser))]
        if let Poll::Ready(Ok(n)) = &received {
            for (slot, info) in sockets[..*n]
                .iter_mut()
                .zip(&self.transports.recv_infos[..*n])
            {
                *slot = info.ip_binding.and_then(|binding| binding.id.to_noq());
            }
        }
        received
    }

    #[cfg(not(wasm_browser))]
    fn local_addr(&self) -> io::Result<SocketAddr> {
        let local_addrs = self.transports.local_addrs();
        let addrs: Vec<_> = local_addrs
            .into_iter()
            .map(|addr| {
                use crate::socket::mapped_addrs::DEFAULT_FAKE_ADDR;

                match addr {
                    Addr::Ip(addr) => addr,
                    Addr::Relay(..) => DEFAULT_FAKE_ADDR.into(),
                    Addr::Custom(_) => DEFAULT_FAKE_ADDR.into(),
                }
            })
            .collect();

        if let Some(addr) = addrs.iter().find(|addr| addr.is_ipv6()) {
            return Ok(*addr);
        }
        if let Some(SocketAddr::V4(addr)) = addrs.first() {
            // Pretend to be IPv6, because our `MappedAddr`s need to be IPv6.
            let ip = addr.ip().to_ipv6_mapped().into();
            return Ok(SocketAddr::new(ip, addr.port()));
        }

        if !self.transports.relay.is_empty() {
            // pretend we have an address to make sure things are not too sad during startup
            use crate::socket::mapped_addrs::DEFAULT_FAKE_ADDR;

            return Ok(DEFAULT_FAKE_ADDR.into());
        }
        if !self.transports.custom.is_empty() {
            // pretend we have an address to make sure things are not too sad during startup
            use crate::socket::mapped_addrs::DEFAULT_FAKE_ADDR;

            return Ok(DEFAULT_FAKE_ADDR.into());
        }
        Err(io::Error::other("no valid address available"))
    }

    #[cfg(wasm_browser)]
    fn local_addr(&self) -> io::Result<SocketAddr> {
        // Again, we need to pretend we're IPv6, because of our `MappedAddr`s.
        Ok(SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), 0))
    }

    fn max_receive_segments(&self) -> NonZeroUsize {
        self.transports.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.transports.may_fragment()
    }
}

/// A sender for [`Transport`].
///
/// This is special in that it handles [`MultipathMappedAddr::Mixed`] by delegating to the
/// [`Socket`] which expands it back to one or more [`Addr`]s and sends it
/// using the underlying [`Transports`].
#[derive(Debug)]
#[pin_project::pin_project]
pub(crate) struct Sender {
    sock: Arc<Socket>,
    #[cfg(not(wasm_browser))]
    exact_relay: Option<ExactRelayBootstrap>,
    #[cfg(not(wasm_browser))]
    qad: Option<QadSubmission>,
    #[pin]
    sender: TransportsSender,
    // First-flight clones belong to this exact Noq sender, not to the peer's
    // actor lifetime. Dropping it wakes and retires still-pending actor work.
    _bootstrap_owner: DropGuard,
    bootstrap_cancel: CancellationToken,
}

impl Sender {
    /// Extracts the right [`Addr`] from the [`noq_udp::Transmit`].
    ///
    /// Because Noq does only know about IP transports we map other transports to private
    /// IPv6 Unique Local Address ranges.  This extracts the transport addresses out of the
    /// transmit's destination.
    fn mapped_addr(&self, transmit: &noq_udp::Transmit) -> io::Result<MultipathMappedAddr> {
        if self.sock.is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ));
        }

        Ok(MultipathMappedAddr::from(transmit.destination))
    }
}

impl noq::UdpSender for Sender {
    fn cancel_pending(self: Pin<&mut Self>, path: noq::FourTuple) {
        match MultipathMappedAddr::from(path.remote()) {
            MultipathMappedAddr::Custom(mapped) => {
                let Some(remote) = self.sock.mapped_addrs.custom_addrs.lookup(&mapped) else {
                    return;
                };
                let local = path
                    .local_ip()
                    .and_then(|ip| CustomMappedAddr::try_from(ip).ok())
                    .and_then(|mapped| self.sock.mapped_addrs.custom_addrs.lookup(&mapped));
                self.project()
                    .sender
                    .get_mut()
                    .cancel_pending(&FourTuple::Custom { remote, local });
            }
            MultipathMappedAddr::Relay(mapped) => {
                let Some((url, endpoint_id)) = self.sock.mapped_addrs.relay_addrs.lookup(&mapped)
                else {
                    return;
                };
                self.project()
                    .sender
                    .get_mut()
                    .cancel_pending(&FourTuple::Relay { url, endpoint_id });
            }
            _ => {}
        }
    }

    fn supports_local_socket(&self, socket: noq::LocalSocketId) -> bool {
        #[cfg(not(wasm_browser))]
        {
            self.sock
                .udp_socket_pool
                .get(LocalSocketId::from_noq(socket))
                .is_some_and(|socket| socket.is_live() && socket.is_pinned())
        }
        #[cfg(wasm_browser)]
        {
            let _ = socket;
            false
        }
    }

    fn poll_send(
        self: Pin<&mut Self>,
        noq_transmit: &noq_udp::Transmit,
        cx: &mut Context,
    ) -> Poll<io::Result<()>> {
        self.poll_send_on_socket(noq_transmit, None, cx)
    }

    fn poll_send_on_socket(
        self: Pin<&mut Self>,
        noq_transmit: &noq_udp::Transmit,
        local_socket: Option<noq::LocalSocketId>,
        cx: &mut Context,
    ) -> Poll<io::Result<()>> {
        self.poll_send_on_socket_miocube(noq_transmit, local_socket, cx)
    }

    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.sender.max_transmit_segments()
    }

    fn max_transmit_segments_on_path(&self, path: noq::FourTuple) -> NonZeroUsize {
        let remote = match MultipathMappedAddr::from(path.remote()) {
            MultipathMappedAddr::Ip(remote) => FourTuple::Ip {
                remote: canonical_socket_addr(remote),
                local: path.local_ip(),
            },
            MultipathMappedAddr::Custom(mapped) => {
                let Some(remote) = self.sock.mapped_addrs.custom_addrs.lookup(&mapped) else {
                    return NonZeroUsize::MIN;
                };
                FourTuple::Custom {
                    remote,
                    local: None,
                }
            }
            // Mixed bootstrap routing may select any configured carrier.
            MultipathMappedAddr::Mixed(_) => return self.max_transmit_segments(),
            MultipathMappedAddr::Relay(_) => return NonZeroUsize::MIN,
        };
        self.sender
            .max_transmit_segments_for(&remote, path.local_socket_id())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use n0_watcher::Watchable;

    use super::*;

    impl TransportsSender {
        pub(in crate::socket) fn with_bounded_relay(
            capacity: usize,
            #[cfg(not(wasm_browser))] ip_configs: impl Iterator<Item = IpConfig>,
        ) -> (
            TransportsSender,
            impl futures_util::Stream<Item = ()> + Unpin,
        ) {
            let (sender, receiver) = RelaySender::channel(capacity);
            let sender = TransportsSender {
                #[cfg(not(wasm_browser))]
                ip: IpTransports::bind(ip_configs, &EndpointMetrics::default())
                    .expect("test transports must bind")
                    .create_sender(),
                relay: vec![sender],
                custom: Vec::new(),
                custom_max_transmit_segments: None,
            };
            (
                sender,
                Box::pin(futures_util::stream::unfold(
                    receiver,
                    |mut receiver| async move { receiver.recv().await.map(|_| ((), receiver)) },
                )),
            )
        }
    }

    const FAIRNESS_SAMPLE_POLLS: usize = 10_000;

    #[cfg(all(
        not(wasm_browser),
        with_crypto_provider,
        feature = "unstable-custom-transports"
    ))]
    #[tokio::test]
    async fn custom_bind_receives_the_endpoint_monitor() {
        use crate::endpoint::{Endpoint, PortmapperConfig, RelayResourcePolicy, presets};
        #[derive(Debug)]
        struct Factory(Arc<AtomicUsize>);
        impl CustomTransport for Factory {
            fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
                panic!("endpoint must pass its own monitor")
            }
            fn bind_with_network_monitor(
                &self,
                _: &PortmapperConfig,
                _: &RelayResourcePolicy,
                monitor: &netwatch::netmon::Monitor,
            ) -> io::Result<Box<dyn CustomEndpoint>> {
                let _initial = monitor.interface_state().get();
                let _activity = monitor.network_activity().get();
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(io::ErrorKind::Unsupported.into())
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let result = Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .add_custom_transport(Arc::new(Factory(calls.clone())))
            .bind()
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn only_eligible_custom_senders_limit_the_route() {
        let mut sender = custom_only_transports(Vec::new()).create_sender();
        let path = FourTuple::Custom {
            remote: CustomAddr::from_parts(42, &[1]),
            local: None,
        };
        sender
            .custom
            .push((Arc::new(NoopCustomSender), NonZeroUsize::MIN));
        assert_eq!(
            sender.max_transmit_segments_for(&path, None),
            NonZeroUsize::MIN
        );
        let ten = NonZeroUsize::new(10).unwrap();
        sender.custom.push((Arc::new(PendingCustomSender), ten));
        assert_eq!(sender.max_transmit_segments_for(&path, None), ten);
        sender
            .custom
            .push((Arc::new(PendingCustomSender), NonZeroUsize::MIN));
        assert_eq!(
            sender.max_transmit_segments_for(&path, None),
            NonZeroUsize::MIN
        );
    }

    #[test]
    fn pending_custom_sender_keeps_backpressure_visible() {
        let transports = custom_only_transports(Vec::new());
        let mut sender = transports.create_sender();
        sender
            .custom
            .push((Arc::new(PendingCustomSender), NonZeroUsize::MIN));
        let path = FourTuple::Custom {
            remote: CustomAddr::from_parts(42, &[1]),
            local: None,
        };
        let transmit = Transmit {
            contents: b"exact queued packet",
            ecn: None,
            segment_size: None,
        };
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut sender)
                .poll_send(&mut cx, &path, &transmit)
                .is_pending()
        );
    }

    #[cfg(not(wasm_browser))]
    #[tokio::test]
    async fn idle_custom_transport_does_not_limit_selected_udp_batch() {
        let metrics = EndpointMetrics::default();
        let mut transports = custom_only_transports(Vec::new());
        transports.ip = IpTransports::bind(
            [IpConfig::V4 {
                ip_net: ipnet::Ipv4Net::new(std::net::Ipv4Addr::LOCALHOST, 8).unwrap(),
                port: 0,
                is_required: true,
                is_default: false,
            }]
            .into_iter(),
            &metrics,
        )
        .unwrap();
        // The old endpoint-wide minimum remains available to bootstrap callers.
        transports
            .custom
            .push(ready_custom_endpoint(1, Arc::new(AtomicUsize::new(0))));
        let expected = transports.ip.iter().next().unwrap().max_transmit_segments();
        let sender = transports.create_sender();
        assert_eq!(sender.max_transmit_segments(), NonZeroUsize::MIN);
        let path = FourTuple::Ip {
            remote: "127.0.0.1:43210".parse().unwrap(),
            local: None,
        };
        assert_eq!(sender.max_transmit_segments_for(&path, None), expected);
        #[cfg(target_os = "linux")]
        assert!(
            expected.get() > 1,
            "the Linux loopback UDP socket supports GSO"
        );
    }

    #[derive(Debug)]
    struct PendingCustomSender;

    impl CustomSender for PendingCustomSender {
        fn is_valid_send_addr(&self, _addr: &CustomAddr) -> bool {
            true
        }
        fn poll_send(
            &self,
            _cx: &mut Context<'_>,
            _dst: &CustomAddr,
            _src: Option<&CustomAddr>,
            _transmit: &Transmit<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    #[test]
    fn ready_custom_transports_are_polled_fairly() {
        for lanes in [2, 3, 5] {
            let polls: Vec<_> = (0..lanes).map(|_| Arc::new(AtomicUsize::new(0))).collect();
            let endpoints = polls
                .iter()
                .enumerate()
                .map(|(index, count)| ready_custom_endpoint(index as u8 + 1, count.clone()))
                .collect();
            let mut transports = custom_only_transports(endpoints);
            let selected =
                sample_ready_custom_transport_selection(&mut transports, FAIRNESS_SAMPLE_POLLS);
            let order: Vec<_> = (1..=lanes as u8).rev().collect();
            assert!(
                selected
                    .iter()
                    .copied()
                    .eq(order.into_iter().cycle().take(selected.len()))
            );
            for count in polls {
                assert!(count.load(Ordering::Relaxed) >= FAIRNESS_SAMPLE_POLLS / lanes);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn open_senders_stop_batching_after_a_refused_segmented_send() {
        // GIVEN: an open sender on a loopback socket that supports GSO.
        let loopback = IpConfig::V4 {
            ip_net: "127.0.0.1/8".parse().unwrap(),
            port: 0,
            is_required: true,
            is_default: true,
        };
        let transports = Transports {
            ip: IpTransports::bind(std::iter::once(loopback), &EndpointMetrics::default()).unwrap(),
            relay: Vec::new(),
            custom: Vec::new(),
            next_recv_lane: 0,
            recv_infos: Default::default(),
            consecutive_total_recv_failures: 0,
        };
        let mut sender = transports.create_sender();
        // Without GSO the limit is already 1, so there is nothing to go stale.
        if sender.max_transmit_segments() == NonZeroUsize::MIN {
            return;
        }
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // WHEN: the kernel refuses a segmented send. More segments than `UDP_MAX_SEGMENTS` fail
        // with EINVAL, which noq-udp handles like the EIO of a NIC without checksum offload.
        let contents = [0u8; 1024];
        let transmit = Transmit {
            ecn: None,
            contents: &contents,
            segment_size: Some(1),
        };
        let path = FourTuple::Ip {
            remote: receiver.local_addr().unwrap(),
            local: None,
        };
        let _ =
            std::future::poll_fn(|cx| Pin::new(&mut sender).poll_send(cx, &path, &transmit)).await;

        // THEN: the sender stops batching.
        assert_eq!(sender.max_transmit_segments(), NonZeroUsize::MIN);
    }

    #[cfg(all(not(wasm_browser), with_crypto_provider))]
    #[tokio::test]
    async fn relay_pending_preserves_first_transmit_and_cancelled_queue_slot() {
        use futures_util::StreamExt;
        use noq::UdpSender as _;

        use crate::{
            RelayMode,
            endpoint::{Endpoint, presets},
            socket::mapped_addrs::MappedAddr,
        };

        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let sock = endpoint.inner().unwrap().sock.clone();
        let (sender, mut relay_receiver) =
            TransportsSender::with_bounded_relay(1, std::iter::empty());
        let [mut active, mut idle] = [sender.clone(), sender].map(|sender| {
            let bootstrap_cancel = CancellationToken::new();
            Box::pin(Sender {
                sock: sock.clone(),
                sender,
                _bootstrap_owner: bootstrap_cancel.clone().drop_guard(),
                bootstrap_cancel,
                exact_relay: None,
                qad: None,
            })
        });
        let relay_url: RelayUrl = "https://relay.example.invalid".parse().unwrap();
        let transmit = noq_udp::Transmit {
            destination: sock
                .mapped_addrs
                .relay_addrs
                .get(&(relay_url, endpoint.id()))
                .private_socket_addr(),
            ecn: None,
            contents: b"datagram",
            segment_size: None,
            src_ip: None,
        };

        // The first datagram must survive route lookup without waiting for a
        // QUIC loss timeout. Noq retains and retries it on the registered wake.
        for sender in [&mut active, &mut idle] {
            let waker = futures_util::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            assert!(sender.as_mut().poll_send(&transmit, &mut cx).is_pending());
            tokio::time::timeout(
                Duration::from_secs(1),
                std::future::poll_fn(|cx| sender.as_mut().poll_send(&transmit, cx)),
            )
            .await
            .expect("first relay datagram was not submitted")
            .unwrap();
            tokio::time::timeout(Duration::from_secs(1), relay_receiver.next())
                .await
                .expect("first relay datagram was not queued")
                .unwrap();
        }
        // A cancelled pending sender must not keep the next shared queue slot
        // even while its connection and sender remain alive.
        std::future::poll_fn(|cx| active.as_mut().poll_send(&transmit, cx))
            .await
            .unwrap();
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(idle.as_mut().poll_send(&transmit, &mut cx).is_pending());
        relay_receiver.next().await.unwrap();
        tokio::task::yield_now().await;
        idle.as_mut()
            .cancel_pending(noq::FourTuple::from_remote(transmit.destination));
        tokio::time::timeout(
            Duration::from_secs(1),
            std::future::poll_fn(|cx| active.as_mut().poll_send(&transmit, cx)),
        )
        .await
        .expect("the cancelled sender kept the only send queue slot")
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), relay_receiver.next())
            .await
            .expect("active sender did not queue its datagram")
            .unwrap();
        endpoint.close().await;
    }

    fn custom_only_transports(custom: Vec<Box<dyn CustomEndpoint>>) -> Transports {
        let metrics = EndpointMetrics::default();
        Transports {
            #[cfg(not(wasm_browser))]
            ip: ip::IpTransports::bind(std::iter::empty(), &metrics).unwrap(),
            relay: Vec::new(),
            custom,
            next_recv_lane: 0,
            recv_infos: Default::default(),
            consecutive_total_recv_failures: 0,
        }
    }

    fn ready_custom_endpoint(id: u8, polls: Arc<AtomicUsize>) -> Box<dyn CustomEndpoint> {
        Box::new(ReadyCustomEndpoint {
            id,
            polls,
            local_addr: CustomAddr::from_parts(1, &[id]),
            remote_addr: CustomAddr::from_parts(2, &[id]),
            local_addr_watch: Watchable::new(vec![CustomAddr::from_parts(1, &[id])]),
        })
    }

    fn sample_ready_custom_transport_selection(
        transports: &mut Transports,
        polls: usize,
    ) -> Vec<u8> {
        let mut selected = Vec::with_capacity(polls);
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut storage = [0u8; 1];
        let mut metas = [noq_udp::RecvMeta::default()];

        for _ in 0..polls {
            let mut bufs = [IoSliceMut::new(&mut storage)];
            let n = match transports.inner_poll_recv(&mut cx, &mut bufs, &mut metas, &mut []) {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(err)) => panic!("custom transport poll failed: {err}"),
                Poll::Pending => panic!("ready custom transport returned pending"),
            };
            assert_eq!(n, 1);
            selected.push(storage[0]);
            storage[0] = 0;
            metas[0] = noq_udp::RecvMeta::default();
        }

        selected
    }

    #[derive(Debug)]
    struct ReadyCustomEndpoint {
        id: u8,
        polls: Arc<AtomicUsize>,
        local_addr: CustomAddr,
        remote_addr: CustomAddr,
        local_addr_watch: Watchable<Vec<CustomAddr>>,
    }

    impl CustomEndpoint for ReadyCustomEndpoint {
        fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
            self.local_addr_watch.watch()
        }

        fn create_sender(&self) -> Arc<dyn CustomSender> {
            Arc::new(NoopCustomSender)
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context,
            bufs: &mut [io::IoSliceMut<'_>],
            metas: &mut [noq_udp::RecvMeta],
            recv_infos: &mut [RecvInfo],
        ) -> Poll<io::Result<usize>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            bufs[0][0] = self.id;
            metas[0].len = 1;
            metas[0].stride = 1;
            recv_infos[0] = RecvInfo {
                remote: Addr::Custom(self.remote_addr.clone()),
                local: Some(self.local_addr.clone()),
                ..Default::default()
            };
            Poll::Ready(Ok(1))
        }
    }

    #[derive(Debug)]
    struct NoopCustomSender;

    impl CustomSender for NoopCustomSender {
        fn is_valid_send_addr(&self, _addr: &CustomAddr) -> bool {
            false
        }

        fn poll_send(
            &self,
            _cx: &mut Context,
            _dst: &CustomAddr,
            _src: Option<&CustomAddr>,
            _transmit: &Transmit<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

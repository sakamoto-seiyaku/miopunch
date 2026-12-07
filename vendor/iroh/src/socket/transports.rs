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
mod relay;
#[cfg(all(not(wasm_browser), any(test, feature = "miopunch-test-hooks")))]
pub use self::relay::verify_relay_send_route_does_not_substitute_other_active_relay;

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
    pub(crate) fn custom_shutdown_handlers(&self) -> Vec<Arc<dyn custom::CustomEndpointShutdown>> {
        self.custom
            .iter()
            .filter_map(|endpoint| endpoint.shutdown_handler())
            .collect()
    }

    /// Binds the  transports.
    pub(crate) fn bind(
        configs: &[TransportConfig],
        relay_actor_config: RelayActorConfig,
        metrics: &EndpointMetrics,
        shutdown_token: CancellationToken,
        portmapper_config: &crate::endpoint::PortmapperConfig,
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
            let transport = config.bind_with_portmapper_config(
                portmapper_config,
                &relay_actor_config.resource_policy,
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
    ) -> Poll<io::Result<usize>> {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");
        assert!(bufs.len() <= noq_udp::BATCH_SIZE, "too many buffers");
        if sock.is_closed() {
            return Poll::Pending;
        }

        match self.inner_poll_recv(cx, bufs, metas)? {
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
    ) -> Poll<io::Result<usize>> {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");

        let mut total_polled = 0;
        let mut total_errors = 0;
        let mut return_ready = false;

        macro_rules! poll_transport {
            ($transport:expr) => {
                total_polled += 1;
                match $transport.poll_recv(cx, bufs, metas, &mut self.recv_infos) {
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
                poll_transport!(self.relay[lane - custom_end]);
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

    #[cfg(not(wasm_browser))]
    pub(crate) fn max_transmit_segments(&self) -> NonZeroUsize {
        let ip = self.ip.iter().map(|t| t.max_transmit_segments());
        let custom = self.custom.iter().map(|t| t.max_transmit_segments());
        ip.chain(custom).min().unwrap_or(NonZeroUsize::MIN)
    }

    #[cfg(wasm_browser)]
    pub(crate) fn max_transmit_segments(&self) -> NonZeroUsize {
        self.custom
            .iter()
            .map(|t| t.max_transmit_segments())
            .min()
            .unwrap_or(NonZeroUsize::MIN)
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

    /// Dynamic custom sender qualification, shared with connection maintenance.
    pub(crate) fn custom_route_senders(&self) -> Vec<Arc<dyn custom::CustomSender>> {
        self.custom
            .iter()
            .map(|transport| transport.create_sender())
            .collect()
    }

    pub(crate) fn create_sender(&self) -> TransportsSender {
        #[cfg(not(wasm_browser))]
        let ip = self.ip.create_sender();

        let relay = self.relay.iter().map(|t| t.create_sender()).collect();
        let custom = self.custom.iter().map(|t| (t.create_sender(), t.max_transmit_segments())).collect();
        let max_transmit_segments = self.max_transmit_segments();

        TransportsSender {
            #[cfg(not(wasm_browser))]
            ip,
            relay,
            custom,
            max_transmit_segments,
        }
    }

    /// Handles potential changes to the underlying network conditions.
    pub(crate) fn create_network_change_sender(&self) -> NetworkChangeSender {
        NetworkChangeSender {
            custom: self.custom.iter().map(|transport| transport.create_sender()).collect(),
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
    pub(crate) fn refresh_custom_addresses(&self) {
        for sender in &self.custom { sender.network_changed(); }
    }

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

    /// Rebinds underlying connections, if necessary.
    pub(crate) fn rebind_families(&self, changed: [bool; 2]) -> std::io::Result<()> {
        let mut res = Ok(());

        #[cfg(not(wasm_browser))]
        for transport in &self.ip {
            if !changed[usize::from(transport.is_ipv6())] { continue; }
            if let Err(err) = transport.rebind() {
                warn!("failed to rebind {:?}", err);
                res = Err(err);
            }
        }

        for transport in &self.relay {
            if let Err(err) = transport.rebind() {
                warn!("failed to rebind {:?}", err);
                res = Err(err);
            }
        }
        res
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
    /// Creates a transmit payload for a custom transport.
    pub fn new(contents: &'a [u8], segment_size: Option<usize>) -> Self {
        Self {
            ecn: None,
            contents,
            segment_size,
        }
    }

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

    /// Returns `true` if this is a custom transport path.
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom { .. })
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

/// The addresses and native local socket of a retained protocol path.
///
/// Public transport addresses retain their original shape. Socket identity is
/// carried with the actual path, rather than encoded into a source IP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathBinding {
    pub(crate) address: FourTuple,
    pub(crate) local_socket: Option<noq::LocalSocketId>,
}

impl PathBinding {
    pub(crate) fn from_remote(remote: Addr) -> Self {
        FourTuple::from_remote(remote).into()
    }

    pub(crate) fn new(address: FourTuple, local_socket: Option<noq::LocalSocketId>) -> Self {
        Self {
            address,
            local_socket,
        }
    }

    pub(crate) fn is_connection_bound_udp(&self) -> bool {
        self.local_socket.is_some()
    }
}

impl From<FourTuple> for PathBinding {
    fn from(address: FourTuple) -> Self {
        Self {
            address,
            local_socket: None,
        }
    }
}

impl std::ops::Deref for PathBinding {
    type Target = FourTuple;
    fn deref(&self) -> &Self::Target {
        &self.address
    }
}

impl fmt::Display for PathBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.address.fmt(f)?;
        if let Some(socket) = self.local_socket {
            write!(f, " [socket {}]", socket.get())?;
        }
        Ok(())
    }
}

/// A sender that sends to all our transports.
#[derive(Debug)]
pub(crate) struct TransportsSender {
    #[cfg(not(wasm_browser))]
    ip: IpTransportsSender,
    relay: Vec<RelaySender>,
    custom: Vec<(Arc<dyn CustomSender>, NonZeroUsize)>,
    max_transmit_segments: NonZeroUsize,
}

impl Clone for TransportsSender {
    fn clone(&self) -> Self {
        Self {
            #[cfg(not(wasm_browser))]
            ip: self.ip.clone(),
            relay: self.relay.clone(),
            custom: self.custom.iter().map(|(sender, limit)| (
                sender.independent_sender().unwrap_or_else(|| sender.clone()), *limit,
            )).collect(),
            max_transmit_segments: self.max_transmit_segments,
        }
    }
}

impl TransportsSender {
    pub(crate) fn cancel_pending(&self, network_path: &FourTuple) {
        if let FourTuple::Custom { remote, local } = network_path {
            for (sender, _) in &self.custom {
                sender.cancel_pending(remote, local.as_ref());
            }
        }
    }

    fn max_transmit_segments_for(&self, path: &FourTuple, local_socket: Option<noq::LocalSocketId>) -> NonZeroUsize {
        if let Some(socket) = local_socket {
            #[cfg(not(wasm_browser))]
            return self.ip.pool.get(LocalSocketId::from_noq(socket))
                .map_or(NonZeroUsize::MIN, |socket| socket.max_transmit_segments());
            #[cfg(wasm_browser)]
            { let _ = socket; return NonZeroUsize::MIN; }
        }
        match path {
            #[cfg(not(wasm_browser))]
            FourTuple::Ip { remote, local } => self.ip.max_transmit_segments_for(*local, *remote),
            FourTuple::Custom { .. } => self.custom.iter()
                .map(|(_, limit)| *limit).min().unwrap_or(NonZeroUsize::MIN),
            // Relay and browser IP transmissions retain the conservative limit.
            _ => NonZeroUsize::MIN,
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn ip_binding_for(
        &self,
        source: Option<IpAddr>,
        remote: SocketAddr,
    ) -> Option<SocketAddr> {
        self.ip.local_addr_for(source, remote)
    }

    pub(crate) fn poll_send_on_socket(
        self: Pin<&mut Self>,
        cx: &mut Context,
        network_path: &FourTuple,
        local_socket: Option<noq::LocalSocketId>,
        transmit: &Transmit<'_>,
        #[cfg(not(wasm_browser))] qad: Option<&QadSubmission>,
    ) -> Poll<io::Result<()>> {
        if let Some(id) = local_socket {
            #[cfg(not(wasm_browser))]
            {
                let FourTuple::Ip { remote, local } = network_path else {
                    return Poll::Ready(Err(io::Error::other(
                        "local UDP socket requires an IP path",
                    )));
                };
                return self.ip.pool.poll_send(
                    cx,
                    LocalSocketId::from_noq(id),
                    *local,
                    *remote,
                    transmit,
                );
            }
            #[cfg(wasm_browser)]
            {
                let _ = id;
                return Poll::Ready(Err(io::Error::other(
                    "local UDP sockets unsupported in browser",
                )));
            }
        }
        self.poll_send_inner(
            cx,
            network_path,
            transmit,
            #[cfg(not(wasm_browser))]
            qad,
        )
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn socket_pool(&self) -> Arc<SocketPool> {
        self.ip.pool.clone()
    }
    #[cfg(all(not(wasm_browser), feature = "miopunch-test-hooks"))]
    pub(crate) fn test_force_ttl_unavailable(&mut self) {
        self.ip.pool.test_force_ttl_unavailable();
        for sender in self.ip.v4_iter_mut() {
            sender.test_force_ttl_unavailable();
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn poll_send_probe_from(
        &mut self,
        cx: &mut std::task::Context<'_>,
        remote: SocketAddr,
        data: &[u8],
        ttl: u8,
        source: Option<IpAddr>,
    ) -> Poll<io::Result<bool>> {
        if remote.is_ipv6() {
            if let Some(sender) = self
                .ip
                .v6_iter_mut()
                .find(|s| s.is_valid_send_addr(source, &remote))
            {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
            if let Some(sender) = self.ip.v6_default_mut() {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
        } else {
            if let Some(sender) = self
                .ip
                .v4_iter_mut()
                .find(|s| s.is_valid_send_addr(source, &remote))
            {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
            if let Some(sender) = self.ip.v4_default_mut() {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
        }
        Poll::Ready(Err(io::Error::other(
            "no traversal transport for address family",
        )))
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

    #[instrument(name = "poll_send", skip_all, fields(network_path = ?network_path, len = transmit.contents.len()))]
    fn poll_send_inner(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context,
        network_path: &FourTuple,
        transmit: &Transmit<'_>,
        #[cfg(not(wasm_browser))] qad: Option<&QadSubmission>,
    ) -> Poll<io::Result<()>> {
        #[cfg(not(wasm_browser))]
        if let (Some(binding), FourTuple::Ip { remote, local }) =
            (qad.and_then(|qad| qad.binding), network_path)
        {
            if self.ip.local_addr_for(*local, *remote) != Some(binding) {
                return Poll::Ready(Err(io::Error::other("QAD observation binding changed")));
            }
        }
        match network_path {
            #[cfg(wasm_browser)]
            FourTuple::Ip { .. } => {
                return Poll::Ready(Err(io::Error::other("IP is unsupported in browser")));
            }
            #[cfg(not(wasm_browser))]
            FourTuple::Ip {
                remote: dst_addr,
                local: src,
            } => match dst_addr {
                SocketAddr::V4(_) => {
                    if let Some(sender) = self
                        .ip
                        .v4_iter_mut()
                        .find(|s| s.is_valid_send_addr(*src, dst_addr))
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                    if let Some(sender) = self.ip.v4_default_mut()
                        && sender.is_valid_default_addr(*src, dst_addr)
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                }
                SocketAddr::V6(_) => {
                    if let Some(sender) = self
                        .ip
                        .v6_iter_mut()
                        .find(|s| s.is_valid_send_addr(*src, dst_addr))
                    {
                        return Pin::new(sender).poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                    if let Some(sender) = self.ip.v6_default_mut()
                        && sender.is_valid_default_addr(*src, dst_addr)
                    {
                        return Pin::new(sender).poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                }
            },
            FourTuple::Relay { url, endpoint_id } => {
                return self.poll_send_relay(cx, url, *endpoint_id, transmit, None);
            }
            FourTuple::Custom { remote, local } => {
                let mut pending = false;
                for (sender, _) in &self.custom {
                    if sender.is_valid_send_addr(remote) {
                        match sender.poll_send(cx, remote, local.as_ref(), transmit) {
                            Poll::Pending => pending = true,
                            Poll::Ready(res) => {
                                self.cancel_pending(network_path);
                                return Poll::Ready(res);
                            }
                        }
                    } else {
                        sender.cancel_pending(remote, local.as_ref());
                    }
                }
                if pending {
                    return Poll::Pending;
                }
            }
        }

        // We "blackhole" data that we have not found any usable transport for on
        // to make sure the QUIC stack picks up that currently this data does not arrive.
        trace!(%network_path, "no valid transport available");
        Poll::Ready(Ok(()))
    }

    fn poll_send_relay(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        url: &RelayUrl,
        endpoint_id: EndpointId,
        transmit: &Transmit<'_>,
        exact: Option<Arc<RelayBootstrap>>,
    ) -> Poll<io::Result<()>> {
        let mut has_sender = false;
        for sender in self
            .relay
            .iter_mut()
            .filter(|s| s.is_valid_send_addr(url, &endpoint_id))
        {
            has_sender = true;
            if let Poll::Ready(result) =
                sender.poll_send(cx, url.clone(), endpoint_id, transmit, exact.clone())
            {
                return Poll::Ready(result);
            }
        }
        if has_sender {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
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

    fn sender(&self) -> Sender {
        let bootstrap_cancel = CancellationToken::new();
        Sender {
            sock: self.sock.clone(),
            sender: self.transports.create_sender(),
            _bootstrap_owner: bootstrap_cancel.clone().drop_guard(),
            bootstrap_cancel,
            #[cfg(not(wasm_browser))]
            exact_relay: None,
            #[cfg(not(wasm_browser))]
            qad: None,
        }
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
        self.transports.poll_recv(cx, bufs, meta, &self.sock)
    }

    fn poll_recv_with_sockets(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [noq_udp::RecvMeta],
        sockets: &mut [Option<noq::LocalSocketId>],
    ) -> Poll<io::Result<usize>> {
        assert_eq!(meta.len(), sockets.len());
        sockets.fill(None);
        let received = self.poll_recv(cx, bufs, meta);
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

#[cfg(not(wasm_browser))]
#[derive(Clone, Debug)]
pub(crate) struct ExactRelayBootstrap {
    pub(crate) address: SocketAddr,
    pub(crate) route: Arc<RelayBootstrap>,
}

/// First real datagram submission across the QAD connections in a round.
#[cfg(not(wasm_browser))]
#[derive(Clone, derive_more::Debug)]
pub(crate) struct QadSubmission {
    #[debug(skip)]
    on_work: Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    binding: Option<SocketAddr>,
    source_ip: Option<IpAddr>,
}

#[cfg(not(wasm_browser))]
impl QadSubmission {
    pub(crate) fn new(on_work: impl FnOnce() + Send + 'static) -> Self {
        Self {
            on_work: Arc::new(std::sync::Mutex::new(Some(Box::new(on_work)))),
            binding: None,
            source_ip: None,
        }
    }

    // A wildcard socket and the concrete source selected on it carry distinct information.
    pub(crate) fn on_socket(mut self, binding: SocketAddr, source_ip: Option<IpAddr>) -> Self {
        self.binding = Some(binding);
        self.source_ip = source_ip;
        self
    }

    fn submitted(&self) {
        let on_work = self.on_work.lock().expect("QAD submission").take();
        if let Some(on_work) = on_work {
            on_work();
        }
    }
}

type RelayStatusReceiver = tokio::sync::watch::Receiver<bool>;

/// Bootstrap traffic and registration failures are scoped to one physical
/// relay until the explicit QUIC candidate finishes.
#[derive(Debug)]
pub(crate) struct RelayBootstrap {
    pub(crate) released: std::sync::atomic::AtomicBool,
    pub(crate) watch_unavailable:
        std::sync::Mutex<Option<tokio::sync::oneshot::Sender<RelayStatusReceiver>>>,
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
        let MultipathMappedAddr::Custom(mapped) = MultipathMappedAddr::from(path.remote()) else {
            return;
        };
        let Some(remote) = self.sock.mapped_addrs.custom_addrs.lookup(&mapped) else {
            return;
        };
        let local = path
            .local_ip()
            .and_then(|ip| CustomMappedAddr::try_from(ip).ok())
            .and_then(|mapped| self.sock.mapped_addrs.custom_addrs.lookup(&mapped));
        self.sender.cancel_pending(&FourTuple::Custom { remote, local });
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
        // On errors this methods prefers returning Ok(()) to Noq.  Returning an error
        // should only happen if the error is permanent and fatal and it will never be
        // possible to send anything again.  Doing so kills the Noq EndpointDriver.  Most
        // send errors are intermittent errors, returning Ok(()) in those cases will mean
        // Noq eventually considers the packets that had send errors as lost and will try
        // and re-send them.
        let mapped_addr = self.mapped_addr(noq_transmit)?;
        if local_socket.is_some() && !matches!(mapped_addr, MultipathMappedAddr::Ip(_)) {
            // A physical UDP binding never falls back to a peer-wide, relay,
            // or custom carrier while this packet is being sent.
            debug!(
                ?local_socket,
                "discarding a non-IP packet with a local UDP socket"
            );
            return Poll::Ready(Ok(()));
        }

        let network_path = match mapped_addr {
            MultipathMappedAddr::Mixed(mapped_addr) => {
                let Some(endpoint_id) = self.sock.mapped_addrs.endpoint_addrs.lookup(&mapped_addr)
                else {
                    error!(dst = ?mapped_addr, "unknown NodeIdMappedAddr, dropped transmit");
                    return Poll::Ready(Ok(()));
                };

                // Note we drop the src_ip set in the Noq Transmit.  This is only the
                // Initial packet we are sending, so we do not yet have an src address we
                // need to respond from.
                if let Some(src_ip) = noq_transmit.src_ip {
                    warn!(dst = ?mapped_addr, ?src_ip, dst_endpoint = %endpoint_id.fmt_short(),
                        "oops, flub didn't think this would happen");
                }

                match self.sock.try_send_remote_state_msg(
                    endpoint_id,
                    super::RemoteStateMessage::SendDatagram(
                        Box::new(self.sender.clone()),
                        OwnedTransmit::from(noq_transmit),
                        self.bootstrap_cancel.clone(),
                    ),
                ) {
                    Ok(()) => {
                        trace!(dst = ?mapped_addr, dst_endpoint = %endpoint_id.fmt_short(), "sent transmit");
                        return Poll::Ready(Ok(()));
                    }
                    Err(msg) => {
                        // We do not want to block the next send which might be on a
                        // different transport.  Instead we let Noq handle this as
                        // a lost datagram.
                        // TODO: Revisit this: we might want to do something better.
                        debug!(
                            dst = ?mapped_addr,
                            dst_endpoint = %endpoint_id.fmt_short(),
                            ?msg,
                            "RemoteStateActor inbox dropped message"
                        );
                        return Poll::Ready(Ok(()));
                    }
                };
            }
            MultipathMappedAddr::Relay(relay_mapped_addr) => {
                match self
                    .sock
                    .mapped_addrs
                    .relay_addrs
                    .lookup(&relay_mapped_addr)
                {
                    Some((url, endpoint_id)) => FourTuple::Relay { url, endpoint_id },
                    None => {
                        error!("unknown RelayMappedAddr, dropped transmit");
                        return Poll::Ready(Ok(()));
                    }
                }
            }
            MultipathMappedAddr::Custom(custom_mapped_addr) => {
                match self
                    .sock
                    .mapped_addrs
                    .custom_addrs
                    .lookup(&custom_mapped_addr)
                {
                    Some(addr) => {
                        let local = noq_transmit
                            .src_ip
                            .and_then(|ip_addr| CustomMappedAddr::try_from(ip_addr).ok())
                            .and_then(|addr| self.sock.mapped_addrs.custom_addrs.lookup(&addr));
                        FourTuple::Custom {
                            remote: addr,
                            local,
                        }
                    }
                    None => {
                        error!("unknown CustomMappedAddr, dropped transmit");
                        return Poll::Ready(Ok(()));
                    }
                }
            }
            MultipathMappedAddr::Ip(socket_addr) => {
                // Ensure IPv6 mapped addresses are converted back
                let socket_addr = canonical_socket_addr(socket_addr);
                let local = noq_transmit.src_ip;
                #[cfg(not(wasm_browser))]
                let local = self
                    .qad
                    .as_ref()
                    .and_then(|qad| qad.source_ip)
                    .or(local);
                FourTuple::Ip {
                    remote: socket_addr,
                    local,
                }
            }
        };

        let transmit = Transmit {
            ecn: noq_transmit.ecn,
            contents: noq_transmit.contents,
            segment_size: noq_transmit.segment_size,
        };
        #[cfg(not(wasm_browser))]
        let exact = self
            .exact_relay
            .as_ref()
            .filter(|route| {
                route.address == noq_transmit.destination
                    && !route
                        .route
                        .released
                        .load(std::sync::atomic::Ordering::Acquire)
            })
            .map(|route| route.route.clone());
        #[cfg(wasm_browser)]
        let exact = None;
        let this = self.project();

        let sent = if exact.is_some()
            && let FourTuple::Relay { url, endpoint_id } = &network_path
        {
            this.sender
                .poll_send_relay(cx, url, *endpoint_id, &transmit, exact)
        } else {
            this.sender.poll_send_on_socket(
                cx,
                &network_path,
                local_socket,
                &transmit,
                #[cfg(not(wasm_browser))]
                this.qad.as_ref(),
            )
        };
        if let FourTuple::Ip { remote, local } = &network_path
            && remote.is_ipv6()
            && let Poll::Ready(result) = &sent
            && std::env::var_os("MIOPUNCH_TRACE_PEER_IPV6").is_some()
        {
            eprintln!(
                "PEER_IPV6 transport-submit target={remote} source={local:?} socket={local_socket:?} bytes={} result={result:?}",
                transmit.contents.len(),
            );
        }
        match sent {
            Poll::Ready(Ok(())) => {
                trace!(
                    dst = %network_path,
                    len = transmit.contents.len(),
                    datagram_count = transmit.datagram_count(),
                    "sent transmit"
                );
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(ref err)) => {
                debug!(dst=%network_path, "dropped transmit: {err:#}");
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.sender.max_transmit_segments
    }

    fn max_transmit_segments_on_path(&self, path: noq::FourTuple) -> NonZeroUsize {
        let remote = match MultipathMappedAddr::from(path.remote()) {
            MultipathMappedAddr::Ip(remote) => FourTuple::Ip {
                remote: canonical_socket_addr(remote), local: path.local_ip(),
            },
            MultipathMappedAddr::Custom(mapped) => {
                let Some(remote) = self.sock.mapped_addrs.custom_addrs.lookup(&mapped) else {
                    return NonZeroUsize::MIN;
                };
                FourTuple::Custom { remote, local: None }
            }
            // Mixed bootstrap routing may select any configured carrier.
            MultipathMappedAddr::Mixed(_) => return self.max_transmit_segments(),
            MultipathMappedAddr::Relay(_) => return NonZeroUsize::MIN,
        };
        self.sender.max_transmit_segments_for(&remote, path.local_socket_id())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use n0_watcher::Watchable;

    use super::*;

    const FAIRNESS_SAMPLE_POLLS: usize = 10_000;

    #[test]
    fn pending_custom_sender_keeps_backpressure_visible() {
        let transports = custom_only_transports(Vec::new());
        let mut sender = transports.create_sender();
        sender.custom.push((Arc::new(PendingCustomSender), NonZeroUsize::MIN));
        let path = FourTuple::Custom { remote: CustomAddr::from_parts(42, &[1]), local: None };
        let transmit = Transmit { contents: b"exact queued packet", ecn: None, segment_size: None };
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut sender).poll_send(&mut cx, &path, &transmit).is_pending());
    }

    #[cfg(not(wasm_browser))]
    #[test]
    fn idle_custom_transport_does_not_limit_selected_udp_batch() {
        let metrics = EndpointMetrics::default();
        let mut transports = custom_only_transports(Vec::new());
        transports.ip = IpTransports::bind([IpConfig::V4 {
            ip_net: ipnet::Ipv4Net::new(std::net::Ipv4Addr::LOCALHOST, 8).unwrap(),
            port: 0, is_required: true, is_default: false,
        }].into_iter(), &metrics).unwrap();
        // The old endpoint-wide minimum remains available to bootstrap callers.
        transports.custom.push(ready_custom_endpoint(1, Arc::new(AtomicUsize::new(0))));
        let expected = transports.ip.iter().next().unwrap().max_transmit_segments();
        let sender = transports.create_sender();
        assert_eq!(sender.max_transmit_segments, NonZeroUsize::MIN);
        let path = FourTuple::Ip { remote: "127.0.0.1:43210".parse().unwrap(), local: None };
        assert_eq!(sender.max_transmit_segments_for(&path, None), expected);
        #[cfg(target_os = "linux")]
        assert!(expected.get() > 1, "the Linux loopback UDP socket supports GSO");
    }

    #[derive(Debug)]
    struct PendingCustomSender;

    impl CustomSender for PendingCustomSender {
        fn is_valid_send_addr(&self, _addr: &CustomAddr) -> bool { true }
        fn poll_send(&self, _cx: &mut Context<'_>, _dst: &CustomAddr, _src: Option<&CustomAddr>, _transmit: &Transmit<'_>) -> Poll<io::Result<()>> { Poll::Pending }
    }

    #[test]
    fn ready_custom_transports_are_polled_fairly() {
        for lanes in [2, 3, 5] {
            let polls: Vec<_> = (0..lanes)
                .map(|_| Arc::new(AtomicUsize::new(0)))
                .collect();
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
            let n = match transports.inner_poll_recv(&mut cx, &mut bufs, &mut metas) {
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

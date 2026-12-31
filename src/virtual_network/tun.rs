//! Packet I/O and host network state owned by a virtual interface.

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::os::fd::OwnedFd;
use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use miocube_core::virtual_network::ip_pool::{Ipv4Cidr, Ipv6Cidr, VirtualNetworkPool};
use tokio::sync::{Notify, watch};

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

// OwnedFd keeps the same descriptor open until deregistration. The drivers
// only borrow it for I/O and never replace the registered descriptor.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn register_fd(fd: OwnedFd) -> io::Result<tokio::io::unix::AsyncFd<OwnedFd>> {
    #[allow(
        deprecated,
        reason = "NSH locks Tokio 1.52.3, before AsyncFd::register"
    )]
    tokio::io::unix::AsyncFd::new(fd)
}

pub const MIOCUBE_TUN_MTU: u16 = miocube_core::virtual_network::packet::VN_MTU;
pub const MIOCUBE_LINUX_ROUTE_TABLE: u32 = 5200;
pub const MIOCUBE_LINUX_RPDB_MAIN_SUPPRESS_PRIO: u32 = 5200;
pub const MIOCUBE_LINUX_RPDB_TABLE_PRIO: u32 = 5210;
pub const WINTUN_DLL_SHA256: &str =
    "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunConfig {
    pub interface_name: String,
    pub mtu: u16,
    pub service_mode: bool,
    pub wintun_dll_dir: Option<PathBuf>,
}

impl Default for TunConfig {
    fn default() -> Self {
        Self {
            interface_name: if cfg!(target_os = "linux") {
                "miocube0".into()
            } else {
                "MioCube".into()
            },
            mtu: MIOCUBE_TUN_MTU,
            service_mode: false,
            wintun_dll_dir: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TunAddressConfig {
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TunRoute {
    V4(Ipv4Cidr),
    V6(Ipv6Cidr),
}

/// Installation carries the service's intent; a /32 alone does not prove a peer route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunRouteIntent {
    L1PeerHost(TunRoute),
    L3BareSubnet(Ipv4Cidr),
    L3Via6Subnet(Ipv6Cidr),
}

/// Complete target for one interface, including the pool that encodes 4via6 routes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunDesired {
    pub addresses: TunAddressConfig,
    pub routes: Vec<TunRouteIntent>,
    pub pool: VirtualNetworkPool,
}

fn validated_routes(routes: &[TunRouteIntent], windows: bool) -> io::Result<BTreeSet<TunRoute>> {
    routes
        .iter()
        .map(|route| match route {
            TunRouteIntent::L1PeerHost(TunRoute::V4(cidr)) if cidr.prefix_len() == 32 => {
                Ok(TunRoute::V4(*cidr))
            }
            TunRouteIntent::L1PeerHost(TunRoute::V6(cidr)) if cidr.prefix_len() == 128 => {
                Ok(TunRoute::V6(*cidr))
            }
            TunRouteIntent::L3BareSubnet(cidr) if !windows && cidr.prefix_len() != 0 => {
                Ok(TunRoute::V4(*cidr))
            }
            TunRouteIntent::L3Via6Subnet(cidr) if cidr.prefix_len() != 0 => Ok(TunRoute::V6(*cidr)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid TUN route intent: {route:?}"),
            )),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalSubnetInfo {
    pub cidr: Ipv4Cidr,
    pub interface_name: String,
    pub interface_index: u32,
    pub local_ip: Ipv4Addr,
    pub on_link: bool,
    pub metric: u32,
}

/// Process-local identity. A kernel network handle may be reused after onLost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AndroidExitBinding {
    pub network_handle: u64,
    pub network_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitCandidate {
    pub physical: PhysicalSubnetInfo,
    pub android: Option<AndroidExitBinding>,
}

impl From<PhysicalSubnetInfo> for ExitCandidate {
    fn from(physical: PhysicalSubnetInfo) -> Self {
        Self {
            physical,
            android: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunIdentity {
    pub name: String,
    pub index: u32,
    pub mtu: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformTunSupport {
    pub supported: bool,
    pub reason: Option<String>,
}

#[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
const UNSUPPORTED_PLATFORM: &str = "MioCube has no TUN backend on this platform";

/// Check the default platform prerequisites without opening an interface.
pub fn platform_tun_support(service_mode: bool) -> PlatformTunSupport {
    platform_tun_support_for_config(&TunConfig {
        service_mode,
        ..TunConfig::default()
    })
}

/// Check the prerequisites for a specific configuration, including a DLL directory override.
pub fn platform_tun_support_for_config(config: &TunConfig) -> PlatformTunSupport {
    let _ = config;
    #[cfg(target_os = "linux")]
    let result = linux::check_support();
    #[cfg(target_os = "android")]
    let result = android::check_support();
    #[cfg(windows)]
    let result = windows::check_support(config);
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    let result: io::Result<()> = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        UNSUPPORTED_PLATFORM,
    ));

    PlatformTunSupport {
        supported: result.is_ok(),
        reason: result.err().map(|error| error.to_string()),
    }
}

/// Snapshot at successful submission. Identity may resolve later, independently of I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunApplied {
    pub identity: TunIdentity,
    /// Whether the driver currently owns a usable packet lease.
    pub active: bool,
    /// Present only for active leases that can be replaced under the same driver.
    pub lease_generation: Option<u64>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait TunDriver: Send + Sync {
    fn identity(&self) -> TunIdentity;
    fn read_packet<'a>(&'a self) -> BoxFuture<'a, io::Result<Vec<u8>>>;
    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>>;
    /// Apply the whole target or report failure. On error the driver retains
    /// ownership of every partial change until close succeeds.
    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>>;
    /// A lease can be revoked independently of configuration and identity updates.
    fn is_active(&self) -> bool {
        true
    }
    /// Blocking snapshot. Called on a worker without the policy or device locks.
    /// A superseded read may finish after close or a newer configuration.
    fn host_network_inventory(&self) -> Result<HostNetworkInventory, TunError>;
    /// Whether non-default physical routes take precedence over MioCube routes.
    fn guarantees_physical_precedence(&self) -> bool {
        true
    }
    /// Subscribe to platform address, link, or route changes.
    fn subscribe_roaming(&self) -> Option<watch::Receiver<u64>> {
        None
    }
    fn close<'a>(&'a self) -> BoxFuture<'a, io::Result<()>>;
}

#[derive(Debug)]
pub struct HostNetworkInventory {
    /// Physical exit candidates before interface-name aggregation.
    pub physical_subnets: Vec<ExitCandidate>,
    /// Physical connected and routed prefixes of either family, for overlap checks.
    pub physical_prefixes: Vec<TunRoute>,
    /// Connected and routed prefixes of non-MioCube overlays (name, network, prefix length).
    pub overlay_prefixes: Vec<(String, IpAddr, u8)>,
    /// Local interface IPs except those on MioCube interfaces.
    pub local_ips: Vec<IpAddr>,
}

#[derive(Debug, thiserror::Error)]
pub enum TunError {
    #[error("host network inventory changed or timed out: {0}")]
    InventoryTransient(io::Error),
    #[error("cannot read host network inventory: {0}")]
    InventoryFatal(io::Error),
}

impl From<io::Error> for TunError {
    fn from(error: io::Error) -> Self {
        // A lossy netlink dump is incomplete, not proof the interface vanished.
        #[cfg(target_os = "linux")]
        if error.raw_os_error() == Some(libc::ENOBUFS) {
            return Self::InventoryTransient(error);
        }
        match error.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                Self::InventoryTransient(error)
            }
            _ => Self::InventoryFatal(error),
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn platform_links() -> io::Result<HostInterfaces> {
    #[cfg(target_os = "linux")]
    return linux::inventory();
    #[cfg(windows)]
    return windows::inventory();
}

/// Android publishes diagnostics through the VPN host callback. Do not start
/// a platform query from an idle VPN just to render status.
pub(super) fn diagnostic_overlays() -> Result<Vec<(String, IpAddr, u8)>, TunError> {
    #[cfg(target_os = "android")]
    return Ok(android::cached_inventory()?);
    #[cfg(not(target_os = "android"))]
    probe_host_network_inventory().map(|snapshot| snapshot.overlay_prefixes)
}

/// Read the host tables independently of the TUN lifecycle.
pub fn probe_host_network_inventory() -> Result<HostNetworkInventory, TunError> {
    #[cfg(target_os = "android")]
    return Ok(android::inventory()?);
    #[cfg(any(target_os = "linux", windows))]
    return Ok(inventory_from_links(platform_links()?));
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_PLATFORM).into())
}

#[cfg(any(target_os = "linux", windows))]
fn inventory_from_links(links: HostInterfaces) -> HostNetworkInventory {
    HostNetworkInventory {
        physical_subnets: physical_subnets(&links)
            .into_iter()
            .map(Into::into)
            .collect(),
        physical_prefixes: physical_prefixes(&links),
        overlay_prefixes: overlay_interface_prefixes(&links),
        local_ips: local_interface_ips(links).into_iter().collect(),
    }
}

/// Read candidate interfaces and self addresses from the same OS snapshot.
/// This does not open a TUN or grant permission to use a candidate.
#[cfg(any(target_os = "linux", windows))]
pub(super) fn exit_interfaces() -> io::Result<(Vec<PhysicalSubnetInfo>, BTreeSet<IpAddr>)> {
    let links = platform_links()?;
    Ok((physical_subnets(&links), local_interface_ips(links)))
}

#[cfg(target_os = "linux")]
pub use linux::probe_bind_to_ifindex;

/// Open the host driver from a Tokio runtime with I/O enabled.
pub fn open_platform_tun(config: TunConfig) -> io::Result<Arc<dyn TunDriver>> {
    let _ = config;
    #[cfg(target_os = "linux")]
    return Ok(Arc::new(linux::LinuxTun::open(config)?));
    #[cfg(target_os = "android")]
    return Ok(Arc::new(android::AndroidTun::open(config)?));
    #[cfg(windows)]
    return Ok(Arc::new(windows::WindowsWintun::open(config)?));
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        UNSUPPORTED_PLATFORM,
    ));
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "MioCube TUN is closed")
}

fn bump_roaming(sender: &watch::Sender<u64>) {
    sender.send_modify(|generation| *generation = generation.wrapping_add(1));
}

#[cfg(any(target_os = "linux", windows))]
#[derive(Default)]
struct HostInterface {
    name: String,
    index: u32,
    up: bool,
    loopback: bool,
    overlay: bool,
    addresses: Vec<(IpAddr, u8)>,
    routes: Vec<HostRoute>,
    uncertain_kind: bool,
    interface_metric: u32,
}

#[cfg(any(target_os = "linux", windows))]
#[derive(Clone, Copy)]
struct HostRoute {
    ip: IpAddr,
    len: u8,
    on_link: bool,
    metric: u32,
}

#[cfg(any(target_os = "linux", windows))]
type HostInterfaces = std::collections::BTreeMap<u64, HostInterface>;

#[cfg(any(target_os = "linux", windows))]
fn overlay_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["tailscale", "wireguard", "wg", "utun", "tun", "tap", "zt"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(any(windows, test))]
pub(crate) fn overlay_description(description: &str) -> bool {
    let description = description.to_ascii_lowercase();
    [
        "wireguard",
        "tailscale",
        "anyconnect",
        "openconnect",
        "openvpn",
        "tap-windows",
        "wintun",
        "zerotier",
        "nordlynx",
        "mullvad",
        "cloudflare warp",
        "fortinet",
        "palo alto",
        "globalprotect",
        "juniper",
        "pulse secure",
    ]
    .into_iter()
    .any(|marker| description.contains(marker))
}

#[cfg(any(target_os = "linux", windows))]
impl HostInterface {
    fn is_physical(&self) -> bool {
        self.up && !self.loopback && !self.overlay && !self.uncertain_kind
    }

    fn physical_prefixes(&self) -> impl Iterator<Item = TunRoute> + '_ {
        self.addresses
            .iter()
            .copied()
            .chain(self.routes.iter().map(|r| (r.ip, r.len)))
            .filter_map(|(ip, len)| {
                if len == 0 || ip.is_loopback() {
                    return None;
                }
                match ip {
                    IpAddr::V4(ip) => Ipv4Cidr::new(ip, len).ok().map(TunRoute::V4),
                    IpAddr::V6(ip) => Ipv6Cidr::new(ip, len).ok().map(TunRoute::V6),
                }
            })
    }

    fn ipv4_subnets(&self) -> impl Iterator<Item = PhysicalSubnetInfo> + '_ {
        self.addresses
            .iter()
            .map(|&(ip, len)| HostRoute {
                ip,
                len,
                on_link: true,
                metric: self.interface_metric,
            })
            .chain(self.routes.iter().copied())
            .filter_map(|route| {
                let IpAddr::V4(ip) = route.ip else {
                    return None;
                };
                if route.len == 0 || ip.is_loopback() {
                    return None;
                }
                let cidr = Ipv4Cidr::new(ip, route.len).ok()?;
                let local_ip = self
                    .addresses
                    .iter()
                    .filter_map(|&(ip, len)| match ip {
                        IpAddr::V4(ip)
                            if !ip.is_link_local() && !ip.is_loopback() && !ip.is_unspecified() =>
                        {
                            Some((ip, len))
                        }
                        _ => None,
                    })
                    .max_by_key(|&(ip, len)| (cidr.contains_ip(ip), len))?
                    .0;
                Some(PhysicalSubnetInfo {
                    cidr,
                    interface_name: self.name.clone(),
                    interface_index: self.index,
                    local_ip,
                    on_link: route.on_link,
                    metric: route.metric,
                })
            })
    }
}

#[cfg(any(target_os = "linux", windows))]
fn physical_subnets(interfaces: &HostInterfaces) -> Vec<PhysicalSubnetInfo> {
    let mut seen = BTreeSet::new();
    interfaces
        .values()
        .filter(|link| link.is_physical())
        .flat_map(HostInterface::ipv4_subnets)
        .filter(|subnet| {
            seen.insert((
                subnet.interface_index,
                subnet.cidr,
                subnet.local_ip,
                subnet.on_link,
                subnet.metric,
            ))
        })
        .collect()
}

#[cfg(any(target_os = "linux", windows))]
fn physical_prefixes(interfaces: &HostInterfaces) -> Vec<TunRoute> {
    interfaces
        .values()
        .filter(|link| link.up && !link.loopback && !link.overlay)
        .flat_map(HostInterface::physical_prefixes)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(any(target_os = "linux", windows))]
fn local_interface_ips(interfaces: HostInterfaces) -> BTreeSet<IpAddr> {
    interfaces
        .into_values()
        .flat_map(|link| link.addresses.into_iter().map(|(ip, _)| ip))
        .collect()
}

#[cfg(any(target_os = "linux", windows))]
pub(super) fn is_ipv6_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

#[cfg(any(target_os = "linux", windows))]
pub(super) fn is_non_unicast_or_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_link_local()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_link_local(v6)
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
pub(super) fn is_miocube_interface_name(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("miocube")
}

#[cfg(any(target_os = "linux", windows, test))]
pub(super) fn is_host_route_prefix(ip: IpAddr, len: u8) -> bool {
    match ip {
        IpAddr::V4(_) => len == 32,
        IpAddr::V6(_) => len == 128,
    }
}

/// Classifies Windows `GetIpForwardTable2` entries that represent transient
/// stack/ICMP redirect/PMTU/neighbor host-route cache entries rather than
/// configured interface subnets.
#[cfg(any(windows, test))]
pub(super) fn is_transient_windows_route(
    ip: IpAddr,
    len: u8,
    protocol: i32,
    origin: i32,
    valid_lifetime: u32,
    immortal: bool,
    autoconfigure: bool,
) -> bool {
    // Win32 nldef.h NL_ROUTE_PROTOCOL / NL_ROUTE_ORIGIN numeric ABI values.
    const MIB_IPPROTO_OTHER: i32 = 1;
    const MIB_IPPROTO_LOCAL: i32 = 2;
    const MIB_IPPROTO_ICMP: i32 = 4;
    const NLRO_WELL_KNOWN: i32 = 1;
    const NLRO_ROUTER_ADVERTISEMENT: i32 = 3;

    if protocol == MIB_IPPROTO_ICMP {
        return true;
    }
    if !is_host_route_prefix(ip, len) {
        return false;
    }
    autoconfigure
        || matches!(protocol, MIB_IPPROTO_OTHER | MIB_IPPROTO_LOCAL)
        || matches!(origin, NLRO_WELL_KNOWN | NLRO_ROUTER_ADVERTISEMENT)
        || (!immortal && valid_lifetime != u32::MAX)
}

#[cfg(any(target_os = "linux", windows))]
fn overlay_interface_prefixes(interfaces: &HostInterfaces) -> Vec<(String, IpAddr, u8)> {
    let mut results = BTreeSet::new();
    for link in interfaces
        .values()
        .filter(|link| {
            link.up
                && link.overlay
                && !link.loopback
                && !is_miocube_interface_name(&link.name)
        })
    {
        let mut v4_subnets = Vec::new();
        let mut v6_subnets = Vec::new();

        // Collect genuine configured subnet prefixes (< /32 for IPv4, < /128 for IPv6)
        // from both interface addresses and routing table entries. Single-host /32 and
        // /128 routes in `link.routes` (e.g. per-peer Tailscale /32 routes or Windows
        // PMTU/neighbor /128 cache entries for MioCube's own ULA VIPs) are excluded.
        for (ip, len) in link
            .addresses
            .iter()
            .copied()
            .chain(link.routes.iter().map(|r| (r.ip, r.len)))
        {
            if len == 0 || is_non_unicast_or_link_local(ip) || is_host_route_prefix(ip, len) {
                continue;
            }
            match ip {
                IpAddr::V4(v4) => {
                    if let Ok(cidr) = Ipv4Cidr::new(v4, len) {
                        v4_subnets.push(cidr);
                        results.insert((link.name.clone(), IpAddr::V4(cidr.addr()), len));
                    }
                }
                IpAddr::V6(v6) => {
                    if let Ok(cidr) = Ipv6Cidr::new(v6, len) {
                        v6_subnets.push(cidr);
                        results.insert((link.name.clone(), IpAddr::V6(cidr.addr()), len));
                    }
                }
            }
        }

        // Preserve a foreign overlay's own /32 or /128 local interface address only when
        // it is not already covered by a broader subnet on the same link and is not a
        // MioCube own-ULA address.
        for &(ip, len) in &link.addresses {
            if !is_host_route_prefix(ip, len) || is_non_unicast_or_link_local(ip) {
                continue;
            }
            match ip {
                IpAddr::V4(v4) => {
                    if !v4_subnets.iter().any(|cidr| cidr.contains_ip(v4)) {
                        results.insert((link.name.clone(), IpAddr::V4(v4), 32));
                    }
                }
                IpAddr::V6(v6) => {
                    if !iroh::address_scope::is_excluded_virtual_ip(IpAddr::V6(v6))
                        && !v6_subnets.iter().any(|cidr| cidr.contains_ip(v6))
                    {
                        results.insert((link.name.clone(), IpAddr::V6(v6), 128));
                    }
                }
            }
        }
    }
    results.into_iter().collect()
}

#[derive(Default)]
struct AppliedConfig {
    addresses: TunAddressConfig,
    routes: BTreeSet<TunRoute>,
}

impl AppliedConfig {
    fn replace_addresses(
        &mut self,
        next: TunAddressConfig,
        mut change: impl FnMut(IpAddr, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        fn replace<A: Copy + Eq + Into<IpAddr>>(
            old: &mut Option<A>,
            next: Option<A>,
            change: &mut impl FnMut(IpAddr, bool) -> io::Result<()>,
        ) -> io::Result<()> {
            if *old != next {
                if let Some(address) = *old {
                    change(address.into(), false)?;
                    *old = None;
                }
                if let Some(address) = next {
                    change(address.into(), true)?;
                    *old = next;
                }
            }
            Ok(())
        }

        let v4 = replace(&mut self.addresses.ipv4, next.ipv4, &mut change);
        let v6 = replace(&mut self.addresses.ipv6, next.ipv6, &mut change);
        v4.and(v6)
    }

    fn replace_routes(
        &mut self,
        desired: &BTreeSet<TunRoute>,
        mut change: impl FnMut(&TunRoute, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let to_remove = self.routes.difference(desired).cloned().collect::<Vec<_>>();
        let to_add = desired
            .difference(&self.routes)
            .cloned()
            .collect::<Vec<_>>();
        let mut result = Ok(());
        for route in to_remove {
            let removed = change(&route, false);
            if removed.is_ok() {
                self.routes.remove(&route);
            }
            result = result.and(removed);
        }
        result?;
        for route in to_add {
            change(&route, true)?;
            self.routes.insert(route);
        }
        Ok(())
    }
}

/// An in-process TUN with no OS privileges. Packet directions are named from the
/// viewpoint of the simulated host: the controller injects outbound IP and receives inbound IP.
pub struct InMemoryTun {
    identity: TunIdentity,
    shared: Arc<MemoryTun>,
    #[cfg(test)]
    pub(super) before_routes: Mutex<Option<Box<dyn FnOnce() -> io::Result<()> + Send>>>,
    #[cfg(test)]
    pub(super) fail_next_close: AtomicBool,
}

/// Test assembly only. Wrappers can supply the simulated host separately
/// from their packet I/O and route configuration behavior.
#[cfg(any(test, feature = "miocube-test-hooks"))]
pub trait TestTun: TunDriver {
    fn simulated_host(&self) -> &InMemoryTun;
}

#[cfg(any(test, feature = "miocube-test-hooks"))]
impl TestTun for InMemoryTun {
    fn simulated_host(&self) -> &InMemoryTun {
        self
    }
}

pub struct InMemoryTunController {
    shared: Arc<MemoryTun>,
}

struct MemoryTun {
    state: Mutex<Option<MemoryState>>,
    outbound_ready: Notify,
    inbound_ready: Notify,
    physical_precedence: AtomicBool,
    interfaces: Arc<Mutex<Vec<ExitCandidate>>>,
}

struct MemoryState {
    roaming: watch::Sender<u64>,
    applied: AppliedConfig,
    outbound: VecDeque<Vec<u8>>,
    inbound: VecDeque<Vec<u8>>,
}

enum Direction {
    Outbound,
    Inbound,
}

impl MemoryTun {
    fn send(&self, direction: Direction, packet: Vec<u8>) -> io::Result<()> {
        let ready = {
            let mut state = self.state.lock().unwrap();
            let state = state.as_mut().ok_or_else(closed)?;
            let (queue, ready) = match direction {
                Direction::Outbound => (&mut state.outbound, &self.outbound_ready),
                Direction::Inbound => (&mut state.inbound, &self.inbound_ready),
            };
            queue.push_back(packet);
            ready
        };
        ready.notify_waiters();
        Ok(())
    }

    async fn receive(&self, direction: Direction) -> Option<Vec<u8>> {
        let ready = match direction {
            Direction::Outbound => &self.outbound_ready,
            Direction::Inbound => &self.inbound_ready,
        };
        loop {
            // notify_waiters also wakes a Notified created before the queue
            // check but not yet polled. No packet or close wakeup can be lost.
            let notified = ready.notified();
            {
                let mut state = self.state.lock().unwrap();
                let state = state.as_mut()?;
                let packet = match direction {
                    Direction::Outbound => state.outbound.pop_front(),
                    Direction::Inbound => state.inbound.pop_front(),
                };
                if packet.is_some() {
                    return packet;
                }
            }
            notified.await;
        }
    }

    fn close(&self) {
        *self.state.lock().unwrap() = None;
        self.outbound_ready.notify_waiters();
        self.inbound_ready.notify_waiters();
    }
}

impl InMemoryTun {
    pub fn new(config: TunConfig) -> (Self, InMemoryTunController) {
        let shared = Arc::new(MemoryTun {
            state: Mutex::new(Some(MemoryState {
                roaming: watch::channel(0).0,
                applied: AppliedConfig::default(),
                outbound: VecDeque::new(),
                inbound: VecDeque::new(),
            })),
            outbound_ready: Notify::new(),
            inbound_ready: Notify::new(),
            physical_precedence: AtomicBool::new(true),
            interfaces: Arc::default(),
        });
        (
            Self {
                identity: TunIdentity {
                    name: config.interface_name,
                    index: 0,
                    mtu: config.mtu,
                },
                shared: shared.clone(),
                #[cfg(test)]
                before_routes: Mutex::default(),
                #[cfg(test)]
                fail_next_close: AtomicBool::new(false),
            },
            InMemoryTunController { shared },
        )
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(super) fn interfaces(&self) -> Arc<Mutex<Vec<ExitCandidate>>> {
        self.shared.interfaces.clone()
    }

    pub fn set_guarantees_physical_precedence(&self, guarantees: bool) {
        self.shared
            .physical_precedence
            .store(guarantees, Ordering::Relaxed);
    }
}

impl InMemoryTunController {
    pub fn inject_outbound(&self, packet: Vec<u8>) -> io::Result<()> {
        self.shared.send(Direction::Outbound, packet)
    }

    pub async fn recv_inbound(&self) -> Option<Vec<u8>> {
        self.shared.receive(Direction::Inbound).await
    }

    pub fn configured_addresses(&self) -> TunAddressConfig {
        self.shared
            .state
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.applied.addresses.clone())
            .unwrap_or_default()
    }

    /// Inspect addresses and installed destinations from the same submission.
    pub fn installed_config(&self) -> (TunAddressConfig, Vec<TunRoute>) {
        let state = self.shared.state.lock().unwrap();
        let Some(state) = state.as_ref() else {
            return Default::default();
        };
        (
            state.applied.addresses.clone(),
            state.applied.routes.iter().cloned().collect(),
        )
    }

    pub fn installed_routes(&self) -> Vec<TunRoute> {
        self.shared
            .state
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.applied.routes.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_physical_subnets(&self, subnets: Vec<PhysicalSubnetInfo>) -> io::Result<()> {
        self.set_exit_candidates(subnets.into_iter().map(Into::into).collect())
    }

    pub fn set_exit_candidates(&self, subnets: Vec<ExitCandidate>) -> io::Result<()> {
        let roaming = {
            let mut state = self.shared.state.lock().unwrap();
            let state = state.as_mut().ok_or_else(closed)?;
            *self.shared.interfaces.lock().unwrap() = subnets;
            state.roaming.clone()
        };
        bump_roaming(&roaming);
        Ok(())
    }

    pub fn is_open(&self) -> bool {
        self.shared.state.lock().unwrap().is_some()
    }

    pub fn is_closed(&self) -> bool {
        !self.is_open()
    }
}

impl TunDriver for InMemoryTun {
    fn is_active(&self) -> bool {
        self.shared.state.lock().unwrap().is_some()
    }

    fn identity(&self) -> TunIdentity {
        self.identity.clone()
    }

    fn read_packet<'a>(&'a self) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        Box::pin(async move {
            self.shared
                .receive(Direction::Outbound)
                .await
                .ok_or_else(closed)
        })
    }

    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move { self.shared.send(Direction::Inbound, packet.to_vec()) })
    }

    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
        Box::pin(async move {
            let mut state = self.shared.state.lock().unwrap();
            let applied = &mut state.as_mut().ok_or_else(closed)?.applied;
            let routes = validated_routes(
                &desired.routes,
                cfg!(any(windows, target_os = "android")) || !self.guarantees_physical_precedence(),
            )?;
            applied.replace_addresses(desired.addresses, |_, _| Ok(()))?;
            #[cfg(test)]
            if let Some(interrupt) = self.before_routes.lock().unwrap().take() {
                interrupt()?;
            }
            applied.replace_routes(&routes, |_, _| Ok(()))?;
            Ok(TunApplied {
                identity: self.identity(),
                active: true,
                lease_generation: None,
            })
        })
    }

    fn host_network_inventory(&self) -> Result<HostNetworkInventory, TunError> {
        let state = self.shared.state.lock().unwrap();
        state.as_ref().ok_or_else(closed)?;
        let physical = self.shared.interfaces.lock().unwrap();
        Ok(HostNetworkInventory {
            physical_subnets: physical.clone(),
            physical_prefixes: physical
                .iter()
                .map(|s| TunRoute::V4(s.physical.cidr))
                .collect(),
            overlay_prefixes: Vec::new(),
            local_ips: physical
                .iter()
                .map(|s| IpAddr::V4(s.physical.local_ip))
                .collect(),
        })
    }

    fn guarantees_physical_precedence(&self) -> bool {
        self.shared.physical_precedence.load(Ordering::Relaxed)
    }

    fn subscribe_roaming(&self) -> Option<watch::Receiver<u64>> {
        Some(
            self.shared
                .state
                .lock()
                .unwrap()
                .as_ref()?
                .roaming
                .subscribe(),
        )
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            #[cfg(test)]
            if self.fail_next_close.swap(false, Ordering::Relaxed) {
                return Err(io::Error::other("simulated TUN cleanup failure"));
            }
            self.shared.close();
            Ok(())
        })
    }
}

impl Drop for InMemoryTun {
    fn drop(&mut self) {
        self.shared.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_description_recognizes_vpns_without_excluding_lan_adapters() {
        for description in [
            "Cisco AnyConnect Secure Mobility Client Virtual Miniport Adapter for Windows x64",
            "OpenConnect Tunnel",
            "WireGuard Tunnel",
            "Tailscale Tunnel",
            "OpenVPN Data Channel Offload",
            "TAP-Windows Adapter V9",
            "Wintun Userspace Tunnel",
            "ZeroTier Virtual Port",
            "NordLynx Tunnel",
            "Mullvad VPN",
            "Cloudflare WARP Interface Tunnel",
            "Fortinet Virtual Ethernet Adapter",
            "Palo Alto Networks Virtual Ethernet Adapter",
            "GlobalProtect Virtual Adapter",
            "Juniper Networks Virtual Adapter",
            "Pulse Secure Virtual Adapter",
        ] {
            assert!(overlay_description(description), "{description}");
        }

        for description in [
            "vEthernet",
            "Hyper-V Virtual Ethernet Adapter",
            "Realtek RTL8852AE Wi-Fi 6 802.11ax PCIe Adapter",
        ] {
            assert!(!overlay_description(description), "{description}");
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn platform_exit_requires_a_real_interface_and_source_without_opening_a_tun() {
        use crate::virtual_network::lan_forward::{LanInterfaceBinding, probe_binding};

        // Use the OS loopback device only to exercise the platform socket
        // binding code. Loopback must never appear in the publication list.
        let links = platform_links().unwrap();
        let link = links
            .values()
            .find(|link| {
                link.loopback
                    && link
                        .addresses
                        .iter()
                        .any(|(ip, _)| *ip == IpAddr::V4(Ipv4Addr::LOCALHOST))
            })
            .unwrap();
        assert!(
            physical_subnets(&links)
                .iter()
                .all(|p| p.interface_index != link.index)
        );
        let mut pin = LanInterfaceBinding {
            interface_name: link.name.clone(),
            interface_index: link.index,
            local_ip: Ipv4Addr::LOCALHOST,
            subnet: "127.0.0.0/8".parse().unwrap(),
            android: None,
        };
        probe_binding(&pin).unwrap();
        pin.interface_index = 0;
        assert!(probe_binding(&pin).is_err());
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn physical_prefixes_include_gateway_routes_and_keep_overlays_separate() {
        let lan_ip = Ipv4Addr::new(192, 168, 63, 2);
        let gateway_route = Ipv4Addr::new(172, 20, 0, 0);
        let lan = HostInterface {
            name: "eth0".into(),
            index: 1,
            up: true,
            addresses: vec![(lan_ip.into(), 24)],
            routes: vec![
                HostRoute {
                    ip: gateway_route.into(),
                    len: 16,
                    on_link: false,
                    metric: 10,
                },
                HostRoute {
                    ip: "2001:db8:20::".parse().unwrap(),
                    len: 64,
                    on_link: false,
                    metric: 12,
                },
                HostRoute {
                    ip: Ipv4Addr::UNSPECIFIED.into(),
                    len: 0,
                    on_link: false,
                    metric: 0,
                },
            ],
            ..HostInterface::default()
        };
        let tailscale = HostInterface {
            name: "tailscale0".into(),
            index: 2,
            up: true,
            overlay: true,
            addresses: vec![("100.99.0.2".parse().unwrap(), 10)],
            ..HostInterface::default()
        };
        let interfaces = HostInterfaces::from([(1, lan), (2, tailscale)]);
        let v4 = Ipv4Cidr::new(gateway_route, 16).unwrap();
        let exits = physical_subnets(&interfaces);
        let inventory = inventory_from_links(interfaces);
        let prefixes = inventory.physical_prefixes;
        assert_eq!(prefixes.len(), 3);
        assert!(prefixes.contains(&TunRoute::V4(Ipv4Cidr::new(lan_ip, 24).unwrap())));
        assert!(prefixes.contains(&TunRoute::V4(v4)));
        assert!(prefixes.contains(&TunRoute::V6("2001:db8:20::/64".parse().unwrap())));
        assert!(exits.iter().any(|entry| entry.cidr == v4
            && entry.local_ip == lan_ip
            && !entry.on_link
            && entry.metric == 10));
        assert_eq!(
            inventory.local_ips,
            [IpAddr::V4(Ipv4Addr::new(100, 99, 0, 2)), IpAddr::V4(lan_ip)]
        );
        assert_eq!(
            inventory.overlay_prefixes,
            [("tailscale0".into(), "100.64.0.0".parse().unwrap(), 10)],
        );
    }

    #[test]
    fn route_purpose_controls_batch_admission() {
        let v4 = "192.0.2.1/32".parse().unwrap();
        let host = TunRouteIntent::L1PeerHost(TunRoute::V4(v4));
        assert!(validated_routes(std::slice::from_ref(&host), true).is_ok());
        let mixed = [host, TunRouteIntent::L3BareSubnet(v4)];
        assert!(validated_routes(&mixed, false).is_ok());
        assert!(validated_routes(&mixed, true).is_err());
        for windows in [false, true] {
            for invalid in [
                TunRouteIntent::L3BareSubnet("0.0.0.0/0".parse().unwrap()),
                TunRouteIntent::L3Via6Subnet("::/0".parse().unwrap()),
                TunRouteIntent::L1PeerHost(TunRoute::V6("2001:db8::/64".parse().unwrap())),
            ] {
                assert!(validated_routes(&[invalid], windows).is_err());
            }
        }
    }

    #[test]
    fn inventory_errors_distinguish_retry_from_permission_failure() {
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::TimedOut] {
            assert!(matches!(
                TunError::from(io::Error::from(kind)),
                TunError::InventoryTransient(_)
            ));
        }
        assert!(matches!(
            TunError::from(io::Error::from(io::ErrorKind::PermissionDenied)),
            TunError::InventoryFatal(_)
        ));
    }

    fn pool() -> VirtualNetworkPool {
        VirtualNetworkPool {
            ipv4: "100.64.0.0/10".parse().unwrap(),
            ipv6_ula: "fd00::/48".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn route_only_and_repeated_targets_preserve_the_interface_and_addresses() {
        let (tun, host) = InMemoryTun::new(TunConfig::default());
        let driver: &dyn TunDriver = &tun;
        let mut desired = TunDesired {
            addresses: TunAddressConfig {
                ipv4: Some("100.64.0.1".parse().unwrap()),
                ipv6: None,
            },
            routes: Vec::new(),
            pool: pool(),
        };
        let initial = driver.apply_config(desired.clone()).await.unwrap();
        let peer = TunRoute::V4("100.64.0.2/32".parse().unwrap());
        desired
            .routes
            .push(TunRouteIntent::L1PeerHost(peer.clone()));
        for _ in 0..2 {
            assert_eq!(driver.apply_config(desired.clone()).await.unwrap(), initial);
            assert_eq!(
                host.installed_config(),
                (desired.addresses.clone(), vec![peer.clone()])
            );
        }

        // Validate the entire target before replacing even the first address.
        let mut invalid = desired.clone();
        invalid.addresses.ipv4 = Some("100.64.0.3".parse().unwrap());
        invalid
            .routes
            .push(TunRouteIntent::L3BareSubnet("0.0.0.0/0".parse().unwrap()));
        assert_eq!(
            driver.apply_config(invalid).await.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            host.installed_config(),
            (desired.addresses.clone(), vec![peer])
        );
        desired.routes.clear();
        driver.apply_config(desired.clone()).await.unwrap();
        assert_eq!(host.installed_config(), (desired.addresses.clone(), vec![]));

        driver.close().await.unwrap();
        let (replacement, next_host) = InMemoryTun::new(TunConfig::default());
        replacement.apply_config(desired.clone()).await.unwrap();
        driver.close().await.unwrap();
        assert!(next_host.is_open());
        assert_eq!(next_host.configured_addresses(), desired.addresses);
        assert_eq!(
            driver.apply_config(desired).await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn partial_install_and_cleanup_retry_only_touch_outstanding_routes() {
        let mut applied = AppliedConfig::default();
        let first = TunRoute::V4("100.64.0.2/32".parse().unwrap());
        let second = TunRoute::V4("100.64.0.3/32".parse().unwrap());
        let failed = TunRoute::V6("fd00::4/128".parse().unwrap());
        let target = BTreeSet::from([first.clone(), second.clone(), failed.clone()]);
        let result = applied.replace_routes(&target, |route, add| {
            assert!(add);
            if route == &failed {
                return Err(io::Error::other("install failed"));
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(applied.routes, BTreeSet::from([first.clone(), second]));

        let empty = BTreeSet::new();
        let result = applied.replace_routes(&empty, |route, add| {
            assert!(!add);
            assert_ne!(route, &failed);
            if route == &first {
                return Err(io::Error::other("close failed"));
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(applied.routes, BTreeSet::from([first.clone()]));
        applied
            .replace_routes(&empty, |route, add| {
                assert!(!add);
                assert_eq!(route, &first);
                Ok(())
            })
            .unwrap();
        assert!(applied.routes.is_empty());
    }

    #[tokio::test]
    async fn memory_driver_exchanges_packets_and_releases_state_on_close() {
        let (tun, host) = InMemoryTun::new(TunConfig::default());
        assert!(tun.guarantees_physical_precedence());
        tun.set_guarantees_physical_precedence(false);
        assert!(!tun.guarantees_physical_precedence());
        assert!(host.is_open());
        let mut roaming = tun.subscribe_roaming().unwrap();
        let ip = Ipv4Addr::new(192, 168, 1, 23);
        let cidr = Ipv4Cidr::new(ip, 24).unwrap();
        let physical = PhysicalSubnetInfo {
            cidr,
            interface_name: "test-lan".into(),
            interface_index: 42,
            local_ip: ip,
            on_link: true,
            metric: 0,
        };
        host.set_physical_subnets(vec![physical.clone()]).unwrap();
        roaming.changed().await.unwrap();
        assert_eq!(*roaming.borrow_and_update(), 1);
        let snapshot = tun.host_network_inventory().unwrap();
        assert_eq!(
            *tun.interfaces().lock().unwrap(),
            [ExitCandidate::from(physical)]
        );
        assert_eq!(snapshot.physical_prefixes, [TunRoute::V4(cidr)]);
        assert_eq!(snapshot.local_ips, [IpAddr::V4(ip)]);
        assert!(snapshot.overlay_prefixes.is_empty());

        let addresses = TunAddressConfig {
            ipv4: Some(Ipv4Addr::new(100, 64, 0, 1)),
            ipv6: Some("fd00::1".parse().unwrap()),
        };
        let route = TunRouteIntent::L1PeerHost(TunRoute::V4(Ipv4Cidr::new(ip, 32).unwrap()));
        let applied = tun
            .apply_config(TunDesired {
                addresses: addresses.clone(),
                routes: vec![route.clone(), route],
                pool: pool(),
            })
            .await
            .unwrap();
        assert_eq!(applied.identity, tun.identity());
        assert!(applied.active);
        assert_eq!(host.configured_addresses(), addresses);
        assert_eq!(
            host.installed_routes(),
            vec![TunRoute::V4(Ipv4Cidr::new(ip, 32).unwrap())]
        );

        host.inject_outbound(vec![0x45, 0, 1]).unwrap();
        assert_eq!(tun.read_packet().await.unwrap(), vec![0x45, 0, 1]);
        tun.write_packet(&[0x60, 0, 2]).await.unwrap();
        assert_eq!(host.recv_inbound().await.unwrap(), vec![0x60, 0, 2]);

        let (pending_read, pending_delivery, closed_result) =
            tokio::join!(biased; tun.read_packet(), host.recv_inbound(), tun.close());
        closed_result.unwrap();
        assert_eq!(pending_read.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(pending_delivery.is_none());
        assert!(host.is_closed());
        assert!(matches!(
            tun.host_network_inventory(),
            Err(TunError::InventoryFatal(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(host.installed_routes().is_empty());
        assert_eq!(host.configured_addresses(), TunAddressConfig::default());
        assert_eq!(
            host.inject_outbound(vec![0x45]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(roaming.changed().await.is_err());
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn overlay_prefixes_filter_own_ula_host_routes_peer_host_noise_and_own_adapter() {
        use iroh::address_scope::{
            VirtualNetworkExclusionSpec, register_virtual_network_exclusion,
        };

        let own_ula: Ipv6Cidr = "fd39:5434:ddb1::/48".parse().unwrap();
        let _guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            interface_names: vec!["MioCube".into()],
            interface_indices: vec![99],
            ipv4_cidrs: vec![("100.64.0.0".parse().unwrap(), 10)],
            ipv6_cidrs: vec![(own_ula.addr(), own_ula.prefix_len())],
        });

        let own_adapter = HostInterface {
            name: "MioCube".into(),
            index: 99,
            up: true,
            overlay: true,
            addresses: vec![
                ("100.64.0.1".parse().unwrap(), 10),
                ("fd39:5434:ddb1::1".parse().unwrap(), 48),
            ],
            ..HostInterface::default()
        };
        let default_vpn = HostInterface {
            name: "Ethernet 2".into(),
            index: 12,
            up: true,
            overlay: true,
            addresses: vec![
                ("198.18.0.1".parse().unwrap(), 30),
                ("fe80::1".parse().unwrap(), 64),
                ("fd39:5434:ddb1::9999".parse().unwrap(), 128),
            ],
            routes: vec![
                // Windows dynamic/PMTU /128 entries for MioCube's own ULA peer VIPs.
                HostRoute {
                    ip: "fd39:5434:ddb1::2d14:21c8:bfba:8744".parse().unwrap(),
                    len: 128,
                    on_link: true,
                    metric: 10,
                },
                HostRoute {
                    ip: "fd39:5434:ddb1::36be:1111:2222:3333".parse().unwrap(),
                    len: 128,
                    on_link: true,
                    metric: 10,
                },
                // Multicast & link-local noise must also be dropped.
                HostRoute {
                    ip: "ff02::1".parse().unwrap(),
                    len: 128,
                    on_link: true,
                    metric: 1,
                },
                HostRoute {
                    ip: "224.0.0.0".parse().unwrap(),
                    len: 4,
                    on_link: true,
                    metric: 1,
                },
            ],
            ..HostInterface::default()
        };
        let tailscale_peers_only = HostInterface {
            name: "Tailscale".into(),
            index: 15,
            up: true,
            overlay: true,
            addresses: vec![("100.77.1.2".parse().unwrap(), 32)],
            routes: vec![
                // Genuine subnet route covers the local /32 address and per-peer /32 routes.
                HostRoute {
                    ip: "100.64.0.0".parse().unwrap(),
                    len: 10,
                    on_link: true,
                    metric: 5,
                },
                HostRoute {
                    ip: "100.64.1.10".parse().unwrap(),
                    len: 32,
                    on_link: true,
                    metric: 5,
                },
                HostRoute {
                    ip: "100.125.9.8".parse().unwrap(),
                    len: 32,
                    on_link: true,
                    metric: 5,
                },
            ],
            ..HostInterface::default()
        };
        let conflicting_vpn = HostInterface {
            name: "CorpVPN".into(),
            index: 16,
            up: true,
            overlay: true,
            routes: vec![HostRoute {
                ip: "fd39:5434:ddb1:1::".parse().unwrap(),
                len: 64,
                on_link: false,
                metric: 20,
            }],
            ..HostInterface::default()
        };

        let interfaces = HostInterfaces::from([
            (99, own_adapter),
            (12, default_vpn),
            (15, tailscale_peers_only),
            (16, conflicting_vpn),
        ]);
        let prefixes = overlay_interface_prefixes(&interfaces);

        // Own adapter, own-ULA /128 host routes, multicast/link-local, and /32 peer noise are absent.
        assert!(!prefixes.iter().any(|(name, _, _)| name == "MioCube"));
        assert!(
            !prefixes
                .iter()
                .any(|(name, _, len)| name == "Ethernet 2" && *len == 128)
        );
        assert!(
            !prefixes
                .iter()
                .any(|(name, _, len)| name == "Tailscale" && *len == 32)
        );

        // Genuine configured overlay subnets remain intact for conflict detection.
        assert_eq!(
            prefixes,
            vec![
                ("CorpVPN".into(), "fd39:5434:ddb1:1::".parse().unwrap(), 64),
                ("Ethernet 2".into(), "198.18.0.0".parse().unwrap(), 30),
                ("Tailscale".into(), "100.64.0.0".parse().unwrap(), 10),
            ]
        );
    }

    #[test]
    fn transient_windows_route_filter_rejects_dynamic_host_cache_but_keeps_subnets() {
        let ula_host: IpAddr = "fd39:5434:ddb1::2d14:21c8:bfba:8744".parse().unwrap();
        let v4_host: IpAddr = "100.64.0.5".parse().unwrap();
        let v4_subnet: IpAddr = "100.64.0.0".parse().unwrap();
        let v6_subnet: IpAddr = "fd39:5434:ddb1::".parse().unwrap();

        // ICMP redirect routes are always transient regardless of prefix length.
        assert!(is_transient_windows_route(
            ula_host,
            128,
            4,
            0,
            u32::MAX,
            true,
            false
        ));
        assert!(is_transient_windows_route(
            v4_subnet,
            24,
            4,
            0,
            u32::MAX,
            true,
            false
        ));

        // Finite-lifetime, local, autoconfigured, or RA-origin /128 & /32 host routes are transient.
        assert!(is_transient_windows_route(
            ula_host, 128, 3, 0, 3600, false, false
        ));
        assert!(is_transient_windows_route(
            ula_host,
            128,
            2,
            0,
            u32::MAX,
            true,
            false
        ));
        assert!(is_transient_windows_route(
            v4_host,
            32,
            3,
            1,
            u32::MAX,
            true,
            false
        ));
        assert!(is_transient_windows_route(
            ula_host,
            128,
            3,
            0,
            u32::MAX,
            true,
            true
        ));

        // Static configured subnets and DHCP/RA subnets with finite lifetimes are preserved.
        assert!(!is_transient_windows_route(
            v4_subnet,
            10,
            3,
            0,
            u32::MAX,
            true,
            false
        ));
        assert!(!is_transient_windows_route(
            v6_subnet, 64, 3, 3, 1800, false, true
        ));
        assert!(!is_transient_windows_route(
            v4_host,
            32,
            3,
            0,
            u32::MAX,
            true,
            false
        ));
    }
}

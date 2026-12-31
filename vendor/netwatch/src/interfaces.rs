//! Contains helpers for looking up system network interfaces.
//!
//! The public interface types have the same shape on every
//! platform. The platform-specific work of enumerating interfaces, finding the
//! default route, and locating the home router lives in the submodules below,
//! each reached through the cfg-selected `platform` alias. Conversion from the
//! `netdev` crate is confined to the `netdev_impl` module.

use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, Ipv4Addr},
};

pub use ipnet::{Ipv4Net, Ipv6Net};
use n0_future::time::Instant;

pub use crate::address_scope::{
    AddressScope, InterfaceKind, InterfaceSpec, LocalCandidate, VirtualNetworkExclusionGuard,
    VirtualNetworkExclusionSpec, candidate_priority_key, classify_ip_scope, is_advertisable_ip,
    is_excluded_virtual_interface, is_excluded_virtual_interface_name, is_excluded_virtual_ip,
    is_link_local_ipv6_route_mismatch, register_virtual_network_exclusion, socket_addr_scope_rank,
    sort_socket_addrs_by_scope, virtual_network_exclusion_epoch,
    watch_virtual_network_exclusion_epoch,
};
use crate::ip::{LocalAddresses, is_link_local};

// Each platform module provides the same three entry points, reached through
// the `platform` alias: `get_state()`, `default_route()` and `home_router()`.
// The `netdev`-capable modules share enumeration via `netdev_impl`.
#[cfg(netdev)]
mod netdev_impl;

#[cfg(bsd)]
pub(super) mod bsd;
#[cfg(illumos)]
mod illumos;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(posix_minimal)]
mod posix_minimal;
#[cfg(wasm_browser)]
mod wasm_browser;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(bsd)]
use self::bsd as platform;
#[cfg(illumos)]
use self::illumos as platform;
#[cfg(any(target_os = "linux", target_os = "android"))]
use self::linux as platform;
#[cfg(posix_minimal)]
use self::posix_minimal as platform;
#[cfg(wasm_browser)]
use self::wasm_browser as platform;
#[cfg(target_os = "windows")]
use self::windows as platform;

/// The interface flag bit indicating that an interface is up.
///
/// Matches the POSIX `IFF_UP` value. On platforms that do not expose BSD-style
/// interface flags it is derived from the platform's notion of "up".
const IFF_UP: u32 = 0x1;
/// POSIX `IFF_RUNNING` flag indicating carrier / operational readiness.
const IFF_RUNNING: u32 = 0x40;
/// Internal flag bit outside OS `IFF_*` ranges recording that the OS reported
/// a real (non-tunnel, non-loopback, non-excluded) LAN gateway on this interface.
const MIOCUBE_IFF_LAN_GATEWAY: u32 = 1 << 31;

/// State flags for a single IPv6 address.
///
/// Hand-kept mirror of netdev's `Ipv6AddrFlags`, so the `interfaces` API is
/// identical on platforms built without `netdev` (e.g. esp-idf). All fields
/// default to `false` when the platform does not provide the information.
///
/// Flags are collected from platform-specific sources:
///
/// - **Linux/Android**: netlink `IFA_FLAGS` attribute (`IFA_F_*` from [`<linux/if_addr.h>`])
/// - **macOS/iOS/FreeBSD/OpenBSD/NetBSD**: `SIOCGIFAFLAG_IN6` ioctl (`IN6_IFF_*`)
/// - **Windows**: `NL_DAD_STATE` and `NL_SUFFIX_ORIGIN` from `IP_ADAPTER_UNICAST_ADDRESS`
///
/// [`<linux/if_addr.h>`]: https://github.com/torvalds/linux/blob/master/include/uapi/linux/if_addr.h
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Ipv6AddrFlags {
    /// The address's preferred lifetime has expired.
    ///
    /// It stays valid for existing connections, but new connections should
    /// prefer another address.
    ///
    /// Sourced from `IFA_F_DEPRECATED` (Linux), `IN6_IFF_DEPRECATED` (BSD and
    /// macOS), or `IpDadStateDeprecated` (Windows).
    pub deprecated: bool,
    /// The address is a privacy address with a randomized interface identifier.
    ///
    /// Generated per [RFC 4941] to limit tracking, rather than derived from the
    /// interface's MAC address.
    ///
    /// Sourced from `IFA_F_TEMPORARY` (Linux), `IN6_IFF_TEMPORARY` (BSD and
    /// macOS), or `IpSuffixOriginRandom` (Windows).
    ///
    /// [RFC 4941]: https://datatracker.ietf.org/doc/html/rfc4941
    pub temporary: bool,
    /// The address is undergoing duplicate address detection.
    ///
    /// It is not yet usable: [duplicate address detection][dad] is still
    /// verifying that no other node on the link claims it.
    ///
    /// Sourced from `IFA_F_TENTATIVE` (Linux), `IN6_IFF_TENTATIVE` (BSD and
    /// macOS), or `IpDadStateTentative` (Windows).
    ///
    /// [dad]: https://datatracker.ietf.org/doc/html/rfc4862#section-5.4
    pub tentative: bool,
    /// Duplicate address detection found this address already in use.
    ///
    /// The address failed [duplicate address detection][dad]: another node on
    /// the link is already using it, so the kernel never assigned it and it
    /// cannot be used. This is the terminal counterpart to `tentative`, which
    /// marks detection still in progress.
    ///
    /// Sourced from `IFA_F_DADFAILED` (Linux), `IN6_IFF_DUPLICATED` (BSD and
    /// macOS), or `IpDadStateDuplicate` (Windows).
    ///
    /// [dad]: https://datatracker.ietf.org/doc/html/rfc4862#section-5.4
    pub duplicated: bool,
    /// The address was configured manually rather than via SLAAC.
    ///
    /// A permanent address does not expire, unlike one obtained through
    /// stateless address autoconfiguration.
    ///
    /// Sourced from `IFA_F_PERMANENT` (Linux). Not reported on BSD or Windows,
    /// where it is always `false`.
    pub permanent: bool,
}

/// An IP network on one of the machine's interfaces, either IPv4 or IPv6.
#[derive(Clone, Debug)]
pub enum IpNet {
    /// An IPv4 network.
    V4(Ipv4Net),
    /// An IPv6 network.
    V6 {
        /// The address and its network prefix.
        net: Ipv6Net,
        /// Scope ID identifying the zone of a scoped address.
        ///
        /// Holds the interface index for a link-local address, and is zero when
        /// the address is unscoped.
        scope_id: u32,
        /// Per-address state flags as reported by the OS.
        flags: Ipv6AddrFlags,
    },
}

impl PartialEq for IpNet {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (IpNet::V4(a), IpNet::V4(b)) => {
                a.addr() == b.addr()
                    && a.prefix_len() == b.prefix_len()
                    && a.netmask() == b.netmask()
            }
            (
                IpNet::V6 {
                    net: net_a,
                    scope_id: scope_id_a,
                    flags: flags_a,
                },
                IpNet::V6 {
                    net: net_b,
                    scope_id: scope_id_b,
                    flags: flags_b,
                },
            ) => {
                net_a.addr() == net_b.addr()
                    && net_a.prefix_len() == net_b.prefix_len()
                    && net_a.netmask() == net_b.netmask()
                    && scope_id_a == scope_id_b
                    && flags_a == flags_b
            }
            _ => false,
        }
    }
}
impl Eq for IpNet {}

impl IpNet {
    /// The IP address of this structure.
    pub fn addr(&self) -> IpAddr {
        match self {
            IpNet::V4(a) => IpAddr::V4(a.addr()),
            IpNet::V6 { net, .. } => IpAddr::V6(net.addr()),
        }
    }
}

/// Represents a network interface.
#[derive(Debug, Clone, derive_more::Display)]
#[display("{index}. {name} up={} kind={kind:?} addrs={addrs:?}", self.is_up())]
pub struct Interface {
    /// The interface name, such as `eth0` or `en0`.
    name: String,
    /// Human-readable interface name when provided by the OS (e.g. Windows `Wi-Fi`, `vEthernet (WSL)`).
    friendly_name: Option<String>,
    /// Adapter driver / device description when provided by the OS.
    description: Option<String>,
    /// The OS-assigned interface index.
    index: u32,
    /// BSD-style interface flags.
    ///
    /// On platforms without real interface flags this carries only [`IFF_UP`],
    /// derived from the platform's notion of "up".
    flags: u32,
    /// The interface's hardware (MAC) address, if it has one.
    mac_addr: Option<[u8; 6]>,
    /// The IP networks assigned to the interface.
    addrs: Vec<IpNet>,
    /// Classified interface role (`Regular`, `Tunnel`, `VirtualBridge`).
    kind: InterfaceKind,
    /// Whether the platform explicitly marked this interface as carrying a default gateway.
    is_default_route: bool,
}

impl PartialEq for Interface {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index
            && self.name == other.name
            && self.friendly_name == other.friendly_name
            && self.description == other.description
            && self.flags == other.flags
            && self.mac_addr == other.mac_addr
            && self.kind == other.kind
            && self.is_default_route == other.is_default_route
    }
}

impl Eq for Interface {}

impl Interface {
    /// Constructs an [`Interface`] from an [`InterfaceSpec`], normalizing `kind` through
    /// the single classification source of truth.
    pub fn from_spec(spec: InterfaceSpec) -> Self {
        let mut kind = InterfaceKind::classify(
            spec.kind,
            &spec.name,
            spec.friendly_name.as_deref(),
            spec.description.as_deref(),
        );
        if kind == InterfaceKind::Regular && has_only_host_scoped_overlay_addrs(&spec.addrs) {
            kind = InterfaceKind::Tunnel;
        }
        Self {
            name: spec.name,
            friendly_name: spec.friendly_name,
            description: spec.description,
            index: spec.index,
            flags: if spec.is_up { IFF_UP | IFF_RUNNING } else { 0 },
            mac_addr: spec.mac_addr,
            addrs: spec.addrs,
            kind,
            is_default_route: spec.is_default_route,
        }
    }

    /// The OS-assigned interface index, including links with unscoped addresses.
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Is this interface up?
    pub fn is_up(&self) -> bool {
        self.flags & IFF_UP != 0
    }

    /// Whether the interface is up and can carry traffic. On Linux an
    /// administratively up link can still be waiting for carrier.
    pub fn is_running(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.is_up() && self.flags & IFF_RUNNING != 0
        }
        #[cfg(not(target_os = "linux"))]
        self.is_up()
    }

    /// The name of the interface.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Human-readable friendly name when provided by the OS.
    pub fn friendly_name(&self) -> Option<&str> {
        self.friendly_name.as_deref()
    }

    /// Adapter description when provided by the OS.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Classified interface kind.
    pub fn kind(&self) -> InterfaceKind {
        self.kind
    }

    /// Returns `true` if this interface is a virtual tunnel / overlay interface.
    pub fn is_tunnel(&self) -> bool {
        self.kind == InterfaceKind::Tunnel
    }

    /// Returns `true` if this interface is a local virtual bridge / hypervisor switch.
    pub fn is_virtual_bridge(&self) -> bool {
        self.kind == InterfaceKind::VirtualBridge
    }

    /// Returns `true` if the OS reported a default gateway on this interface.
    pub fn is_default_route(&self) -> bool {
        self.is_default_route
    }

    /// Returns `true` if the OS reported a real (non-tunnel, non-loopback) LAN gateway on this interface.
    pub fn has_lan_gateway(&self) -> bool {
        self.flags & MIOCUBE_IFF_LAN_GATEWAY != 0
    }

    /// Marks whether this interface carries a real (non-tunnel, non-loopback) LAN gateway.
    pub fn with_lan_gateway(mut self, has_lan_gateway: bool) -> Self {
        if has_lan_gateway {
            self.flags |= MIOCUBE_IFF_LAN_GATEWAY;
        } else {
            self.flags &= !MIOCUBE_IFF_LAN_GATEWAY;
        }
        self
    }

    /// A list of all ip addresses of this interface.
    pub fn addrs(&self) -> impl Iterator<Item = IpNet> + '_ {
        self.addrs.iter().cloned()
    }

    /// Creates a fake interface for usage in tests.
    ///
    /// This allows tests to be independent of the host interfaces.
    pub(crate) fn fake() -> Self {
        Self {
            name: String::from("wifi0"),
            friendly_name: None,
            description: None,
            index: 2,
            flags: 69699,
            mac_addr: Some([2, 3, 4, 5, 6, 7]),
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 0, 189), 24).unwrap(),
            )],
            kind: InterfaceKind::Regular,
            is_default_route: true,
        }
    }
}

/// Intended to store the state of the machine's network interfaces, routing table, and
/// other network configuration. For now it's pretty basic.
#[derive(Debug, Eq, Clone)]
pub struct State {
    /// Maps from an interface name to the interface.
    pub interfaces: HashMap<String, Interface>,
    /// List of machine's local IP addresses.
    pub local_addresses: LocalAddresses,

    /// Whether this machine has an IPv6 Global or Unique Local Address
    /// which might provide connectivity.
    pub have_v6: bool,

    /// Whether the machine has some non-localhost, non-link-local IPv4 address.
    pub have_v4: bool,

    /// Whether the current network interface is considered "expensive", which currently means LTE/etc
    /// instead of Wifi. This field is not populated by `State::new`.
    pub is_expensive: bool,

    /// The interface name for the machine's default route.
    ///
    /// It is not yet populated on all OSes.
    ///
    /// When set, its value is the map key into `interfaces`.
    pub default_route_interface: Option<String>,

    /// Monotonic timestamp, when an unsuspend was detected.
    pub last_unsuspend: Option<Instant>,
}

impl PartialEq for State {
    fn eq(&self, other: &Self) -> bool {
        self.interfaces == other.interfaces
            && self.interfaces.iter().all(|(name, interface)| {
                other
                    .interfaces
                    .get(name)
                    .is_some_and(|other| interface.addrs().eq(other.addrs()))
            })
            && self.local_addresses == other.local_addresses
            && self.have_v6 == other.have_v6
            && self.have_v4 == other.have_v4
            && self.is_expensive == other.is_expensive
            && self.default_route_interface == other.default_route_interface
            && self.last_unsuspend == other.last_unsuspend
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ifaces: Vec<_> = self.interfaces.values().collect();
        ifaces.sort_by_key(|iface| iface.index);
        for iface in ifaces {
            write!(f, "{iface}")?;
            if let Some(ref default_if) = self.default_route_interface
                && iface.name() == default_if
            {
                write!(f, " (default)")?;
            }
            if f.alternate() {
                writeln!(f)?;
            } else {
                write!(f, "; ")?;
            }
        }
        Ok(())
    }
}

impl State {
    /// Returns the state of all the current machine's network interfaces.
    ///
    /// It does not set the returned `State::is_expensive`. The caller can populate that.
    pub async fn new() -> Self {
        platform::get_state().await
    }

    /// Creates a fake interface state for usage in tests.
    ///
    /// This allows tests to be independent of the host interfaces.
    pub fn fake() -> Self {
        let fake = Interface::fake();
        let ifname = fake.name().to_string();
        let mut state = Self::from_interfaces(vec![fake], Some(ifname));
        state.have_v6 = true;
        state.have_v4 = true;
        state
    }

    /// Is this a major change compared to the `old` one?.
    pub fn is_major_change(&self, old: &State) -> bool {
        if self.have_v6 != old.have_v6
            || self.have_v4 != old.have_v4
            || self.is_expensive != old.is_expensive
            || self.default_route_interface != old.default_route_interface
        {
            return true;
        }

        for (iname, i) in &old.interfaces {
            if !is_interesting_interface(i.name()) {
                continue;
            }
            let Some(i2) = self.interfaces.get(iname) else {
                return true;
            };
            if i != i2 || !prefixes_major_equal(i.addrs(), i2.addrs()) {
                return true;
            }
        }

        // Check for new interesting interfaces not present in old state
        for (iname, i) in &self.interfaces {
            if !is_interesting_interface(i.name()) {
                continue;
            }
            if !old.interfaces.contains_key(iname) {
                return true;
            }
        }

        false
    }
}

/// Reports whether changes to the interface named `name` are worth reacting to.
///
/// Most platforms consider every interface interesting. Apple platforms hide a
/// few virtual interfaces (AWDL, low-latency Wi-Fi, IPsec) whose churn would
/// otherwise generate spurious change events.
pub(crate) fn is_interesting_interface(name: &str) -> bool {
    #[cfg(bsd)]
    {
        let base_name = name.trim_end_matches("0123456789");
        if base_name == "llw" || base_name == "awdl" || base_name == "ipsec" {
            return false;
        }
    }
    let _ = name;
    true
}

/// The details about a default route.
#[derive(Debug, Clone)]
pub struct DefaultRouteDetails {
    /// The interface name.
    ///
    /// It's like "eth0" (Linux), "Ethernet 2" (Windows), "en0" (macOS).
    pub interface_name: String,
}

impl DefaultRouteDetails {
    /// Reads the default route from the current system and returns the details.
    pub async fn new() -> Option<Self> {
        platform::default_route().await
    }
}

/// Like `DefaultRouteDetails::new` but only returns the interface name.
pub async fn default_route_interface() -> Option<String> {
    DefaultRouteDetails::new().await.map(|v| v.interface_name)
}

/// Likely IPs of the residential router, and the ip address of the current
/// machine using it.
#[derive(Debug, Clone)]
pub struct HomeRouter {
    /// IP of the router.
    pub gateway: IpAddr,
    /// Our local IP, if known.
    pub my_ip: Option<IpAddr>,
}

impl HomeRouter {
    /// Returns the likely IP of the residential router, which will always
    /// be a private address, if found.
    /// In addition, it returns the IP address of the current machine on
    /// the LAN using that gateway.
    /// This is used as the destination for UPnP, NAT-PMP, PCP, etc queries.
    pub fn new() -> Option<Self> {
        platform::home_router()
    }
}

/// Checks whether `a` and `b` are equal after ignoring uninteresting
/// things, like link-local, loopback and multicast addresses.
fn prefixes_major_equal(a: impl Iterator<Item = IpNet>, b: impl Iterator<Item = IpNet>) -> bool {
    fn is_interesting(p: &IpNet) -> bool {
        let a = p.addr();
        !is_link_local(a) && !a.is_loopback() && !a.is_multicast()
    }

    let mut a = a.filter(is_interesting);
    let mut b = b.filter(is_interesting);

    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => continue,
            _ => return false,
        }
    }
}

/// Returns `true` when an interface rendered as `ARPHRD_ETHER` (for example a
/// WSL2 mirrored projection of a host Wintun/Tailscale/Headscale adapter)
/// carries exclusively point-to-point overlay addresses: at least one CGNAT /
/// Tailscale overlay IP (`100.64.0.0/10` `/32` or `fd7a:115c:a1e0::/48`), and
/// every non-link-local, non-loopback address is either an IPv4 `/32` in
/// `100.64.0.0/10`, Tailscale ULA `fd7a:115c:a1e0::/48`, or an IPv6 `/128` ULA.
pub(crate) fn has_only_host_scoped_overlay_addrs(addrs: &[IpNet]) -> bool {
    let mut saw_overlay_marker = false;
    for net in addrs {
        let ip = net.addr().to_canonical();
        if is_link_local(ip) || ip.is_loopback() || ip.is_multicast() || ip.is_unspecified() {
            continue;
        }
        match net {
            IpNet::V4(v4) => {
                if v4.prefix_len() == 32
                    && crate::address_scope::is_cgnat_overlay_ip(IpAddr::V4(v4.addr()))
                {
                    saw_overlay_marker = true;
                } else {
                    return false;
                }
            }
            IpNet::V6 { net: v6, .. } => {
                let addr = v6.addr();
                if crate::address_scope::is_cgnat_overlay_ip(IpAddr::V6(addr)) {
                    saw_overlay_marker = true;
                } else if addr.is_unique_local() && v6.prefix_len() == 128 {
                    // Host-scoped `/128` ULA companion on WireGuard/Headscale TUN.
                } else {
                    return false;
                }
            }
        }
    }
    saw_overlay_marker
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_major_change_identical() {
        let a = State::fake();
        let b = State::fake();
        assert!(!a.is_major_change(&b));
    }

    #[test]
    fn test_is_major_change_new_interface_added() {
        let old = State::fake();
        let mut new = State::fake();
        // Add a new interesting interface to new state
        let mut iface = Interface::fake();
        iface.index = 10;
        iface.name = "eth1".to_string();
        new.interfaces.insert("eth1".to_string(), iface);
        assert!(new.is_major_change(&old));
    }

    #[test]
    fn test_is_major_change_interface_removed() {
        let old = State::fake();
        let mut new = State::fake();
        new.interfaces.clear();
        assert!(new.is_major_change(&old));
    }

    #[tokio::test]
    async fn test_default_route() {
        let default_route = DefaultRouteDetails::new()
            .await
            .expect("missing default route");
        println!("default_route: {default_route:#?}");
    }

    #[tokio::test]
    #[cfg_attr(illumos, ignore = "home_router is not implemented on illumos")]
    async fn test_likely_home_router() {
        let home_router = HomeRouter::new().expect("missing home router");
        println!("home router: {home_router:#?}");
    }

    #[test]
    fn test_prefixes_major_equal() {
        use std::net::Ipv4Addr;

        let a1 = IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 0, 1), 24).unwrap());
        let a2 = IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 0, 0, 1), 8).unwrap());
        let a3 = IpNet::V4(Ipv4Net::new(Ipv4Addr::new(172, 16, 0, 1), 16).unwrap());

        // equal lists
        assert!(prefixes_major_equal(
            vec![a1.clone(), a2.clone()].into_iter(),
            vec![a1.clone(), a2.clone()].into_iter(),
        ));

        // both empty
        assert!(prefixes_major_equal(std::iter::empty(), std::iter::empty(),));

        // different prefixes
        assert!(!prefixes_major_equal(
            vec![a1.clone()].into_iter(),
            vec![a2.clone()].into_iter(),
        ));

        // a has extra prefix
        assert!(!prefixes_major_equal(
            vec![a1.clone(), a2.clone(), a3.clone()].into_iter(),
            vec![a1.clone(), a2.clone()].into_iter(),
        ));

        // b has extra prefix
        assert!(!prefixes_major_equal(
            vec![a1.clone(), a2.clone()].into_iter(),
            vec![a1.clone(), a2.clone(), a3.clone()].into_iter(),
        ));
    }
}

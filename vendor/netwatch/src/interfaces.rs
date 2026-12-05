//! Contains helpers for looking up system network interfaces.
//!
//! All public types are defined here once and have the same shape on every
//! platform. The platform-specific work of enumerating interfaces, finding the
//! default route, and locating the home router lives in the submodules below,
//! each reached through the cfg-selected `platform` alias. Conversion from the
//! `netdev` crate is confined to the `netdev_impl` module.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

pub use ipnet::{Ipv4Net, Ipv6Net};
use n0_future::time::Instant;

use crate::ip::{LocalAddresses, is_link_local};

// Each platform module provides the same three entry points, reached through
// the `platform` alias: `get_state()`, `default_route()` and `home_router()`.
// The `netdev`-capable modules share enumeration via `netdev_impl`.
#[cfg(netdev)]
mod netdev_impl;

#[cfg(bsd)]
pub(super) mod bsd;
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

/// Unified three-tier address scope for path prioritization, candidate advertisement
/// and diagnostics.
///
/// The ordering `PrivateLan < Public < Overlay` defines the canonical candidate
/// advertisement and probing priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressScope {
    /// Physical private LAN (RFC 1918 IPv4 or IPv6 ULA `fc00::/7` on non-tunnel interfaces).
    PrivateLan,
    /// Globally routable public address on non-tunnel interfaces.
    Public,
    /// Overlay / virtual tunnel address (`100.64.0.0/10` or any virtual tunnel / point-to-point interface).
    Overlay,
}

impl AddressScope {
    /// Returns the canonical wire / diagnostic string label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrivateLan => "private-lan",
            Self::Public => "public",
            Self::Overlay => "overlay",
        }
    }

    /// Returns the canonical probing and selection priority rank:
    /// `PrivateLan (0) < Public (1) < Overlay (2)`.
    pub const fn rank(self) -> u8 {
        match self {
            Self::PrivateLan => 0,
            Self::Public => 1,
            Self::Overlay => 2,
        }
    }

    /// Returns the canonical priority rank for an optional scope, placing
    /// non-advertisable (`None`) addresses last (`3`).
    pub const fn option_rank(scope: Option<Self>) -> u8 {
        match scope {
            Some(scope) => scope.rank(),
            None => 3,
        }
    }
}

impl fmt::Display for AddressScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classification of a local network interface's transport role.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InterfaceKind {
    /// Standard physical or general-purpose network interface.
    #[default]
    Regular,
    /// Virtual tunnel or point-to-point overlay interface (TUN/TAP/PPP/WireGuard/Tailscale/etc.).
    Tunnel,
    /// Local host virtual bridge / hypervisor switch
    /// (`vEthernet`, `docker0`, `br-*`, `virbr*`, `vmnet*`, `vboxnet*`, etc.).
    VirtualBridge,
}

impl InterfaceKind {
    /// Single source of truth for classifying an interface's role from OS hints plus
    /// interface name / friendly name / driver description.
    pub(crate) fn classify(
        os_hint: Self,
        name: &str,
        friendly_name: Option<&str>,
        description: Option<&str>,
    ) -> Self {
        if os_hint == Self::Tunnel || is_tunnel_interface_name(name, friendly_name, description) {
            Self::Tunnel
        } else if os_hint == Self::VirtualBridge
            || is_virtual_bridge_interface_name(name, friendly_name, description)
        {
            Self::VirtualBridge
        } else {
            Self::Regular
        }
    }
}

/// An advertisable local IP candidate annotated with its scope and interface priority metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCandidate {
    /// The canonical IP address.
    pub ip: IpAddr,
    /// Unified three-tier address scope.
    pub scope: AddressScope,
    /// Whether the owning interface carries the system default route.
    pub is_default_route: bool,
    /// Whether the owning interface is a local virtual bridge.
    pub is_virtual_bridge: bool,
}

/// Explicit specification for building an [`Interface`] fixture in tests or platform adapters.
#[derive(Debug, Clone, Default)]
pub struct InterfaceSpec {
    /// OS interface name (`eth0`, `wg0`, `{GUID}`, ...).
    pub name: String,
    /// Human-readable friendly name when provided by the OS.
    pub friendly_name: Option<String>,
    /// Adapter driver / device description when provided by the OS.
    pub description: Option<String>,
    /// OS-assigned interface index.
    pub index: u32,
    /// Whether the interface is administratively up.
    pub is_up: bool,
    /// Optional hardware MAC address.
    pub mac_addr: Option<[u8; 6]>,
    /// IP networks assigned to the interface.
    pub addrs: Vec<IpNet>,
    /// OS-detected interface kind (normalized through [`InterfaceKind::classify`]).
    pub kind: InterfaceKind,
    /// Whether the OS reported a default gateway on this interface.
    pub is_default_route: bool,
}

/// Returns `true` if `ip` is in RFC 2544 benchmark / Fake-IP range `198.18.0.0/15`.
pub(crate) fn is_benchmark_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 198 && (b == 18 || b == 19)
        }
        IpAddr::V6(_) => false,
    }
}

/// Returns `true` if `ip` is in RFC 6598 shared / CGNAT / Tailscale overlay range `100.64.0.0/10`.
pub(crate) fn is_cgnat_overlay_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (b & 0b1100_0000) == 64
        }
        IpAddr::V6(_) => false,
    }
}

/// Returns `true` if `ip` is RFC 1918 IPv4 or IPv6 ULA (`fc00::/7`).
///
/// Explicitly excludes `100.64.0.0/10`, loopback, link-local, and `198.18.0.0/15`.
pub(crate) fn is_private_lan_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.is_unique_local(),
    }
}

/// Returns `true` if `ip` is allowed to appear in external candidate advertisements.
///
/// Early-fail filters out:
/// - IPv4: `0.0.0.0/8`, `127.0.0.0/8` (loopback), `169.254.0.0/16` (link-local),
///   `192.0.0.0/24` (IETF protocol assignments), `192.0.2.0/24` / `198.51.100.0/24` /
///   `203.0.113.0/24` (documentation), `198.18.0.0/15` (benchmark / Fake-IP),
///   `224.0.0.0/4` (multicast), `240.0.0.0/4` (reserved & broadcast `255.255.255.255`).
/// - IPv6: `::` (unspecified), `::1` (loopback), `::/96` (deprecated IPv4-compatible),
///   `100::/64` (discard-only), `2001:db8::/32` (documentation), `fe80::/10` (link-local),
///   `fec0::/10` (deprecated site-local), `ff00::/8` (multicast), and any IPv4-mapped IPv6
///   whose embedded IPv4 fails the IPv4 rules above.
pub fn is_advertisable_ip(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            if a == 0
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a >= 240
                || (a == 192 && b == 0 && c == 0)
                || is_benchmark_ip(IpAddr::V4(v4))
            {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            if v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
                || s[..6] == [0; 6]
            {
                return false;
            }
            true
        }
    }
}

/// Classifies an IP address into the unified three-tier [`AddressScope`] without
/// interface metadata.
///
/// Returns `None` for non-advertisable addresses.
pub fn classify_ip_scope(ip: IpAddr) -> Option<AddressScope> {
    let ip = ip.to_canonical();
    if !is_advertisable_ip(ip) {
        return None;
    }
    if is_cgnat_overlay_ip(ip) {
        return Some(AddressScope::Overlay);
    }
    if is_private_lan_ip(ip) {
        return Some(AddressScope::PrivateLan);
    }
    Some(AddressScope::Public)
}

/// Classifies an IP address assigned to a known local [`Interface`].
///
/// Any address on a virtual tunnel interface is unconditionally classified as
/// [`AddressScope::Overlay`], even if its IP falls inside RFC 1918 or IPv6 ULA.
pub(crate) fn classify_interface_ip_scope(iface: &Interface, ip: IpAddr) -> Option<AddressScope> {
    let ip = ip.to_canonical();
    if !is_advertisable_ip(ip) {
        return None;
    }
    if iface.is_tunnel() || is_cgnat_overlay_ip(ip) {
        return Some(AddressScope::Overlay);
    }
    if is_private_lan_ip(ip) {
        return Some(AddressScope::PrivateLan);
    }
    Some(AddressScope::Public)
}

/// Matches interface name / friendly name / description against known virtual tunnel patterns.
pub(crate) fn is_tunnel_interface_name(
    name: &str,
    friendly_name: Option<&str>,
    description: Option<&str>,
) -> bool {
    fn has_tunnel_prefix(raw: &str) -> bool {
        let lower = raw.trim().to_ascii_lowercase();
        const SHORT_PREFIXES: &[&str] = &["utun", "tun", "tap", "wg", "ppp", "zt"];
        const LONG_PREFIXES: &[&str] = &[
            "tailscale",
            "wireguard",
            "openvpn",
            "zerotier",
            "anyconnect",
            "cscotun",
            "nordlynx",
            "mullvad",
            "cf-warp",
            "wintun",
            "sing-box",
            "nebula",
            "hamachi",
            "easytier",
        ];
        if SHORT_PREFIXES.iter().any(|prefix| {
            lower.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | ' ' | '.'))
            })
        }) {
            return true;
        }
        LONG_PREFIXES.iter().any(|prefix| {
            lower.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|c| !c.is_ascii_alphabetic())
            })
        })
    }

    fn has_tunnel_keyword(raw: &str) -> bool {
        let lower = raw.to_ascii_lowercase();
        const KEYWORDS: &[&str] = &[
            "wintun",
            "wireguard",
            "tailscale",
            "tap-windows",
            "tap-adapter",
            "openvpn",
            "cisco anyconnect",
            "anyconnect",
            "zerotier",
            "cloudflare warp",
            "virtual tunnel",
            "tunnel adapter",
            "tun adapter",
            "ppp adapter",
            "sing-box",
        ];
        KEYWORDS.iter().any(|kw| lower.contains(kw))
    }

    if has_tunnel_prefix(name) || has_tunnel_keyword(name) {
        return true;
    }
    if let Some(friendly) = friendly_name
        && (has_tunnel_prefix(friendly) || has_tunnel_keyword(friendly))
    {
        return true;
    }
    if let Some(desc) = description
        && has_tunnel_keyword(desc)
    {
        return true;
    }
    false
}

/// Matches interface name / friendly name / description against known local virtual bridge patterns.
pub(crate) fn is_virtual_bridge_interface_name(
    name: &str,
    friendly_name: Option<&str>,
    description: Option<&str>,
) -> bool {
    fn has_bridge_name(raw: &str) -> bool {
        let lower = raw.trim().to_ascii_lowercase();
        const PREFIXES: &[&str] = &[
            "vethernet",
            "docker",
            "br-",
            "virbr",
            "vmnet",
            "vboxnet",
            "podman",
            "cni",
            "lxcbr",
            "lxdbr",
            "incusbr",
        ];
        if PREFIXES.iter().any(|prefix| {
            lower.strip_prefix(prefix).is_some_and(|rest| {
                prefix.ends_with('-')
                    || rest.is_empty()
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | ' ' | '('))
            })
        }) {
            return true;
        }
        lower.contains("vethernet")
    }

    fn has_bridge_keyword(raw: &str) -> bool {
        let lower = raw.to_ascii_lowercase();
        const KEYWORDS: &[&str] = &[
            "hyper-v virtual ethernet",
            "vmware virtual ethernet",
            "virtualbox host-only",
            "virtual switch",
            "default switch",
            "vethernet",
            "wsl",
        ];
        KEYWORDS.iter().any(|kw| lower.contains(kw))
    }

    if has_bridge_name(name) {
        return true;
    }
    if let Some(friendly) = friendly_name
        && (has_bridge_name(friendly) || has_bridge_keyword(friendly))
    {
        return true;
    }
    if let Some(desc) = description
        && has_bridge_keyword(desc)
    {
        return true;
    }
    false
}

/// Computes the canonical scope rank for a [`SocketAddr`] (optionally consulting a local
/// interface [`State`] to detect tunnel subnets and local interface tier priorities).
///
/// Order: `PrivateLan (default NIC -> other NIC -> non-default virtual bridge) -> Public -> Overlay -> non-advertisable`.
pub fn socket_addr_scope_rank(
    addr: SocketAddr,
    state: Option<&State>,
    peer_ip: Option<IpAddr>,
) -> (u8, u8, u8, SocketAddr) {
    if let Some(state) = state {
        return state.socket_addr_priority(addr, peer_ip);
    }
    let rank = AddressScope::option_rank(classify_ip_scope(addr.ip()));
    (rank, 1, 1, addr)
}

/// Sorts a slice of [`SocketAddr`]s in canonical `PrivateLan -> Public -> Overlay` order,
/// preserving primary-LAN-before-virtual-bridge priority when `state` is available.
pub fn sort_socket_addrs_by_scope(
    addrs: &mut [SocketAddr],
    state: Option<&State>,
    peer_ip: Option<IpAddr>,
) {
    addrs.sort_by_key(|addr| socket_addr_scope_rank(*addr, state, peer_ip));
}

fn ip_net_contains(net: &IpNet, ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    match (net, ip) {
        (IpNet::V4(v4_net), IpAddr::V4(v4)) => v4_net.prefix_len() > 0 && v4_net.contains(&v4),
        (IpNet::V6 { net: v6_net, .. }, IpAddr::V6(v6)) => {
            v6_net.prefix_len() > 0 && v6_net.contains(&v6)
        }
        _ => false,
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
        let kind = InterfaceKind::classify(
            spec.kind,
            &spec.name,
            spec.friendly_name.as_deref(),
            spec.description.as_deref(),
        );
        Self {
            name: spec.name,
            friendly_name: spec.friendly_name,
            description: spec.description,
            index: spec.index,
            flags: if spec.is_up { IFF_UP } else { 0 },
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
            const IFF_RUNNING: u32 = 0x40;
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
                other.interfaces.get(name).is_some_and(|other| interface.addrs().eq(other.addrs()))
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

    /// Builds a [`State`] from enumerated interfaces and an optional default-route
    /// interface name, applying the unified address-scope classification and ordering.
    pub fn from_interfaces(
        raw: Vec<Interface>,
        default_route_interface: Option<String>,
    ) -> Self {
        let local_addresses = build_local_addresses(&raw, default_route_interface.as_deref());
        let mut interfaces = HashMap::new();
        let mut have_v6 = false;
        let mut have_v4 = false;

        for iface in raw {
            if iface.is_up() {
                for pfx in iface.addrs() {
                    let addr = pfx.addr().to_canonical();
                    if !is_advertisable_ip(addr) {
                        continue;
                    }
                    match addr {
                        IpAddr::V4(_) => have_v4 = true,
                        IpAddr::V6(_) => have_v6 = true,
                    }
                }
            }
            interfaces.insert(iface.name().to_string(), iface);
        }

        Self {
            interfaces,
            local_addresses,
            have_v4,
            have_v6,
            is_expensive: false,
            default_route_interface,
            last_unsuspend: None,
        }
    }

    /// Returns `true` if `iface` carries the system default route.
    pub fn is_default_route_interface(&self, iface: &Interface) -> bool {
        is_default_route_match(iface, self.default_route_interface.as_deref())
    }

    /// Classifies a local IP address using this snapshot's interface metadata.
    pub fn classify_local_ip_scope(&self, ip: IpAddr) -> Option<AddressScope> {
        let ip = ip.to_canonical();
        if !is_advertisable_ip(ip) {
            return None;
        }
        let mut found_scope: Option<AddressScope> = None;
        for iface in self.interfaces.values().filter(|i| i.is_up()) {
            if iface.addrs().any(|net| net.addr().to_canonical() == ip) {
                let scope = classify_interface_ip_scope(iface, ip)?;
                // Tunnel classification wins if the same IP appears on both a tunnel and regular interface.
                if scope == AddressScope::Overlay {
                    return Some(AddressScope::Overlay);
                }
                found_scope = Some(scope);
            }
        }
        found_scope.or_else(|| classify_ip_scope(ip))
    }

    /// Classifies a remote (or local) IP address using this snapshot's tunnel interfaces
    /// so peers reachable inside a local virtual tunnel subnet are classified as [`AddressScope::Overlay`].
    pub fn classify_remote_ip_scope(&self, ip: IpAddr) -> Option<AddressScope> {
        let ip = ip.to_canonical();
        if !is_advertisable_ip(ip) {
            return None;
        }
        if is_cgnat_overlay_ip(ip) {
            return Some(AddressScope::Overlay);
        }
        for iface in self.interfaces.values().filter(|i| i.is_up() && i.is_tunnel()) {
            if iface.addrs().any(|net| ip_net_contains(&net, ip)) {
                return Some(AddressScope::Overlay);
            }
        }
        classify_ip_scope(ip)
    }

    /// Returns all advertisable local IP candidates ordered deterministically:
    /// `PrivateLan` (default-route physical -> other physical -> local virtual bridges)
    /// -> `Public` -> `Overlay`.
    pub fn ordered_local_candidates(&self) -> Vec<LocalCandidate> {
        self.ordered_local_candidates_for_peer(None)
    }

    /// Returns all advertisable local IP candidates ordered for an optional peer IP.
    ///
    /// When `peer_ip` falls inside a non-tunnel local virtual bridge subnet, that matching
    /// local bridge address is promoted ahead of unrelated interfaces so same-subnet
    /// local VM / WSL / container peers remain directly reachable.
    pub fn ordered_local_candidates_for_peer(&self, peer_ip: Option<IpAddr>) -> Vec<LocalCandidate> {
        let ifaces: Vec<&Interface> = self.interfaces.values().collect();
        order_interface_candidates(&ifaces, self.default_route_interface.as_deref(), peer_ip)
    }

    /// Computes canonical priority rank `(scope_rank, same_subnet_rank, tier_rank, addr)` for
    /// a local or remote [`SocketAddr`] using this interface snapshot.
    ///
    /// - Highest priority key is always `AddressScope::rank()` (`PrivateLan -> Public -> Overlay`).
    /// - Within `PrivateLan`, a same-subnet match for `peer_ip` promotes the matching local
    ///   interface (including a local virtual bridge for same-subnet VM/WSL/container peers),
    ///   and default-route interfaces rank ahead of other regular NICs and non-default bridges.
    pub fn socket_addr_priority(
        &self,
        addr: SocketAddr,
        peer_ip: Option<IpAddr>,
    ) -> (u8, u8, u8, SocketAddr) {
        let ip = addr.ip().to_canonical();
        let peer_ip = peer_ip.map(|ip| ip.to_canonical());
        // Prefer exact local interface classification when `ip` belongs to a local interface,
        // otherwise classify as a remote address (which also catches local tunnel subnets).
        let scope = self
            .interfaces
            .values()
            .filter(|i| i.is_up())
            .any(|i| i.addrs().any(|net| net.addr().to_canonical() == ip))
            .then(|| self.classify_local_ip_scope(ip))
            .flatten()
            .or_else(|| self.classify_remote_ip_scope(ip));
        let scope_rank = AddressScope::option_rank(scope);
        if scope != Some(AddressScope::PrivateLan) {
            let tier = self.best_interface_tier_for_ip(ip).unwrap_or(1);
            return (scope_rank, 1, tier, addr);
        }

        let mut best_same_subnet = 1u8;
        let mut best_tier: Option<u8> = None;
        for iface in self.interfaces.values().filter(|i| i.is_up() && !i.is_tunnel()) {
            let tier = interface_private_lan_tier(
                self.is_default_route_interface(iface),
                iface.is_virtual_bridge(),
            );
            for net in iface.addrs() {
                if net.addr().to_canonical() == ip {
                    best_tier = Some(best_tier.map_or(tier, |prev| prev.min(tier)));
                    if let Some(peer) = peer_ip
                        && ip_net_contains(&net, peer)
                    {
                        best_same_subnet = 0;
                    }
                } else if ip_net_contains(&net, ip) {
                    best_tier = Some(best_tier.map_or(tier, |prev| prev.min(tier)));
                }
            }
        }
        (scope_rank, best_same_subnet, best_tier.unwrap_or(1), addr)
    }

    fn best_interface_tier_for_ip(&self, ip: IpAddr) -> Option<u8> {
        let mut best: Option<u8> = None;
        for iface in self.interfaces.values().filter(|i| i.is_up()) {
            if iface
                .addrs()
                .any(|net| net.addr().to_canonical() == ip || ip_net_contains(&net, ip))
            {
                let tier = u8::from(!self.is_default_route_interface(iface));
                best = Some(best.map_or(tier, |prev| prev.min(tier)));
            }
        }
        best
    }

    /// Sorts [`SocketAddr`]s by unified `PrivateLan -> Public -> Overlay` priority using this
    /// interface snapshot (default-route NICs ahead of non-default local virtual bridges,
    /// with optional same-subnet promotion within `PrivateLan`).
    pub fn sort_socket_addrs(&self, addrs: &mut [SocketAddr], peer_ip: Option<IpAddr>) {
        addrs.sort_by_key(|addr| self.socket_addr_priority(*addr, peer_ip));
    }

    /// Returns advertisable local IPs in canonical priority order.
    pub fn ordered_local_ips(&self) -> Vec<IpAddr> {
        self.ordered_local_candidates()
            .into_iter()
            .map(|c| c.ip)
            .collect()
    }

    /// Returns advertisable local IPs in canonical priority order for an optional peer IP.
    pub fn ordered_local_ips_for_peer(&self, peer_ip: Option<IpAddr>) -> Vec<IpAddr> {
        self.ordered_local_candidates_for_peer(peer_ip)
            .into_iter()
            .map(|c| c.ip)
            .collect()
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

fn interface_private_lan_tier(is_default_route: bool, is_virtual_bridge: bool) -> u8 {
    if is_default_route {
        0
    } else if !is_virtual_bridge {
        1
    } else {
        2
    }
}

fn is_default_route_match(iface: &Interface, default_route_interface: Option<&str>) -> bool {
    if iface.is_default_route {
        return true;
    }
    let Some(default_name) = default_route_interface else {
        return false;
    };
    iface.name() == default_name
        || iface
            .friendly_name()
            .is_some_and(|friendly| friendly == default_name)
}

fn order_interface_candidates(
    interfaces: &[&Interface],
    default_route_interface: Option<&str>,
    peer_ip: Option<IpAddr>,
) -> Vec<LocalCandidate> {
    let peer_ip = peer_ip.map(|ip| ip.to_canonical());
    let mut tunnel_ips = HashSet::new();
    for iface in interfaces.iter().copied().filter(|i| i.is_up() && i.is_tunnel()) {
        for net in iface.addrs() {
            tunnel_ips.insert(net.addr().to_canonical());
        }
    }

    let mut ranked: Vec<((u8, u8, u8, u8, IpAddr), LocalCandidate)> = Vec::new();
    for iface in interfaces.iter().copied().filter(|i| i.is_up()) {
        let is_default = is_default_route_match(iface, default_route_interface);
        let is_bridge = iface.is_virtual_bridge();
        for net in iface.addrs() {
            if let IpNet::V6 { flags, .. } = &net
                && (flags.tentative || flags.duplicated)
            {
                continue;
            }
            let ip = net.addr().to_canonical();
            let Some(mut scope) = classify_interface_ip_scope(iface, ip) else {
                continue;
            };
            if tunnel_ips.contains(&ip) {
                scope = AddressScope::Overlay;
            }
            let same_subnet_rank = match peer_ip {
                Some(peer)
                    if scope == AddressScope::PrivateLan
                        && !iface.is_tunnel()
                        && ip_net_contains(&net, peer) =>
                {
                    0
                }
                _ => 1,
            };
            let tier_rank = match scope {
                AddressScope::PrivateLan => interface_private_lan_tier(is_default, is_bridge),
                AddressScope::Public | AddressScope::Overlay => u8::from(!is_default),
            };
            let deprecated_rank = match &net {
                IpNet::V6 { flags, .. } if flags.deprecated => 1,
                _ => 0,
            };
            ranked.push((
                (scope.rank(), same_subnet_rank, tier_rank, deprecated_rank, ip),
                LocalCandidate {
                    ip,
                    scope,
                    is_default_route: is_default,
                    is_virtual_bridge: is_bridge,
                },
            ));
        }
    }

    ranked.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(ranked.len());
    for (_, candidate) in ranked {
        if seen.insert(candidate.ip) {
            result.push(candidate);
        }
    }
    result
}

pub(crate) fn build_local_addresses(
    interfaces: &[Interface],
    default_route_interface: Option<&str>,
) -> LocalAddresses {
    let refs: Vec<&Interface> = interfaces.iter().collect();
    let regular: Vec<IpAddr> = order_interface_candidates(&refs, default_route_interface, None)
        .into_iter()
        .map(|c| c.ip)
        .collect();

    let mut loopback = Vec::new();
    for iface in interfaces.iter().filter(|i| i.is_up()) {
        for net in iface.addrs() {
            let ip = net.addr().to_canonical();
            if ip.is_loopback() && !loopback.contains(&ip) {
                loopback.push(ip);
            }
        }
    }
    loopback.sort();

    LocalAddresses { loopback, regular }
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
        if is_link_local(a) || a.is_loopback() || a.is_multicast() {
            return false;
        }
        true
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

    #[test]
    fn address_scope_classifies_three_tiers_and_blocks_forbidden_ips() {
        use std::net::Ipv6Addr;

        // PrivateLan: RFC 1918 + IPv6 ULA
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))),
            Some(AddressScope::PrivateLan)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(172, 16, 8, 9))),
            Some(AddressScope::PrivateLan)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))),
            Some(AddressScope::PrivateLan)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V6("fd12:3456:789a::1".parse::<Ipv6Addr>().unwrap())),
            Some(AddressScope::PrivateLan)
        );

        // Public (true global unicast only)
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            Some(AddressScope::Public)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))),
            Some(AddressScope::Public)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V6("2001:4860:4860::8888".parse::<Ipv6Addr>().unwrap())),
            Some(AddressScope::Public)
        );

        // Overlay: 100.64.0.0/10 (RFC 6598 / Tailscale)
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 63, 255, 254))),
            Some(AddressScope::Public)
        );
        assert_eq!(
            classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))),
            Some(AddressScope::Public)
        );

        // Forbidden for external advertisement: unspecified/0/8, loopback, link-local,
        // 198.18.0.0/15, reserved 240/4, broadcast, multicast, documentation, fec0::/10
        let forbidden = [
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(127, 0, 1, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(169, 254, 10, 20)),
            IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V6("fec0::1".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(198, 19, 255, 254)),
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20)),
            IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::BROADCAST),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            // IPv4-mapped IPv6 variants must also be blocked
            IpAddr::V6("::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V6("::ffff:198.18.0.5".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V6("::ffff:169.254.1.2".parse::<Ipv6Addr>().unwrap()),
            IpAddr::V6("::ffff:240.0.0.1".parse::<Ipv6Addr>().unwrap()),
        ];
        for ip in forbidden {
            assert!(!is_advertisable_ip(ip), "{ip} must not be advertisable");
            assert_eq!(classify_ip_scope(ip), None, "{ip} must have no scope");
        }

        // Labels
        assert_eq!(AddressScope::PrivateLan.as_str(), "private-lan");
        assert_eq!(AddressScope::Public.as_str(), "public");
        assert_eq!(AddressScope::Overlay.as_str(), "overlay");
    }

    #[test]
    fn tunnel_interfaces_are_always_overlay_and_primary_lan_beats_bridges_and_overlay() {
        use std::net::Ipv6Addr;

        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
                          is_default: bool,
                          addrs: Vec<IpNet>| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: friendly.map(str::to_string),
                description: desc.map(str::to_string),
                index,
                is_up: true,
                mac_addr: None,
                addrs,
                kind,
                is_default_route: is_default,
            })
        };

        let tailscale = make_iface(
            "tailscale0",
            Some("Tailscale"),
            Some("Tailscale Tunnel"),
            10,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap())],
        );
        // WireGuard / corporate VPN carrying an RFC 1918 address MUST stay Overlay!
        let wg_rfc1918 = make_iface(
            "wg0",
            None,
            Some("WireGuard Tunnel"),
            11,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap())],
        );
        // Local virtual bridge without default gateway (e.g. WSL / Docker)
        let wsl_bridge = make_iface(
            "{GUID-WSL}",
            Some("vEthernet (WSL)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            false,
            vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap())],
        );
        // Primary LAN interface with default route (note 192.168.1.50 sorts AFTER 10.8.0.2 & 100.64.0.10 & 172.24.16.1 lexicographically!)
        let eth0 = make_iface(
            "eth0",
            Some("Ethernet"),
            Some("Intel Ethernet"),
            2,
            InterfaceKind::Regular,
            false,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 50), 24).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 1, 2), 16).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 7), 15).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                    scope_id: 2,
                    flags: Ipv6AddrFlags::default(),
                },
                IpNet::V6 {
                    net: Ipv6Net::new("fd00:1::50".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                    scope_id: 0,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let public_nic = make_iface(
            "eth1",
            None,
            None,
            3,
            InterfaceKind::Regular,
            false,
            vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(93, 184, 216, 9), 24).unwrap())],
        );
        let lo = make_iface(
            "lo",
            None,
            None,
            1,
            InterfaceKind::Regular,
            false,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).unwrap(),
                    scope_id: 0,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );

        let state = State::from_interfaces(
            vec![tailscale, wg_rfc1918, wsl_bridge, eth0, public_nic, lo],
            Some("Ethernet".to_string()), // matches eth0 via friendly_name (Windows pattern)
        );

        let ordered = state.ordered_local_candidates();
        let ips: Vec<IpAddr> = ordered.iter().map(|c| c.ip).collect();
        assert_eq!(
            ips,
            vec![
                // PrivateLan: default-route primary NIC first (IPv4 + ULA)
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                IpAddr::V6("fd00:1::50".parse::<Ipv6Addr>().unwrap()),
                // PrivateLan: local virtual bridge after primary NIC
                IpAddr::V4(Ipv4Addr::new(172, 24, 16, 1)),
                // Public
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 9)),
                // Overlay: tunnel RFC 1918 and 100.64.0.0/10 at the end
                IpAddr::V4(Ipv4Addr::new(10, 8, 0, 2)),
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10)),
            ]
        );
        assert_eq!(state.local_addresses.regular, ips);

        // WireGuard RFC 1918 peer in 10.8.0.0/24 must classify as Overlay, NOT PrivateLan
        assert_eq!(
            state.classify_local_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 8, 0, 2))),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            state.classify_remote_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 8, 0, 99))),
            Some(AddressScope::Overlay)
        );

        // Same-subnet peer inside WSL bridge subnet promotes bridge ahead of eth0
        let for_wsl_peer = state.ordered_local_ips_for_peer(Some(IpAddr::V4(Ipv4Addr::new(
            172, 24, 16, 88,
        ))));
        assert_eq!(
            for_wsl_peer.first().copied(),
            Some(IpAddr::V4(Ipv4Addr::new(172, 24, 16, 1)))
        );
    }

    #[test]
    fn tunnel_and_bridge_name_heuristics_cover_common_drivers() {
        for (name, friendly, desc) in [
            ("utun3", None, None),
            ("wg0", None, None),
            ("tun0", None, None),
            ("tap0", None, None),
            ("ppp0", None, None),
            ("zt12345", None, None),
            ("tailscale0", None, None),
            ("{GUID}", Some("Tailscale"), Some("Wintun Userspace Tunnel")),
            (
                "{GUID}",
                Some("Ethernet 3"),
                Some("Cisco AnyConnect Secure Mobility Client Virtual Miniport Adapter"),
            ),
            ("{GUID}", Some("sing-box"), Some("sing-box Tun Adapter")),
        ] {
            assert!(
                is_tunnel_interface_name(name, friendly, desc),
                "expected tunnel: {name} / {friendly:?} / {desc:?}"
            );
        }

        for (name, friendly, desc) in [
            ("eth0", None, None),
            ("enp3s0", None, None),
            ("wlan0", None, None),
            ("en0", None, None),
            ("{GUID}", Some("Ethernet"), Some("Intel(R) Ethernet Controller")),
            ("{GUID}", Some("Wi-Fi"), Some("Intel(R) Wi-Fi 6E AX211")),
        ] {
            assert!(
                !is_tunnel_interface_name(name, friendly, desc),
                "physical NIC misclassified as tunnel: {name} / {friendly:?} / {desc:?}"
            );
            assert!(
                !is_virtual_bridge_interface_name(name, friendly, desc),
                "physical NIC misclassified as bridge: {name} / {friendly:?} / {desc:?}"
            );
        }

        for (name, friendly, desc) in [
            ("docker0", None, None),
            ("br-abcdef1234", None, None),
            ("virbr0", None, None),
            ("vmnet8", None, None),
            ("vboxnet0", None, None),
            (
                "{GUID}",
                Some("vEthernet (WSL)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
            ),
        ] {
            assert!(
                is_virtual_bridge_interface_name(name, friendly, desc),
                "expected virtual bridge: {name} / {friendly:?} / {desc:?}"
            );
        }
    }
}

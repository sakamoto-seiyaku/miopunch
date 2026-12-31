//! MioCube's address advertisement and path-priority policy.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use n0_watcher::{Direct, Watchable};

use crate::{
    interfaces::{Interface, IpNet, State},
    ip::LocalAddresses,
};

/// Runtime exclusions for MioCube interfaces and active virtual routes.
/// Invalid CIDR prefix lengths are ignored; zero interface indices never match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VirtualNetworkExclusionSpec {
    /// Case-insensitive exact OS or friendly interface names.
    pub interface_names: Vec<String>,
    /// Non-zero OS interface indices.
    pub interface_indices: Vec<u32>,
    /// Active virtual IPv4 pools and installed routes.
    pub ipv4_cidrs: Vec<(Ipv4Addr, u8)>,
    /// Active virtual IPv6 pools and installed routes.
    pub ipv6_cidrs: Vec<(Ipv6Addr, u8)>,
}

#[derive(Default)]
struct ExclusionRegistry {
    next_id: u64,
    entries: HashMap<u64, VirtualNetworkExclusionSpec>,
}

fn exclusions() -> &'static RwLock<ExclusionRegistry> {
    static REGISTRY: OnceLock<RwLock<ExclusionRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(ExclusionRegistry::default()))
}

static EXCLUSION_EPOCH: AtomicU64 = AtomicU64::new(0);

fn exclusion_epoch_watchable() -> &'static Watchable<u64> {
    static EPOCH: OnceLock<Watchable<u64>> = OnceLock::new();
    EPOCH.get_or_init(|| Watchable::new(0))
}

// Called with the registry write lock so notifications cannot arrive out of order.
fn advance_exclusion_epoch() {
    let epoch = EXCLUSION_EPOCH
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    exclusion_epoch_watchable().set(epoch).ok();
}

/// Revision of the active exclusion registry, including guard updates and removals.
pub fn virtual_network_exclusion_epoch() -> u64 {
    EXCLUSION_EPOCH.load(Ordering::Acquire)
}

/// Subscribe to exclusion changes even when the OS interface snapshot is unchanged.
pub fn watch_virtual_network_exclusion_epoch() -> Direct<u64> {
    exclusion_epoch_watchable().watch()
}

/// Owns one registration; dropping it removes that registration.
#[derive(Debug)]
pub struct VirtualNetworkExclusionGuard {
    id: u64,
}

impl VirtualNetworkExclusionGuard {
    /// Atomically replaces this registration's exclusions.
    pub fn update(&self, spec: VirtualNetworkExclusionSpec) {
        let mut registry = exclusions()
            .write()
            .expect("virtual exclusion registry poisoned");
        let current = registry
            .entries
            .get_mut(&self.id)
            .expect("live registration");
        if *current != spec {
            *current = spec;
            advance_exclusion_epoch();
        }
    }
}

impl Drop for VirtualNetworkExclusionGuard {
    fn drop(&mut self) {
        let mut registry = exclusions()
            .write()
            .expect("virtual exclusion registry poisoned");
        if registry.entries.remove(&self.id).is_some() {
            advance_exclusion_epoch();
        }
    }
}

/// Registers exclusions until the returned guard is dropped.
#[must_use]
pub fn register_virtual_network_exclusion(
    spec: VirtualNetworkExclusionSpec,
) -> VirtualNetworkExclusionGuard {
    let mut registry = exclusions()
        .write()
        .expect("virtual exclusion registry poisoned");
    let id = registry.next_id;
    registry.next_id = id.checked_add(1).expect("virtual exclusion IDs exhausted");
    registry.entries.insert(id, spec);
    advance_exclusion_epoch();
    VirtualNetworkExclusionGuard { id }
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn exclusions_active() -> bool {
    !exclusions()
        .read()
        .expect("virtual exclusion registry poisoned")
        .entries
        .is_empty()
}

fn is_excluded_interface_index(index: u32) -> bool {
    index != 0
        && exclusions()
            .read()
            .expect("virtual exclusion registry poisoned")
            .entries
            .values()
            .any(|spec| spec.interface_indices.contains(&index))
}

#[cfg(not(wasm_browser))]
pub(crate) fn excluded_egress(index: u32, names: &[&str]) -> bool {
    exclusions()
        .read()
        .expect("virtual exclusion registry poisoned")
        .entries
        .values()
        .any(|spec| {
            (index != 0 && spec.interface_indices.contains(&index))
                || spec.interface_names.iter().any(|n| {
                    names
                        .iter()
                        .any(|actual| !actual.is_empty() && n.eq_ignore_ascii_case(actual))
                })
        })
}

/// Returns whether an interface identified by OS name, friendly alias, or driver
/// description is a reserved MioCube virtual interface or matches an active
/// virtual-network exclusion registration.
pub fn is_excluded_virtual_interface_name(
    name: Option<&str>,
    friendly_name: Option<&str>,
    description: Option<&str>,
) -> bool {
    let reserved_name = |raw: &str| raw.trim().to_ascii_lowercase().starts_with("miocube");
    let reserved = name.is_some_and(reserved_name)
        || friendly_name.is_some_and(reserved_name)
        || description.is_some_and(|desc| {
            let lower = desc.to_ascii_lowercase();
            lower.contains("wintun") && lower.contains("miocube")
        });
    if reserved {
        return true;
    }
    let registry = exclusions()
        .read()
        .expect("virtual exclusion registry poisoned");
    registry.entries.values().any(|spec| {
        spec.interface_names.iter().any(|excluded| {
            name.is_some_and(|n| !n.is_empty() && excluded.eq_ignore_ascii_case(n))
                || friendly_name
                    .is_some_and(|f| !f.is_empty() && excluded.eq_ignore_ascii_case(f))
        })
    })
}

/// Returns whether an IP belongs to any registered virtual prefix.
pub fn is_excluded_virtual_ip(ip: IpAddr) -> bool {
    let registry = exclusions()
        .read()
        .expect("virtual exclusion registry poisoned");
    registry
        .entries
        .values()
        .any(|spec| match ip.to_canonical() {
            IpAddr::V4(addr) => spec.ipv4_cidrs.iter().any(|(network, prefix)| {
                *prefix <= 32
                    && (u32::from(addr) ^ u32::from(*network))
                        .checked_shr(u32::from(32 - *prefix))
                        .unwrap_or(0)
                        == 0
            }),
            IpAddr::V6(addr) => spec.ipv6_cidrs.iter().any(|(network, prefix)| {
                *prefix <= 128
                    && (u128::from(addr) ^ u128::from(*network))
                        .checked_shr(u32::from(128 - *prefix))
                        .unwrap_or(0)
                        == 0
            }),
        })
}

/// Returns whether an interface is registered or is a reserved MioCube tunnel.
pub fn is_excluded_virtual_interface(iface: &Interface) -> bool {
    let reserved_name = |name: &str| name.to_ascii_lowercase().starts_with("miocube");
    let reserved = (iface.is_tunnel()
        && (reserved_name(iface.name()) || iface.friendly_name().is_some_and(reserved_name)))
        || iface.description().is_some_and(|description| {
            let description = description.to_ascii_lowercase();
            description.contains("wintun") && description.contains("miocube")
        });
    if reserved {
        return true;
    }
    let registry = exclusions()
        .read()
        .expect("virtual exclusion registry poisoned");
    registry.entries.values().any(|spec| {
        (iface.index() != 0 && spec.interface_indices.contains(&iface.index()))
            || spec.interface_names.iter().any(|name| {
                name.eq_ignore_ascii_case(iface.name())
                    || iface
                        .friendly_name()
                        .is_some_and(|friendly| name.eq_ignore_ascii_case(friendly))
            })
    })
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

/// Returns `true` if `ip` is in RFC 6598 shared / CGNAT / Tailscale overlay range `100.64.0.0/10`
/// or Tailscale's canonical IPv6 ULA prefix `fd7a:115c:a1e0::/48`.
pub(crate) fn is_cgnat_overlay_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (b & 0b1100_0000) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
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
    if is_excluded_virtual_ip(ip) {
        return false;
    }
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
/// Advertisable addresses on non-excluded virtual tunnel interfaces are classified
/// as [`AddressScope::Overlay`], even inside RFC 1918 or IPv6 ULA.
pub(crate) fn classify_interface_ip_scope(iface: &Interface, ip: IpAddr) -> Option<AddressScope> {
    if is_excluded_virtual_interface(iface) || is_excluded_virtual_ip(ip) {
        return None;
    }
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
            "clash",
            "mihomo",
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
            "clash",
            "mihomo",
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
            "vmware network adapter",
            "virtualbox host-only",
            "virtual switch",
            "default switch",
            "vethernet",
            "wsl",
        ];
        KEYWORDS.iter().any(|kw| lower.contains(kw))
    }

    if has_bridge_name(name) || has_bridge_keyword(name) {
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

/// Returns `true` when an IPv6 link-local source (`fe80::/10`) was selected for a non-link-local
/// IPv6 destination (for example, when a VPN virtual adapter injects an IPv6 leak-prevention
/// blackhole route).
///
/// Link-local-to-link-local LAN/mDNS communication (`fe80:: <-> fe80::`), NAT66 ULA (`fc00::/7`),
/// and loopback (`::1`) all return `false`.
pub fn is_link_local_ipv6_route_mismatch(source: IpAddr, destination: IpAddr) -> bool {
    match (source.to_canonical(), destination.to_canonical()) {
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            src.is_unicast_link_local() && !dst.is_unicast_link_local()
        }
        _ => false,
    }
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

/// Canonical candidate priority key aligned with `docs/specs/network/paths.md`:
/// `PrivateLan (same-subnet / physical) -> Public (IPv6 first) -> Overlay -> off-subnet VirtualBridge / off-subnet private -> other`.
pub fn candidate_priority_key(
    addr: SocketAddr,
    state: Option<&State>,
    peer_ip: Option<IpAddr>,
) -> (u8, u8, u8, u8, SocketAddr) {
    let (scope_rank, same_subnet_rank, tier_rank, _) = socket_addr_scope_rank(addr, state, peer_ip);
    let off_subnet_private = scope_rank == 0
        && ((tier_rank >= 2 && same_subnet_rank > 0)
            || state.is_some_and(|s| !s.is_local_private_lan_subnet(addr.ip(), peer_ip)));
    let bucket = match scope_rank {
        0 if off_subnet_private => 3,
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let family_rank = u8::from(!addr.ip().to_canonical().is_ipv6());
    (bucket, same_subnet_rank, tier_rank, family_rank, addr)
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

/// Internal egress lookup verdict decoupling `address_scope` from `crate::udp`
/// so `address_scope` compiles cleanly on `wasm_browser`.
#[cfg_attr(wasm_browser, allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum EgressLookup {
    Routed {
        index: u32,
        alias: String,
        name: String,
        source_ip: IpAddr,
    },
    Excluded,
    Unknown,
}

#[cfg(not(wasm_browser))]
impl From<crate::udp::UdpEgressVerdict> for EgressLookup {
    fn from(verdict: crate::udp::UdpEgressVerdict) -> Self {
        match verdict {
            crate::udp::UdpEgressVerdict::Routed(route) => Self::Routed {
                index: route.interface_index,
                alias: route.interface_alias,
                name: route.interface_name,
                source_ip: route.source_ip,
            },
            crate::udp::UdpEgressVerdict::Excluded => Self::Excluded,
            crate::udp::UdpEgressVerdict::Unknown => Self::Unknown,
        }
    }
}

#[cfg_attr(wasm_browser, allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoutedEgressKind {
    NonTunnel,
    Tunnel,
    Excluded,
    Unknown,
}

impl State {
    /// Builds a [`State`] from enumerated interfaces and an optional default-route
    /// interface name, applying the unified address-scope classification and ordering.
    pub fn from_interfaces(raw: Vec<Interface>, default_route_interface: Option<String>) -> Self {
        let local_addresses = build_local_addresses(&raw, default_route_interface.as_deref());
        let mut interfaces = HashMap::new();
        let mut non_tunnel_have_v4 = false;
        let mut non_tunnel_have_v6 = false;
        let mut default_tunnel_global_v4 = false;
        let mut default_tunnel_global_v6 = false;

        for iface in raw {
            if iface.is_running() && !is_excluded_virtual_interface(&iface) {
                let is_tunnel = iface.is_tunnel();
                let is_default_tunnel = is_tunnel
                    && is_default_route_match(&iface, default_route_interface.as_deref());
                for pfx in iface.addrs() {
                    if let IpNet::V6 { flags, .. } = &pfx
                        && (flags.tentative || flags.duplicated)
                    {
                        continue;
                    }
                    let addr = pfx.addr().to_canonical();
                    if !is_advertisable_ip(addr) {
                        continue;
                    }
                    if !is_tunnel {
                        match addr {
                            IpAddr::V4(_) => non_tunnel_have_v4 = true,
                            IpAddr::V6(_) => non_tunnel_have_v6 = true,
                        }
                    } else if is_default_tunnel
                        && classify_ip_scope(addr) == Some(AddressScope::Public)
                    {
                        match addr {
                            IpAddr::V4(_) => default_tunnel_global_v4 = true,
                            IpAddr::V6(_) => default_tunnel_global_v6 = true,
                        }
                    }
                }
            }
            interfaces.insert(iface.name().to_string(), iface);
        }

        let have_v4 = non_tunnel_have_v4 || default_tunnel_global_v4;
        let have_v6 = non_tunnel_have_v6 || default_tunnel_global_v6;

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

    /// Returns whether `iface` is eligible for LAN mDNS multicast:
    /// running, non-excluded virtual, non-tunnel, and if [`InterfaceKind::VirtualBridge`]
    /// then either the default-route interface or carrying a real (non-tunnel, non-loopback)
    /// LAN gateway.
    pub fn lan_multicast_interface_eligible(&self, iface: &crate::interfaces::Interface) -> bool {
        if !iface.is_running()
            || is_excluded_virtual_interface(iface)
            || iface.kind() == InterfaceKind::Tunnel
        {
            return false;
        }
        if iface.kind() == InterfaceKind::VirtualBridge {
            return self.is_default_route_interface(iface) || iface.has_lan_gateway();
        }
        true
    }

    /// Classifies a local IP address using this snapshot's interface metadata.
    pub fn classify_local_ip_scope(&self, ip: IpAddr) -> Option<AddressScope> {
        let ip = ip.to_canonical();
        if !is_advertisable_ip(ip) {
            return None;
        }
        let mut found_scope: Option<AddressScope> = None;
        let mut found_excluded = false;
        for iface in self.interfaces.values().filter(|i| i.is_up()) {
            if iface.addrs().any(|net| net.addr().to_canonical() == ip) {
                if is_excluded_virtual_interface(iface) {
                    found_excluded = true;
                    continue;
                }
                let scope = classify_interface_ip_scope(iface, ip)?;
                // Tunnel classification wins if the same IP appears on both a tunnel and regular interface.
                if scope == AddressScope::Overlay {
                    return Some(AddressScope::Overlay);
                }
                found_scope = Some(scope);
            }
        }
        found_scope.or_else(|| (!found_excluded).then(|| classify_ip_scope(ip)).flatten())
    }

    /// Classifies a remote (or local) IP address using this snapshot's tunnel interfaces
    /// so peers reachable inside a local virtual tunnel subnet are classified as [`AddressScope::Overlay`].
    pub fn classify_remote_ip_scope(&self, ip: IpAddr) -> Option<AddressScope> {
        self.classify_path_scope(None, ip)
    }

    /// Classifies an observed path. Only an exact source on one active interface
    /// can override the remote subnet hint. A default gateway alone does not
    /// establish that an off-link peer is routed outside a covering VPN.
    pub fn classify_path_scope(
        &self,
        local_ip: Option<IpAddr>,
        remote_ip: IpAddr,
    ) -> Option<AddressScope> {
        let remote = remote_ip.to_canonical();
        let scope = classify_ip_scope(remote)?;
        if scope == AddressScope::Overlay {
            return Some(scope);
        }
        if let Some(local) = local_ip
            .map(|ip| ip.to_canonical())
            .filter(|ip| ip.is_ipv4() == remote.is_ipv4() && is_advertisable_ip(*ip))
        {
            if is_cgnat_overlay_ip(local) {
                return Some(AddressScope::Overlay);
            }
            let mut owners = self.interfaces.values().filter(|iface| {
                iface.is_up() && iface.addrs().any(|net| net.addr().to_canonical() == local)
            });
            if let Some(iface) = owners.next()
                && owners.next().is_none()
                && !is_excluded_virtual_interface(iface)
            {
                if iface.is_tunnel() {
                    return Some(AddressScope::Overlay);
                }
                if iface.addrs().any(|net| ip_net_contains(&net, remote)) {
                    return Some(scope);
                }
            }
        }

        // Missing or ambiguous source: keep the conservative remote-only hint.
        if self.interfaces.values().any(|iface| {
            iface.is_up()
                && iface.is_tunnel()
                && !is_excluded_virtual_interface(iface)
                && iface.addrs().any(|net| ip_net_contains(&net, remote))
        }) {
            return Some(AddressScope::Overlay);
        }
        Some(scope)
    }

    /// Finds the interface in this snapshot matching OS egress metadata by index first,
    /// then by OS name or friendly alias.
    fn find_interface_by_egress(&self, index: u32, alias: &str, name: &str) -> Option<&Interface> {
        if index != 0
            && let Some(iface) = self
                .interfaces
                .values()
                .find(|iface| iface.index() == index)
        {
            return Some(iface);
        }
        if !name.is_empty()
            && let Some(iface) = self.interfaces.values().find(|iface| {
                iface.name().eq_ignore_ascii_case(name)
                    || iface
                        .friendly_name()
                        .is_some_and(|friendly| friendly.eq_ignore_ascii_case(name))
            })
        {
            return Some(iface);
        }
        if !alias.is_empty()
            && let Some(iface) = self.interfaces.values().find(|iface| {
                iface.name().eq_ignore_ascii_case(alias)
                    || iface
                        .friendly_name()
                        .is_some_and(|friendly| friendly.eq_ignore_ascii_case(alias))
            })
        {
            return Some(iface);
        }
        None
    }

    /// Selects the best usable unicast IP of the requested family on `iface`,
    /// preferring same-subnet addresses (when `dst_ip` is provided), non-deprecated IPv6,
    /// and lower `AddressScope` rank (`PrivateLan < Public < Overlay`).
    fn usable_interface_source_ip(
        iface: &Interface,
        is_ipv6: bool,
        dst_ip: Option<IpAddr>,
    ) -> Option<IpAddr> {
        let dst_ip = dst_ip.map(|ip| ip.to_canonical());
        let require_global_v6 = is_ipv6
            && dst_ip.is_some_and(|dst| classify_ip_scope(dst) == Some(AddressScope::Public));
        iface
            .addrs()
            .filter_map(|net| {
                let (ip, deprecated) = match &net {
                    IpNet::V4(v4) if !is_ipv6 => (IpAddr::V4(v4.addr()), false),
                    IpNet::V6 { net: v6, flags, .. } if is_ipv6 => {
                        if flags.tentative || flags.duplicated {
                            return None;
                        }
                        (IpAddr::V6(v6.addr()), flags.deprecated)
                    }
                    _ => return None,
                };
                let ip = ip.to_canonical();
                if !is_advertisable_ip(ip) || is_excluded_virtual_ip(ip) {
                    return None;
                }
                if require_global_v6 && classify_ip_scope(ip) != Some(AddressScope::Public) {
                    return None;
                }
                let same_subnet_rank = u8::from(
                    !dst_ip.is_some_and(|dst| ip_net_contains(&net, dst)),
                );
                let scope_rank =
                    AddressScope::option_rank(classify_interface_ip_scope(iface, ip));
                Some(((same_subnet_rank, u8::from(deprecated), scope_rank, ip), ip))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, ip)| ip)
    }

    fn has_usable_physical_interface_for_family(&self, is_ipv6: bool) -> bool {
        self.interfaces.values().any(|iface| {
            iface.is_up()
                && !iface.is_tunnel()
                && !is_excluded_virtual_interface(iface)
                && Self::usable_interface_source_ip(iface, is_ipv6, None).is_some()
        })
    }

    fn classify_egress_lookup(&self, verdict: EgressLookup) -> RoutedEgressKind {
        match verdict {
            EgressLookup::Excluded => RoutedEgressKind::Excluded,
            EgressLookup::Unknown => RoutedEgressKind::Unknown,
            EgressLookup::Routed {
                index,
                alias,
                name,
                source_ip,
            } => {
                let source_ip = source_ip.to_canonical();
                if is_excluded_virtual_ip(source_ip) || is_excluded_interface_index(index) {
                    return RoutedEgressKind::Excluded;
                }
                if let Some(iface) = self.find_interface_by_egress(index, &alias, &name) {
                    if is_excluded_virtual_interface(iface) {
                        return RoutedEgressKind::Excluded;
                    }
                    if !iface.is_up() {
                        return RoutedEgressKind::Unknown;
                    }
                    return if iface.is_tunnel() {
                        RoutedEgressKind::Tunnel
                    } else {
                        RoutedEgressKind::NonTunnel
                    };
                }
                if is_excluded_virtual_interface_name(
                    (!name.is_empty()).then_some(name.as_str()),
                    (!alias.is_empty()).then_some(alias.as_str()),
                    None,
                ) {
                    return RoutedEgressKind::Excluded;
                }
                if is_cgnat_overlay_ip(source_ip)
                    || is_tunnel_interface_name(
                        &name,
                        (!alias.is_empty()).then_some(alias.as_str()),
                        None,
                    )
                {
                    RoutedEgressKind::Tunnel
                } else {
                    RoutedEgressKind::Unknown
                }
            }
        }
    }

    fn classify_routed_path_scope_with<F>(
        &self,
        local_ip: Option<IpAddr>,
        pinned_interface_index: Option<u32>,
        remote_ip: IpAddr,
        resolve_egress: F,
    ) -> Option<AddressScope>
    where
        F: FnOnce() -> EgressLookup,
    {
        let remote = remote_ip.to_canonical();
        // Use IP-only classification first so a local VPN TUN with an overlapping
        // RFC1918/ULA CIDR does not override an explicit physical interface pin.
        let base_scope = classify_ip_scope(remote)?;
        if local_ip.is_some_and(is_excluded_virtual_ip) {
            return Some(AddressScope::Overlay);
        }

        let pinned_interface_index = pinned_interface_index.filter(|&idx| idx != 0);
        if pinned_interface_index.is_some_and(is_excluded_interface_index) {
            return Some(AddressScope::Overlay);
        }
        let pinned_iface = pinned_interface_index
            .and_then(|idx| self.interfaces.values().find(|iface| iface.index() == idx));
        if let Some(iface) = pinned_iface {
            if is_excluded_virtual_interface(iface) || iface.is_tunnel() {
                return Some(AddressScope::Overlay);
            }
            if base_scope == AddressScope::Overlay {
                return Some(AddressScope::Overlay);
            }
            if iface.is_up() {
                return Some(base_scope);
            }
        }

        if base_scope == AddressScope::Overlay {
            return Some(AddressScope::Overlay);
        }
        if base_scope == AddressScope::Public {
            if let Some(local) = local_ip {
                return self.classify_path_scope(Some(local), remote);
            }
            return match self.classify_egress_lookup(resolve_egress()) {
                RoutedEgressKind::Excluded => Some(AddressScope::Overlay),
                RoutedEgressKind::Tunnel => {
                    if self.select_physical_bypass_interface(remote).is_some() {
                        self.classify_path_scope(local_ip, remote)
                    } else {
                        Some(AddressScope::Overlay)
                    }
                }
                RoutedEgressKind::NonTunnel | RoutedEgressKind::Unknown => {
                    self.classify_path_scope(local_ip, remote)
                }
            };
        }

        // base_scope == AddressScope::PrivateLan
        match self.classify_egress_lookup(resolve_egress()) {
            RoutedEgressKind::Excluded | RoutedEgressKind::Tunnel => Some(AddressScope::Overlay),
            RoutedEgressKind::NonTunnel => Some(AddressScope::PrivateLan),
            RoutedEgressKind::Unknown => self.classify_path_scope(local_ip, remote),
        }
    }

    #[cfg(test)]
    fn classify_routed_path_scope_with_egress(
        &self,
        local_ip: Option<IpAddr>,
        pinned_interface_index: Option<u32>,
        remote_ip: IpAddr,
        egress: EgressLookup,
    ) -> Option<AddressScope> {
        self.classify_routed_path_scope_with(local_ip, pinned_interface_index, remote_ip, || egress)
    }

    /// Classifies a routed UDP path using pinned interface metadata when set, or
    /// live OS UDP egress routing on native platforms so tunnel-hijacked private
    /// routes (e.g. Tailscale subnet routes or Cisco AnyConnect corporate routes,
    /// including under Windows Weak Host) are accurately classified as [`AddressScope::Overlay`].
    pub fn classify_routed_path_scope(
        &self,
        local_ip: Option<IpAddr>,
        pinned_interface_index: Option<u32>,
        remote_ip: IpAddr,
    ) -> Option<AddressScope> {
        self.classify_routed_path_scope_with(
            local_ip,
            pinned_interface_index,
            remote_ip,
            || {
                #[cfg(not(wasm_browser))]
                {
                    crate::udp::resolve_udp_egress_verdict(
                        SocketAddr::new(remote_ip.to_canonical(), 1),
                        local_ip,
                    )
                    .into()
                }
                #[cfg(wasm_browser)]
                {
                    EgressLookup::Unknown
                }
            },
        )
    }

    /// An on-link or multi-subnet private LAN peer merits a probe whenever the host
    /// has an up non-excluded non-tunnel interface with a usable unicast IP of the
    /// same address family, or an on-link physical interface under a broader tunnel
    /// prefix. This is not evidence that a validated path used that interface.
    pub fn is_private_lan_probe_target(&self, remote: IpAddr) -> bool {
        let remote = remote.to_canonical();
        if is_excluded_virtual_ip(remote) {
            return false;
        }
        match self.classify_remote_ip_scope(remote) {
            Some(AddressScope::PrivateLan) => {
                self.has_usable_physical_interface_for_family(remote.is_ipv6())
            }
            Some(AddressScope::Overlay) if is_private_lan_ip(remote) => {
                self.interfaces.values().any(|iface| {
                    iface.is_running()
                        && !iface.is_tunnel()
                        && !is_excluded_virtual_interface(iface)
                        && iface.addrs().any(|net| {
                            ip_net_contains(&net, remote)
                                && self.classify_path_scope(Some(net.addr()), remote)
                                    == Some(AddressScope::PrivateLan)
                        })
                })
            }
            _ => false,
        }
    }

    fn select_physical_bypass_interface(&self, dst_ip: IpAddr) -> Option<(u32, String, IpAddr)> {
        let dst_ip = dst_ip.to_canonical();
        let is_ipv6 = dst_ip.is_ipv6();
        self.interfaces
            .values()
            .filter(|iface| {
                iface.is_running()
                    && iface.index() != 0
                    && !iface.is_tunnel()
                    && !is_excluded_virtual_interface(iface)
            })
            .filter_map(|iface| {
                let is_default = self.is_default_route_interface(iface);
                let same_subnet = iface.addrs().any(|net| ip_net_contains(&net, dst_ip));
                if iface.is_virtual_bridge() && !is_default && !same_subnet {
                    return None;
                }
                let source_ip = Self::usable_interface_source_ip(iface, is_ipv6, Some(dst_ip))?;
                let same_subnet_rank = u8::from(!same_subnet);
                let tier_rank = match (iface.is_virtual_bridge(), is_default) {
                    (false, true) => 0u8,
                    (false, false) => 1u8,
                    (true, true) => 2u8,
                    (true, false) => 3u8,
                };
                Some((
                    (same_subnet_rank, tier_rank, iface.index(), iface.name()),
                    (iface.index(), iface.name().to_string(), source_ip),
                ))
            })
            .min_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, selected)| selected)
    }

    #[cfg(any(not(wasm_browser), test))]
    fn physical_bypass_for_tunnel_routed_direct_with<F>(
        &self,
        dst: SocketAddr,
        resolve_egress: F,
    ) -> Option<(u32, String, IpAddr)>
    where
        F: FnOnce(SocketAddr) -> EgressLookup,
    {
        let dst_ip = dst.ip().to_canonical();
        // Use IP-only classification so a local VPN TUN with an overlapping
        // RFC1918/ULA CIDR or a hijacked default route (0.0.0.0/0, ::/0) still
        // checks live OS egress routing for physical uplink bypass.
        if !matches!(
            classify_ip_scope(dst_ip),
            Some(AddressScope::PrivateLan | AddressScope::Public)
        ) {
            return None;
        }
        let canonical_dst = SocketAddr::new(dst_ip, dst.port());
        let verdict = resolve_egress(canonical_dst);
        let ipv6_link_local_mismatch = dst_ip.is_ipv6()
            && matches!(
                &verdict,
                EgressLookup::Routed { source_ip, .. }
                    if is_link_local_ipv6_route_mismatch(*source_ip, dst_ip)
            );
        let egress_kind = self.classify_egress_lookup(verdict);
        let ipv6_blackholed =
            dst_ip.is_ipv6() && (egress_kind == RoutedEgressKind::Unknown || ipv6_link_local_mismatch);
        if egress_kind != RoutedEgressKind::Tunnel && !ipv6_blackholed {
            return None;
        }
        self.select_physical_bypass_interface(dst_ip)
    }

    /// Returns a physical bypass `(interface_index, interface_name, source_ip)` when
    /// a direct (`PrivateLan` or `Public`, IPv4 or IPv6) destination would otherwise be
    /// hijacked into a non-excluded tunnel interface (e.g. a full-tunnel VPN capturing
    /// `0.0.0.0/0` / `::/0` or a Tailscale subnet router).
    pub fn physical_bypass_for_tunnel_routed_direct(
        &self,
        dst: SocketAddr,
    ) -> Option<(u32, String, IpAddr)> {
        #[cfg(wasm_browser)]
        {
            let _ = dst;
            None
        }
        #[cfg(not(wasm_browser))]
        {
            let candidate =
                self.physical_bypass_for_tunnel_routed_direct_with(dst, |canonical_dst| {
                    crate::udp::resolve_udp_egress_verdict(canonical_dst, None).into()
                })?;
            #[cfg(windows)]
            {
                let canonical_dst = SocketAddr::new(dst.ip().to_canonical(), dst.port().max(1));
                let verdict: EgressLookup =
                    crate::udp::resolve_udp_egress_verdict(canonical_dst, Some(candidate.2)).into();
                if self.classify_egress_lookup(verdict) != RoutedEgressKind::NonTunnel {
                    return None;
                }
            }
            Some(candidate)
        }
    }

    /// Returns `false` when `local_ip` is a Windows global unicast IPv6 address whose
    /// physical next-hop router is currently unreachable (`RouteMetric >= 4096` / `10051`).
    pub fn is_live_global_ip_routable(&self, local_ip: IpAddr) -> bool {
        #[cfg(windows)]
        {
            let ip = local_ip.to_canonical();
            if ip.is_ipv6() && classify_ip_scope(ip) == Some(AddressScope::Public) {
                let probe_dst: SocketAddr = "[2606:4700:4700::1111]:443"
                    .parse()
                    .expect("valid IPv6 probe destination");
                let verdict: EgressLookup =
                    crate::udp::resolve_udp_egress_verdict(probe_dst, Some(ip)).into();
                return self.classify_egress_lookup(verdict) == RoutedEgressKind::NonTunnel;
            }
            true
        }
        #[cfg(not(windows))]
        {
            let _ = local_ip;
            true
        }
    }

    #[cfg(any(not(wasm_browser), test))]
    fn physical_bypass_for_tunnel_routed_private_with<F>(
        &self,
        dst: SocketAddr,
        resolve_egress: F,
    ) -> Option<(u32, String, IpAddr)>
    where
        F: FnOnce(SocketAddr) -> EgressLookup,
    {
        if classify_ip_scope(dst.ip().to_canonical()) != Some(AddressScope::PrivateLan) {
            return None;
        }
        self.physical_bypass_for_tunnel_routed_direct_with(dst, resolve_egress)
    }

    /// Returns a physical bypass `(interface_index, interface_name, source_ip)` when
    /// a `PrivateLan` destination would otherwise be hijacked into a non-excluded
    /// tunnel interface (e.g. Tailscale subnet router or full-tunnel VPN).
    pub fn physical_bypass_for_tunnel_routed_private(
        &self,
        dst: SocketAddr,
    ) -> Option<(u32, String, IpAddr)> {
        #[cfg(wasm_browser)]
        {
            let _ = dst;
            None
        }
        #[cfg(not(wasm_browser))]
        {
            self.physical_bypass_for_tunnel_routed_private_with(dst, |canonical_dst| {
                crate::udp::resolve_udp_egress_verdict(canonical_dst, None).into()
            })
        }
    }

    #[cfg(any(not(wasm_browser), test))]
    fn source_routed_physical_bypass_works_for_direct_with<F>(
        &self,
        dst: SocketAddr,
        phys_src_ip: IpAddr,
        resolve_egress: F,
    ) -> bool
    where
        F: FnOnce(SocketAddr, Option<IpAddr>) -> EgressLookup,
    {
        let dst_ip = dst.ip().to_canonical();
        let src_ip = phys_src_ip.to_canonical();
        let Some(dst_scope) = classify_ip_scope(dst_ip) else {
            return false;
        };
        if !matches!(dst_scope, AddressScope::PrivateLan | AddressScope::Public)
            || src_ip.is_unspecified()
            || is_excluded_virtual_ip(src_ip)
            || src_ip.is_ipv6() != dst_ip.is_ipv6()
        {
            return false;
        }
        if dst_ip.is_ipv6()
            && dst_scope == AddressScope::Public
            && classify_ip_scope(src_ip) != Some(AddressScope::Public)
        {
            return false;
        }
        let canonical_dst = SocketAddr::new(dst_ip, dst.port());
        self.classify_egress_lookup(resolve_egress(canonical_dst, Some(src_ip)))
            == RoutedEgressKind::NonTunnel
    }

    /// Returns `true` when supplying `phys_src_ip` as the explicit UDP source IP
    /// already causes the OS routing table to select a non-tunnel physical interface
    /// for a `PrivateLan` or `Public` destination.
    pub fn source_routed_physical_bypass_works_for_direct(
        &self,
        dst: SocketAddr,
        phys_src_ip: IpAddr,
    ) -> bool {
        #[cfg(wasm_browser)]
        {
            let _ = (dst, phys_src_ip);
            false
        }
        #[cfg(not(wasm_browser))]
        {
            self.source_routed_physical_bypass_works_for_direct_with(
                dst,
                phys_src_ip,
                |canonical_dst, src_ip| {
                    crate::udp::resolve_udp_egress_verdict(canonical_dst, src_ip).into()
                },
            )
        }
    }

    #[cfg(any(not(wasm_browser), test))]
    fn source_routed_physical_bypass_works_with<F>(
        &self,
        dst: SocketAddr,
        phys_src_ip: IpAddr,
        resolve_egress: F,
    ) -> bool
    where
        F: FnOnce(SocketAddr, Option<IpAddr>) -> EgressLookup,
    {
        if classify_ip_scope(dst.ip().to_canonical()) != Some(AddressScope::PrivateLan) {
            return false;
        }
        self.source_routed_physical_bypass_works_for_direct_with(dst, phys_src_ip, resolve_egress)
    }

    /// Returns `true` when supplying `phys_src_ip` as the explicit UDP source IP
    /// already causes the OS routing table to select a non-tunnel physical interface
    /// (e.g. Windows `GetBestRoute2` with `src = 192.168.5.165` bypassing a Tailscale
    /// subnet route). In that case, opening a path on the primary UDP socket with
    /// `local = Some(phys_src_ip)` both bypasses the tunnel and reuses the primary
    /// advertised port so any stateful router pinhole punched by the peer matches.
    pub fn source_routed_physical_bypass_works(
        &self,
        dst: SocketAddr,
        phys_src_ip: IpAddr,
    ) -> bool {
        #[cfg(wasm_browser)]
        {
            let _ = (dst, phys_src_ip);
            false
        }
        #[cfg(not(wasm_browser))]
        {
            self.source_routed_physical_bypass_works_with(
                dst,
                phys_src_ip,
                |canonical_dst, src_ip| {
                    crate::udp::resolve_udp_egress_verdict(canonical_dst, src_ip).into()
                },
            )
        }
    }

    /// Returns all advertisable local IP candidates ordered deterministically:
    /// `PrivateLan` (default-route physical -> other physical -> local virtual bridges)
    /// -> `Public` -> `Overlay`.
    pub fn ordered_local_candidates(&self) -> Vec<LocalCandidate> {
        self.local_candidates()
    }

    /// Returns advertisable local candidates in canonical priority order.
    pub fn local_candidates(&self) -> Vec<LocalCandidate> {
        self.ordered_local_candidates_for_peer(None)
    }

    /// Returns all advertisable local IP candidates ordered for an optional peer IP.
    ///
    /// When `peer_ip` falls inside a non-tunnel local virtual bridge subnet, that matching
    /// local bridge address is promoted ahead of unrelated interfaces so same-subnet
    /// local VM / WSL / container peers remain directly reachable.
    pub fn ordered_local_candidates_for_peer(
        &self,
        peer_ip: Option<IpAddr>,
    ) -> Vec<LocalCandidate> {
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
        self.socket_addr_priority_for_scope(addr, peer_ip, scope)
    }

    /// Apply interface and subnet tie-breakers without replacing an observed
    /// path scope or a probe priority with a remote-only guess.
    pub fn socket_addr_priority_for_scope(
        &self,
        addr: SocketAddr,
        peer_ip: Option<IpAddr>,
        scope: Option<AddressScope>,
    ) -> (u8, u8, u8, SocketAddr) {
        let ip = addr.ip().to_canonical();
        let peer_ip = peer_ip.map(|ip| ip.to_canonical());
        let scope_rank = AddressScope::option_rank(scope);
        if scope != Some(AddressScope::PrivateLan) {
            let tier = self.best_interface_tier_for_ip(ip).unwrap_or(1);
            return (scope_rank, 1, tier, addr);
        }

        let mut best_same_subnet = 1u8;
        let mut best_tier: Option<u8> = None;
        for iface in self
            .interfaces
            .values()
            .filter(|i| i.is_up() && !i.is_tunnel())
        {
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

    /// Returns `true` when `ip` belongs to any up local non-tunnel interface subnet
    /// (excluding non-default virtual bridges unless `peer_ip` shares that bridge subnet).
    pub fn is_local_private_lan_subnet(&self, ip: IpAddr, peer_ip: Option<IpAddr>) -> bool {
        let ip = ip.to_canonical();
        let peer_ip = peer_ip.map(|p| p.to_canonical());
        for iface in self
            .interfaces
            .values()
            .filter(|i| i.is_up() && !i.is_tunnel() && !is_excluded_virtual_interface(i))
        {
            let is_non_default_bridge =
                iface.is_virtual_bridge() && !self.is_default_route_interface(iface);
            for net in iface.addrs() {
                if net.addr().to_canonical() == ip || ip_net_contains(&net, ip) {
                    if !is_non_default_bridge {
                        return true;
                    }
                    if peer_ip.is_some_and(|peer| ip_net_contains(&net, peer)) {
                        return true;
                    }
                }
            }
        }
        false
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

    /// Returns advertisable local IP addresses residing on up, non-excluded
    /// physical regular interfaces (`InterfaceKind::Regular`) and external
    /// [`InterfaceKind::VirtualBridge`] interfaces that either carry the default
    /// route or have a real LAN gateway (e.g. Hyper-V external switch
    /// `vEthernet (bridge)`), ordered by canonical address-scope priority.
    ///
    /// Excludes non-default/no-gateway virtual bridges (WSL2/Docker/VMware/etc.),
    /// virtual tunnels (Tailscale/WireGuard/Clash/MioCube/etc.), loopback, APIPA
    /// (`169.254.0.0/16`), link-local (`fe80::/10`), and Fake-IP (`198.18.0.0/15`).
    pub fn physical_regular_ips(&self) -> Vec<IpAddr> {
        let regular_ifaces: Vec<&Interface> = self
            .interfaces
            .values()
            .filter(|i| {
                i.is_running()
                    && !is_excluded_virtual_interface(i)
                    && (i.kind() == InterfaceKind::Regular
                        || (i.kind() == InterfaceKind::VirtualBridge
                            && (self.is_default_route_interface(i) || i.has_lan_gateway())))
            })
            .collect();
        order_interface_candidates(
            &regular_ifaces,
            self.default_route_interface.as_deref(),
            None,
        )
        .into_iter()
        .map(|c| c.ip)
        .collect()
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
    if iface.is_default_route() {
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
    for iface in interfaces
        .iter()
        .copied()
        .filter(|i| i.is_running() && i.is_tunnel() && !is_excluded_virtual_interface(i))
    {
        for net in iface.addrs() {
            tunnel_ips.insert(net.addr().to_canonical());
        }
    }

    let mut ranked: Vec<((u8, u8, u8, u8, IpAddr), LocalCandidate)> = Vec::new();
    for iface in interfaces
        .iter()
        .copied()
        .filter(|i| i.is_running() && !is_excluded_virtual_interface(i))
    {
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
                (
                    scope.rank(),
                    same_subnet_rank,
                    tier_rank,
                    deprecated_rank,
                    ip,
                ),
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

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::interfaces::{Ipv4Net, Ipv6AddrFlags, Ipv6Net};

    #[test]
    fn virtual_exclusions_are_scoped_and_preserve_other_tunnels() {
        let v4 = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let v6 = |s: &str| s.parse::<Ipv6Addr>().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let iface = |name: &str, index, kind, addrs: &[&str]| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                index,
                kind,
                is_up: true,
                addrs: addrs
                    .iter()
                    .map(|addr| match ip(addr) {
                        IpAddr::V4(addr) => IpNet::V4(Ipv4Net::new(addr, 32).unwrap()),
                        IpAddr::V6(addr) => IpNet::V6 {
                            net: Ipv6Net::new(addr, 128).unwrap(),
                            scope_id: 0,
                            flags: Ipv6AddrFlags::default(),
                        },
                    })
                    .collect(),
                ..Default::default()
            })
        };
        let tailscale = iface("tailscale0", 10, InterfaceKind::Tunnel, &["100.64.1.2"]);
        assert_eq!(
            classify_interface_ip_scope(&tailscale, ip("100.64.1.2")),
            Some(AddressScope::Overlay)
        );
        let tunnel = iface("miocube0", 77, InterfaceKind::Tunnel, &["198.51.101.2"]);
        let regular = iface(
            "exclusion-test-physical",
            4_000_000_001,
            InterfaceKind::Regular,
            &[
                "100.127.250.2",
                "192.168.249.2",
                "fd99:dead:beef:1::1",
                "192.168.1.10",
                "198.51.101.1",
            ],
        );
        let state = State::from_interfaces(vec![tailscale, tunnel, regular], None);
        let spec = VirtualNetworkExclusionSpec {
            interface_names: vec!["MIOCUBE0".into()],
            interface_indices: vec![77],
            ipv4_cidrs: vec![(v4("100.127.250.0"), 24), (v4("192.168.249.0"), 24)],
            ipv6_cidrs: vec![(v6("fd99:dead:beef::"), 48)],
        };
        let epoch = virtual_network_exclusion_epoch();
        let guard = register_virtual_network_exclusion(spec);
        assert!(virtual_network_exclusion_epoch() > epoch);
        for address in [
            "100.127.250.2",
            "::ffff:100.127.250.2",
            "192.168.249.2",
            "fd99:dead:beef::1",
            "fd99:dead:beef:1234:5678::c000:201",
        ] {
            assert!(is_excluded_virtual_ip(ip(address)), "{address}");
            assert!(!is_advertisable_ip(ip(address)), "{address}");
        }
        for address in ["192.168.1.10", "198.51.101.1", "1.1.1.1", "100.64.1.2"] {
            assert!(is_advertisable_ip(ip(address)), "{address}");
        }
        let expected = vec![ip("192.168.1.10"), ip("198.51.101.1"), ip("100.64.1.2")];
        assert_eq!(state.ordered_local_ips(), expected);
        assert_eq!(
            state
                .local_candidates()
                .iter()
                .map(|c| c.ip)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(state.classify_local_ip_scope(ip("198.51.101.2")), None);
        assert_eq!(state.classify_local_ip_scope(ip("100.127.250.2")), None);

        let second = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            ipv4_cidrs: vec![(v4("100.127.250.0"), 24)],
            ..Default::default()
        });
        guard.update(VirtualNetworkExclusionSpec::default());
        assert!(is_excluded_virtual_ip(ip("100.127.250.2")));
        assert!(!is_excluded_virtual_ip(ip("192.168.249.2")));
        drop(second);
        assert!(!is_excluded_virtual_ip(ip("100.127.250.2")));
        drop(guard);
        assert!(state.ordered_local_ips().contains(&ip("100.127.250.2")));
        assert!(is_advertisable_ip(ip("fd99:dead:beef::1")));
        assert!(
            state
                .ordered_local_ips()
                .contains(&ip("fd99:dead:beef:1::1"))
        );
        assert_eq!(
            state.classify_local_ip_scope(ip("100.64.1.2")),
            Some(AddressScope::Overlay)
        );
    }

    #[test]
    fn reserved_miocube_tunnels_and_registered_interface_identifiers() {
        let make = |name: &str, friendly: Option<&str>, description: Option<&str>, index, kind| {
            Interface::from_spec(InterfaceSpec {
                name: name.into(),
                friendly_name: friendly.map(str::to_string),
                description: description.map(str::to_string),
                index,
                kind,
                ..Default::default()
            })
        };
        assert!(is_excluded_virtual_interface(&make(
            "MiOcUbE0",
            None,
            None,
            1,
            InterfaceKind::Tunnel
        )));
        assert!(is_excluded_virtual_interface(&make(
            "guid",
            None,
            Some("MioCube Wintun adapter"),
            2,
            InterfaceKind::Regular
        )));
        assert!(!is_excluded_virtual_interface(&make(
            "miocube-regular",
            None,
            None,
            3,
            InterfaceKind::Regular
        )));
        for name in ["tailscale0", "wg0", "utun0"] {
            assert!(!is_excluded_virtual_interface(&make(
                name,
                None,
                None,
                3,
                InterfaceKind::Tunnel
            )));
        }
        let guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            interface_names: vec!["unIque-test-friendly-name".into()],
            interface_indices: vec![0, 4_000_000_002],
            ..Default::default()
        });
        assert!(is_excluded_virtual_interface(&make(
            "guid",
            Some("UNIQUE-TEST-FRIENDLY-NAME"),
            None,
            4,
            InterfaceKind::Regular
        )));
        assert!(is_excluded_virtual_interface(&make(
            "unique-test-index",
            None,
            None,
            4_000_000_002,
            InterfaceKind::Regular
        )));
        assert!(!is_excluded_virtual_interface(&make(
            "unique-test-zero",
            None,
            None,
            0,
            InterfaceKind::Regular
        )));
        drop(guard);
        assert!(!is_excluded_virtual_interface(&make(
            "unique-test-index",
            None,
            None,
            4_000_000_002,
            InterfaceKind::Regular
        )));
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
            classify_ip_scope(IpAddr::V6(
                "2001:4860:4860::8888".parse::<Ipv6Addr>().unwrap()
            )),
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
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap(),
            )],
        );
        // WireGuard / corporate VPN carrying an RFC 1918 address MUST stay Overlay!
        let wg_rfc1918 = make_iface(
            "wg0",
            None,
            Some("WireGuard Tunnel"),
            11,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap(),
            )],
        );
        // Local virtual bridge without default gateway (e.g. WSL / Docker)
        let wsl_bridge = make_iface(
            "{GUID-WSL}",
            Some("vEthernet (WSL)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
            )],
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
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(93, 184, 216, 9), 24).unwrap(),
            )],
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
        let for_wsl_peer =
            state.ordered_local_ips_for_peer(Some(IpAddr::V4(Ipv4Addr::new(172, 24, 16, 88))));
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
            ("clash0", Some("Clash"), Some("Clash Tunnel")),
            ("mihomo0", Some("Mihomo"), None),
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
            (
                "{GUID}",
                Some("Ethernet"),
                Some("Intel(R) Ethernet Controller"),
            ),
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
            ("{GUID}", Some("VMware Network Adapter VMnet8"), None),
        ] {
            assert!(
                is_virtual_bridge_interface_name(name, friendly, desc),
                "expected virtual bridge: {name} / {friendly:?} / {desc:?}"
            );
        }
    }

    #[test]
    fn link_local_ipv6_route_mismatch_preserves_lan_and_nat66() {
        let ll_a: IpAddr = "fe80::37ce:9a67:d3a:b053".parse().unwrap();
        let ll_b: IpAddr = "fe80::1".parse().unwrap();
        let gua: IpAddr = "2408:8409:1823:b0c:1c4e:c6f3:8d8b:cf84".parse().unwrap();
        let relay_v6: IpAddr = "2a01:4ff:2f0:29c1::1".parse().unwrap();
        let ula: IpAddr = "fd00:1234::1".parse().unwrap();
        let lo_v6: IpAddr = "::1".parse().unwrap();
        let v4: IpAddr = "192.168.1.6".parse().unwrap();

        assert!(is_link_local_ipv6_route_mismatch(ll_a, relay_v6));
        assert!(is_link_local_ipv6_route_mismatch(ll_a, gua));
        assert!(is_link_local_ipv6_route_mismatch(ll_a, ula));
        assert!(!is_link_local_ipv6_route_mismatch(ll_a, ll_b));
        assert!(!is_link_local_ipv6_route_mismatch(ula, relay_v6));
        assert!(!is_link_local_ipv6_route_mismatch(gua, relay_v6));
        assert!(!is_link_local_ipv6_route_mismatch(lo_v6, lo_v6));
        assert!(!is_link_local_ipv6_route_mismatch(v4, "1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn candidate_priority_key_orders_lan_public_v6_overlay_bridge_and_remote_private() {
        let mk = |name: &str, index: u32, kind: InterfaceKind, is_default_route: bool, v4: Ipv4Addr, prefix: u8| {
            Interface::from_spec(InterfaceSpec {
                name: name.into(),
                friendly_name: None,
                description: None,
                index,
                kind,
                is_up: true,
                is_default_route,
                mac_addr: None,
                addrs: vec![IpNet::V4(Ipv4Net::new(v4, prefix).unwrap())],
            })
        };
        let state = State::from_interfaces(
            vec![
                mk("eth0", 1, InterfaceKind::Regular, true, Ipv4Addr::new(192, 168, 1, 6), 24),
                mk("docker0", 2, InterfaceKind::VirtualBridge, false, Ipv4Addr::new(172, 18, 0, 1), 16),
                mk("tailscale0", 3, InterfaceKind::Tunnel, false, Ipv4Addr::new(100, 64, 10, 8), 32),
                mk("vpn0", 4, InterfaceKind::Tunnel, false, Ipv4Addr::new(172, 29, 195, 110), 16),
            ],
            Some("eth0".into()),
        );
        let lan: SocketAddr = "192.168.1.89:4000".parse().unwrap();
        let pub_v6: SocketAddr = "[2408:8409:1823:b0c::1]:4000".parse().unwrap();
        let pub_v4: SocketAddr = "114.254.0.148:4000".parse().unwrap();
        let vpn_overlay: SocketAddr = "172.29.211.72:4000".parse().unwrap();
        let ts_overlay: SocketAddr = "100.64.10.9:4000".parse().unwrap();
        let bridge: SocketAddr = "172.18.0.1:4000".parse().unwrap();
        let remote_bridge: SocketAddr = "172.23.224.1:4000".parse().unwrap();

        let mut addrs = vec![
            remote_bridge,
            bridge,
            ts_overlay,
            vpn_overlay,
            pub_v4,
            pub_v6,
            lan,
        ];
        addrs.sort_by_key(|addr| candidate_priority_key(*addr, Some(&state), None));
        assert_eq!(addrs[0], lan);
        assert_eq!(addrs[1], pub_v6);
        assert_eq!(addrs[2], pub_v4);
        assert!(addrs[3..5].contains(&vpn_overlay) && addrs[3..5].contains(&ts_overlay));
        assert!(addrs[5..7].contains(&bridge) && addrs[5..7].contains(&remote_bridge));

        // Same-subnet bridge peer promotes bridge back into PrivateLan ahead of Public.
        let mut same_subnet = vec![pub_v6, bridge];
        same_subnet.sort_by_key(|addr| {
            candidate_priority_key(*addr, Some(&state), Some("172.18.0.2".parse().unwrap()))
        });
        assert_eq!(same_subnet, vec![bridge, pub_v6]);
    }

    #[test]
    fn routed_path_scope_and_physical_bypass_handle_multi_vpn_and_bridges() {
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

        // Scenario 1: Tailscale subnet router hijacks 192.168.4.0/24 on a host with
        // Hyper-V external switch `vEthernet (bridge)` as default route (192.168.5.165/24)
        // plus a non-default `vEthernet (WSL)` bridge (172.24.16.1/20).
        let hyperv_bridge = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
            )],
        );
        let wsl_bridge = make_iface(
            "{GUID-WSL}",
            Some("vEthernet (WSL)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            15,
            InterfaceKind::VirtualBridge,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
            )],
        );
        let tailscale = make_iface(
            "{GUID-TS}",
            Some("Tailscale"),
            Some("Tailscale Tunnel"),
            20,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap(),
            )],
        );
        let anyconnect = make_iface(
            "{GUID-AC}",
            Some("Cisco AnyConnect"),
            Some("Cisco AnyConnect Secure Mobility Client Virtual Miniport Adapter"),
            21,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 99, 0, 5), 24).unwrap(),
            )],
        );
        let state = State::from_interfaces(
            vec![hyperv_bridge, wsl_bridge, tailscale, anyconnect],
            Some("vEthernet (bridge)".to_string()),
        );

        let peer_lan_other_subnet = IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5));
        let local_bridge_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165));
        let ts_src = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));

        // Off-subnet LAN peer remains a valid PrivateLan probe target when host has
        // an up non-tunnel IPv4 interface, while IPv6 ULA has no IPv6 host interface.
        assert!(state.is_private_lan_probe_target(peer_lan_other_subnet));
        assert!(!state.is_private_lan_probe_target(
            IpAddr::V6("fd00:1234::5".parse().unwrap())
        ));

        let routed = |index, alias: &str, name: &str, source_ip| EgressLookup::Routed {
            index,
            alias: alias.to_string(),
            name: name.to_string(),
            source_ip,
        };

        // Windows Weak-Host case: local_ip is physical 192.168.5.165, unpinned,
        // but OS egress routes 192.168.4.5 into Tailscale -> must classify as Overlay!
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(local_bridge_ip),
                None,
                peer_lan_other_subnet,
                routed(20, "Tailscale", "tunnel_1", ts_src),
            ),
            Some(AddressScope::Overlay)
        );

        // Cisco AnyConnect routing remote corporate 192.168.1.50 with local_ip = None -> Overlay!
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                None,
                None,
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                routed(
                    21,
                    "Cisco AnyConnect",
                    "tunnel_2",
                    IpAddr::V4(Ipv4Addr::new(10, 99, 0, 5)),
                ),
            ),
            Some(AddressScope::Overlay)
        );

        // Excluded egress verdict must fail closed to Overlay (never falling back to PrivateLan).
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(local_bridge_ip),
                None,
                peer_lan_other_subnet,
                EgressLookup::Excluded,
            ),
            Some(AddressScope::Overlay)
        );

        // Once pinned to Hyper-V default-route `vEthernet (bridge)` (index 12),
        // the exact same peer classifies as PrivateLan!
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(local_bridge_ip),
                Some(12),
                peer_lan_other_subnet,
                routed(20, "Tailscale", "tunnel_1", ts_src),
            ),
            Some(AddressScope::PrivateLan)
        );

        // Public peer pinned to a tunnel interface upgrades to Overlay; unpinned stays Public.
        let public_peer = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                None,
                Some(20),
                public_peer,
                EgressLookup::Unknown,
            ),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                None,
                Some(12),
                public_peer,
                EgressLookup::Unknown,
            ),
            Some(AddressScope::Public)
        );

        // Physical bypass triggers for Tailscale-hijacked 192.168.4.5 and selects
        // default-route `vEthernet (bridge)` (skipping non-default `vEthernet (WSL)`).
        let dst = SocketAddr::new(peer_lan_other_subnet, 41234);
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(dst, |_| {
                routed(20, "Tailscale", "tunnel_1", ts_src)
            }),
            Some((12, "{GUID-BRIDGE}".into(), local_bridge_ip))
        );

        // When OS already routes out the non-tunnel bridge, no bypass is needed.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(dst, |_| {
                routed(12, "vEthernet (bridge)", "{GUID-BRIDGE}", local_bridge_ip)
            }),
            None
        );

        // When OS route lookup returns Unknown (e.g. macOS) or Excluded, bypass MUST NOT trigger.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(dst, |_| EgressLookup::Unknown),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(dst, |_| EgressLookup::Excluded),
            None
        );

        // Non-default WSL bridge is NEVER chosen for off-subnet traffic, even if it is the
        // only non-tunnel interface, UNLESS its subnet directly contains dst.ip().
        let wsl_only_state = State::from_interfaces(
            vec![
                make_iface(
                    "{GUID-WSL}",
                    Some("vEthernet (WSL)"),
                    Some("Hyper-V Virtual Ethernet Adapter"),
                    15,
                    InterfaceKind::VirtualBridge,
                    false,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
                    )],
                ),
                make_iface(
                    "tailscale0",
                    Some("Tailscale"),
                    None,
                    20,
                    InterfaceKind::Tunnel,
                    false,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap(),
                    )],
                ),
            ],
            None,
        );
        assert_eq!(
            wsl_only_state.physical_bypass_for_tunnel_routed_private_with(dst, |_| {
                routed(20, "Tailscale", "tailscale0", ts_src)
            }),
            None
        );
        let wsl_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 24, 16, 42)), 5000);
        assert_eq!(
            wsl_only_state.physical_bypass_for_tunnel_routed_private_with(wsl_peer, |_| {
                routed(20, "Tailscale", "tailscale0", ts_src)
            }),
            Some((
                15,
                "{GUID-WSL}".into(),
                IpAddr::V4(Ipv4Addr::new(172, 24, 16, 1))
            ))
        );

        // Regular default-route NIC beats secondary Regular NIC and default-route VirtualBridge.
        let mixed_state = State::from_interfaces(
            vec![
                make_iface(
                    "br0",
                    Some("vEthernet (bridge)"),
                    None,
                    12,
                    InterfaceKind::VirtualBridge,
                    true,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 10), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "eth1",
                    None,
                    None,
                    11,
                    InterfaceKind::Regular,
                    false,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(192, 168, 6, 10), 24).unwrap(),
                    )],
                ),
                make_iface(
                    "eth0",
                    None,
                    None,
                    10,
                    InterfaceKind::Regular,
                    true,
                    vec![IpNet::V4(
                        Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 10), 24).unwrap(),
                    )],
                ),
            ],
            Some("eth0".into()),
        );
        assert_eq!(
            mixed_state.select_physical_bypass_interface(peer_lan_other_subnet),
            Some((10, "eth0".into(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))))
        );
    }

    #[test]
    fn vpn_tun_overlapping_rfc1918_prefix_preserves_pinned_lan_and_physical_bypass() {
        let wifi = Interface::from_spec(InterfaceSpec {
            name: "{GUID-WIFI}".to_string(),
            friendly_name: Some("Wi-Fi".to_string()),
            description: Some("Intel(R) Wi-Fi 6E AX211".to_string()),
            index: 11,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
            )],
            kind: InterfaceKind::Regular,
            is_default_route: true,
        });
        let vpn_tun = Interface::from_spec(InterfaceSpec {
            name: "tun0".to_string(),
            friendly_name: Some("Corporate VPN".to_string()),
            description: Some("WireGuard Tunnel".to_string()),
            index: 25,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 4, 10), 24).unwrap(),
            )],
            kind: InterfaceKind::Tunnel,
            is_default_route: false,
        });
        let miocube_tun = Interface::from_spec(InterfaceSpec {
            name: "miocube0".to_string(),
            friendly_name: Some("MioCube".to_string()),
            description: Some("MioCube Wintun Tunnel".to_string()),
            index: 77,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 200, 0, 1), 24).unwrap(),
            )],
            kind: InterfaceKind::Tunnel,
            is_default_route: false,
        });

        let state = State::from_interfaces(vec![wifi, vpn_tun, miocube_tun], Some("Wi-Fi".into()));
        let peer_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 4, 5));
        let peer_dst = SocketAddr::new(peer_ip, 41234);
        let wifi_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165));
        let tun_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 4, 10));

        // Static remote classification still treats the VPN TUN's covering CIDR as Overlay.
        assert_eq!(
            state.classify_remote_ip_scope(peer_ip),
            Some(AddressScope::Overlay)
        );

        // Explicitly pinned physical `Wi-Fi` socket MUST classify as PrivateLan despite
        // the overlapping `192.168.4.10/24` CIDR on `tun0`.
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                Some(11),
                peer_ip,
                EgressLookup::Routed {
                    index: 25,
                    alias: "Corporate VPN".into(),
                    name: "tun0".into(),
                    source_ip: tun_ip,
                },
            ),
            Some(AddressScope::PrivateLan)
        );

        // Unpinned socket routed into `tun0` classifies as Overlay, while unpinned routed
        // directly out `Wi-Fi` classifies as PrivateLan.
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                None,
                peer_ip,
                EgressLookup::Routed {
                    index: 25,
                    alias: "Corporate VPN".into(),
                    name: "tun0".into(),
                    source_ip: tun_ip,
                },
            ),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                None,
                peer_ip,
                EgressLookup::Routed {
                    index: 11,
                    alias: "Wi-Fi".into(),
                    name: "{GUID-WIFI}".into(),
                    source_ip: wifi_ip,
                },
            ),
            Some(AddressScope::PrivateLan)
        );

        // Excluded pinned interface or excluded egress verdict must fail closed to Overlay.
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                Some(77),
                peer_ip,
                EgressLookup::Unknown,
            ),
            Some(AddressScope::Overlay)
        );
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                None,
                peer_ip,
                EgressLookup::Excluded,
            ),
            Some(AddressScope::Overlay)
        );

        // CGNAT stays Overlay even when pinned to physical `Wi-Fi`.
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                Some(11),
                IpAddr::V4(Ipv4Addr::new(100, 64, 1, 5)),
                EgressLookup::Unknown,
            ),
            Some(AddressScope::Overlay)
        );

        // Non-advertisable destinations keep returning None.
        assert_eq!(
            state.classify_routed_path_scope_with_egress(
                Some(wifi_ip),
                Some(11),
                IpAddr::V4(Ipv4Addr::new(198, 18, 0, 5)),
                EgressLookup::Unknown,
            ),
            None
        );

        // Physical bypass MUST trigger when unpinned OS egress routes `192.168.4.5` into
        // `tun0`, even though `tun0`'s `192.168.4.10/24` CIDR covers `192.168.4.5`!
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(peer_dst, |_| {
                EgressLookup::Routed {
                    index: 25,
                    alias: "Corporate VPN".into(),
                    name: "tun0".into(),
                    source_ip: tun_ip,
                }
            }),
            Some((11, "{GUID-WIFI}".into(), wifi_ip))
        );

        // Excluded interface, Excluded verdict, Unknown verdict, and physical routes must NOT bypass.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(peer_dst, |_| {
                EgressLookup::Routed {
                    index: 77,
                    alias: "MioCube".into(),
                    name: "miocube0".into(),
                    source_ip: IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)),
                }
            }),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(peer_dst, |_| {
                EgressLookup::Excluded
            }),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(peer_dst, |_| {
                EgressLookup::Unknown
            }),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(peer_dst, |_| {
                EgressLookup::Routed {
                    index: 11,
                    alias: "Wi-Fi".into(),
                    name: "{GUID-WIFI}".into(),
                    source_ip: wifi_ip,
                }
            }),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 5)), 41234),
                |_| EgressLookup::Routed {
                    index: 25,
                    alias: "Corporate VPN".into(),
                    name: "tun0".into(),
                    source_ip: tun_ip,
                },
            ),
            None
        );

        // Source-routed physical bypass succeeds only when the OS resolves
        // `(dst, Some(phys_src_ip))` to a non-tunnel physical interface.
        assert!(state.source_routed_physical_bypass_works_with(peer_dst, wifi_ip, |_, src| {
            assert_eq!(src, Some(wifi_ip));
            EgressLookup::Routed {
                index: 11,
                alias: "Wi-Fi".into(),
                name: "{GUID-WIFI}".into(),
                source_ip: wifi_ip,
            }
        }));
        assert!(!state.source_routed_physical_bypass_works_with(peer_dst, wifi_ip, |_, _| {
            EgressLookup::Routed {
                index: 25,
                alias: "Corporate VPN".into(),
                name: "tun0".into(),
                source_ip: tun_ip,
            }
        }));
        assert!(!state.source_routed_physical_bypass_works_with(peer_dst, wifi_ip, |_, _| {
            EgressLookup::Unknown
        }));
    }

    #[test]
    fn physical_regular_ips_excludes_virtual_adapters_apipa_and_fake_ip() {
        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
                          is_up: bool,
                          addrs: Vec<IpNet>| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: friendly.map(str::to_string),
                description: desc.map(str::to_string),
                index,
                is_up,
                mac_addr: None,
                addrs,
                kind,
                is_default_route: false,
            })
        };

        let virtual_and_offline_only = vec![
            make_iface(
                "{GUID-WSL}",
                Some("vEthernet (WSL)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
                10,
                InterfaceKind::Regular,
                true,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
                )],
            ),
            make_iface(
                "docker0",
                None,
                None,
                11,
                InterfaceKind::Regular,
                true,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                )],
            ),
            make_iface(
                "{GUID-VMWARE}",
                Some("VMware Network Adapter VMnet8"),
                None,
                12,
                InterfaceKind::Regular,
                true,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(192, 168, 88, 1), 24).unwrap(),
                )],
            ),
            make_iface(
                "tailscale0",
                Some("Tailscale"),
                Some("Tailscale Tunnel"),
                13,
                InterfaceKind::Regular,
                true,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new("fd7a:115c:a1e0::1".parse::<Ipv6Addr>().unwrap(), 128)
                            .unwrap(),
                        scope_id: 0,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
            ),
            make_iface(
                "wg0",
                None,
                Some("WireGuard Tunnel"),
                14,
                InterfaceKind::Regular,
                true,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap(),
                )],
            ),
            make_iface(
                "clash0",
                Some("Clash"),
                None,
                15,
                InterfaceKind::Regular,
                true,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 1), 15).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 0, 0, 1), 24).unwrap()),
                ],
            ),
            make_iface(
                "miocube0",
                Some("MioCube"),
                Some("MioCube Wintun Tunnel"),
                16,
                InterfaceKind::Tunnel,
                true,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 200, 0, 1), 24).unwrap(),
                )],
            ),
            make_iface(
                "lo",
                None,
                None,
                1,
                InterfaceKind::Regular,
                true,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).unwrap(),
                        scope_id: 0,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
            ),
            // Unplugged physical Ethernet (down)
            make_iface(
                "eth0",
                Some("Ethernet"),
                Some("Intel(R) Ethernet Controller"),
                2,
                InterfaceKind::Regular,
                false,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 50), 24).unwrap(),
                )],
            ),
            // Physical Wi-Fi up with only APIPA, Fake-IP, and link-local IPv6
            make_iface(
                "wlan0",
                Some("Wi-Fi"),
                Some("Intel(R) Wi-Fi 6E AX211"),
                3,
                InterfaceKind::Regular,
                true,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 10, 20), 16).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 7), 15).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new("fe80::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                        scope_id: 3,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
            ),
        ];

        let offline_state = State::from_interfaces(virtual_and_offline_only.clone(), None);
        assert!(
            offline_state.physical_regular_ips().is_empty(),
            "virtual bridges, tunnels, APIPA, Fake-IP, loopback, and down NICs must not report physical local IPs"
        );
        // Existing `LocalAddresses.regular` keeps its candidate/routing semantics intact.
        assert!(!offline_state.local_addresses.regular.is_empty());

        let mut online_ifaces = virtual_and_offline_only;
        online_ifaces.push(make_iface(
            "enp3s0",
            Some("Ethernet 2"),
            Some("Realtek PCIe GbE Family Controller"),
            4,
            InterfaceKind::Regular,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 50), 24).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 1, 2), 16).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 8), 15).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::2".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                    scope_id: 4,
                    flags: Ipv6AddrFlags::default(),
                },
                IpNet::V6 {
                    net: Ipv6Net::new(
                        "2408:8409:1823:b0c::5".parse::<Ipv6Addr>().unwrap(),
                        64,
                    )
                    .unwrap(),
                    scope_id: 0,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        ));
        let online_state = State::from_interfaces(online_ifaces, Some("enp3s0".to_string()));
        assert_eq!(
            online_state.physical_regular_ips(),
            vec![
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                IpAddr::V6("2408:8409:1823:b0c::5".parse::<Ipv6Addr>().unwrap()),
            ]
        );
    }

    #[test]
    fn have_v4_and_have_v6_ignore_excluded_and_ula_overlay_tunnels_but_allow_default_global_tunnel()
    {
        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
                          is_default_route: bool,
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
                is_default_route,
            })
        };

        let wifi_v4_only = make_iface(
            "{GUID-WIFI}",
            Some("Wi-Fi"),
            Some("Intel(R) Wi-Fi 6E AX211"),
            11,
            InterfaceKind::Regular,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 20), 24).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                    scope_id: 11,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let miocube_wintun = make_iface(
            "{GUID-MIOCUBE}",
            Some("MioCube"),
            Some("MioCube Wintun Tunnel"),
            77,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V6 {
                net: Ipv6Net::new("fd39:1234:5678::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                scope_id: 0,
                flags: Ipv6AddrFlags::default(),
            }],
        );
        let tailscale = make_iface(
            "{GUID-TS}",
            Some("Tailscale"),
            Some("Tailscale Tunnel"),
            20,
            InterfaceKind::Tunnel,
            false,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 10), 32).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fd7a:115c:a1e0::1".parse::<Ipv6Addr>().unwrap(), 128)
                        .unwrap(),
                    scope_id: 0,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );

        let ipv4_host = State::from_interfaces(
            vec![wifi_v4_only, miocube_wintun.clone(), tailscale],
            Some("{GUID-WIFI}".to_string()),
        );
        assert!(ipv4_host.have_v4);
        assert!(
            !ipv4_host.have_v6,
            "MioCube fd39:: and Tailscale fd7a:: must not pollute have_v6 on IPv4-only hosts"
        );
        assert!(
            !ipv4_host.lan_multicast_interface_eligible(&miocube_wintun),
            "MioCube Wintun must never be eligible for LAN multicast"
        );

        // Even if only MioCube Wintun exists, have_v4/have_v6 stay false and mDNS rejects it.
        let miocube_only = State::from_interfaces(
            vec![miocube_wintun.clone()],
            Some("{GUID-MIOCUBE}".to_string()),
        );
        assert!(!miocube_only.have_v4);
        assert!(!miocube_only.have_v6);
        assert!(!miocube_only.lan_multicast_interface_eligible(&miocube_wintun));

        // Non-default tunnel carrying a global unicast IPv6 does not set have_v6.
        let global_tunnel = make_iface(
            "wg0",
            Some("WireGuard"),
            Some("WireGuard Tunnel"),
            30,
            InterfaceKind::Tunnel,
            false,
            vec![IpNet::V6 {
                net: Ipv6Net::new("2606:4700::1".parse::<Ipv6Addr>().unwrap(), 128).unwrap(),
                scope_id: 0,
                flags: Ipv6AddrFlags::default(),
            }],
        );
        let non_default_tunnel_state = State::from_interfaces(vec![global_tunnel.clone()], None);
        assert!(!non_default_tunnel_state.have_v6);

        // When no non-tunnel IPv6 exists and the default-route tunnel carries a global
        // routable IPv6 address, have_v6 becomes true.
        let default_tunnel_state =
            State::from_interfaces(vec![global_tunnel], Some("wg0".to_string()));
        assert!(!default_tunnel_state.have_v4);
        assert!(default_tunnel_state.have_v6);
    }

    #[test]
    fn virtual_bridge_default_or_lan_gateway_eligible_for_physical_regular_ips_and_lan_multicast() {
        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
                          is_up: bool,
                          is_default_route: bool,
                          addrs: Vec<IpNet>| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: friendly.map(str::to_string),
                description: desc.map(str::to_string),
                index,
                is_up,
                mac_addr: None,
                addrs,
                kind,
                is_default_route,
            })
        };

        let bridge_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165));
        let bridge_v6: IpAddr = "2408:8409:1823:b0c::5".parse().unwrap();
        let bridge_addrs = vec![
            IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap()),
            IpNet::V6 {
                net: Ipv6Net::new("2408:8409:1823:b0c::5".parse::<Ipv6Addr>().unwrap(), 64)
                    .unwrap(),
                scope_id: 0,
                flags: Ipv6AddrFlags::default(),
            },
        ];

        let wsl_bridge = make_iface(
            "{GUID-WSL}",
            Some("vEthernet (WSL)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            15,
            InterfaceKind::VirtualBridge,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
            )],
        );
        let vpn_tunnel = make_iface(
            "{GUID-VPN}",
            Some("WireGuard"),
            Some("WireGuard Tunnel"),
            25,
            InterfaceKind::Tunnel,
            true,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap(),
            )],
        );
        let down_nic = make_iface(
            "eth-down",
            None,
            None,
            30,
            InterfaceKind::Regular,
            false,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 99, 10), 24).unwrap(),
            )],
        );

        // Case 1: MAIN `vEthernet (bridge)` is the default-route interface.
        let default_bridge = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            true,
            true,
            bridge_addrs.clone(),
        );
        let default_state = State::from_interfaces(
            vec![
                default_bridge.clone(),
                wsl_bridge.clone(),
                down_nic.clone(),
            ],
            Some("{GUID-BRIDGE}".to_string()),
        );
        assert_eq!(default_state.physical_regular_ips(), vec![bridge_v4, bridge_v6]);
        assert!(default_state.lan_multicast_interface_eligible(&default_bridge));
        assert!(!default_state.lan_multicast_interface_eligible(&wsl_bridge));
        assert!(!default_state.lan_multicast_interface_eligible(&down_nic));

        // Case 2: Full-tunnel VPN takes over the default route, while `vEthernet (bridge)`
        // still carries a real LAN gateway (`has_lan_gateway() == true`).
        let gateway_bridge = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            true,
            false,
            bridge_addrs,
        )
        .with_lan_gateway(true);
        let vpn_state = State::from_interfaces(
            vec![
                gateway_bridge.clone(),
                wsl_bridge.clone(),
                vpn_tunnel.clone(),
            ],
            Some("{GUID-VPN}".to_string()),
        );
        assert_eq!(vpn_state.physical_regular_ips(), vec![bridge_v4, bridge_v6]);
        assert!(vpn_state.lan_multicast_interface_eligible(&gateway_bridge));
        assert!(!vpn_state.lan_multicast_interface_eligible(&wsl_bridge));
        assert!(!vpn_state.lan_multicast_interface_eligible(&vpn_tunnel));
    }

    #[test]
    fn physical_bypass_for_tunnel_routed_direct_supports_public_v4_and_v6_and_skips_ula() {
        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
                          is_default_route: bool,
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
                is_default_route,
            })
        };

        let wifi_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165));
        let wifi_ula_v6: IpAddr = "fd00:1234::10".parse().unwrap();
        let wifi_global_v6: IpAddr = "240e:390:1234::10".parse().unwrap();
        let ula_only_v6: IpAddr = "fd00:9999::20".parse().unwrap();
        let vpn_v4 = IpAddr::V4(Ipv4Addr::new(172, 29, 0, 2));
        let vpn_v6: IpAddr = "fd99::2".parse().unwrap();

        let state = State::from_interfaces(
            vec![
                make_iface(
                    "{GUID-VPN}",
                    Some("Ethernet 2"),
                    Some("Wintun Userspace Tunnel"),
                    26,
                    InterfaceKind::Tunnel,
                    true,
                    vec![
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(172, 29, 0, 2), 16).unwrap()),
                        IpNet::V6 {
                            net: Ipv6Net::new("fd99::2".parse().unwrap(), 64).unwrap(),
                            scope_id: 0,
                            flags: Default::default(),
                        },
                    ],
                ),
                make_iface(
                    "{GUID-ULA-ONLY}",
                    Some("Ethernet"),
                    Some("Realtek PCIe GbE Family Controller"),
                    9,
                    InterfaceKind::Regular,
                    false,
                    vec![IpNet::V6 {
                        net: Ipv6Net::new("fd00:9999::20".parse().unwrap(), 64).unwrap(),
                        scope_id: 0,
                        flags: Default::default(),
                    }],
                ),
                make_iface(
                    "{GUID-WIFI}",
                    Some("Wi-Fi"),
                    Some("Intel(R) Wi-Fi 6E AX211"),
                    11,
                    InterfaceKind::Regular,
                    false,
                    vec![
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap()),
                        IpNet::V6 {
                            net: Ipv6Net::new("fd00:1234::10".parse().unwrap(), 64).unwrap(),
                            scope_id: 0,
                            flags: Default::default(),
                        },
                        IpNet::V6 {
                            net: Ipv6Net::new("240e:390:1234::10".parse().unwrap(), 64).unwrap(),
                            scope_id: 0,
                            flags: Default::default(),
                        },
                    ],
                ),
            ],
            Some("{GUID-VPN}".to_string()),
        );

        let public_v4: SocketAddr = "93.184.216.34:41234".parse().unwrap();
        let public_v6: SocketAddr = "[240e:390:abcd::42]:41234".parse().unwrap();
        let private_v4: SocketAddr = "192.168.4.5:41234".parse().unwrap();
        let overlay_v4: SocketAddr = "100.64.1.5:41234".parse().unwrap();

        // Public IPv4 hijacked into full-tunnel VPN bypasses out Wi-Fi IPv4.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_direct_with(public_v4, |_| {
                EgressLookup::Routed {
                    index: 26,
                    alias: "Ethernet 2".into(),
                    name: "{GUID-VPN}".into(),
                    source_ip: vpn_v4,
                }
            }),
            Some((11, "{GUID-WIFI}".into(), wifi_v4))
        );
        // Backwards-compatible PrivateLan-only helper still returns None for Public.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_private_with(public_v4, |_| {
                EgressLookup::Routed {
                    index: 26,
                    alias: "Ethernet 2".into(),
                    name: "{GUID-VPN}".into(),
                    source_ip: vpn_v4,
                }
            }),
            None
        );

        // Public IPv6 hijacked into full-tunnel VPN skips ULA-only NIC (idx 9) and ULA
        // on Wi-Fi, picking Wi-Fi's Global IPv6 address instead.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_direct_with(public_v6, |_| {
                EgressLookup::Routed {
                    index: 26,
                    alias: "Ethernet 2".into(),
                    name: "{GUID-VPN}".into(),
                    source_ip: vpn_v6,
                }
            }),
            Some((11, "{GUID-WIFI}".into(), wifi_global_v6))
        );
        assert!(state.source_routed_physical_bypass_works_for_direct_with(
            public_v6,
            wifi_global_v6,
            |_, src| {
                assert_eq!(src, Some(wifi_global_v6));
                EgressLookup::Routed {
                    index: 11,
                    alias: "Wi-Fi".into(),
                    name: "{GUID-WIFI}".into(),
                    source_ip: wifi_global_v6,
                }
            },
        ));
        assert!(!state.source_routed_physical_bypass_works_for_direct_with(
            public_v6,
            wifi_ula_v6,
            |_, _| EgressLookup::Routed {
                index: 11,
                alias: "Wi-Fi".into(),
                name: "{GUID-WIFI}".into(),
                source_ip: wifi_ula_v6,
            },
        ));
        assert!(!state.source_routed_physical_bypass_works_for_direct_with(
            public_v6,
            ula_only_v6,
            |_, _| EgressLookup::Routed {
                index: 9,
                alias: "Ethernet".into(),
                name: "{GUID-ULA-ONLY}".into(),
                source_ip: ula_only_v6,
            },
        ));

        // PrivateLan still bypasses and Overlay/Excluded still return None.
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_direct_with(private_v4, |_| {
                EgressLookup::Routed {
                    index: 26,
                    alias: "Ethernet 2".into(),
                    name: "{GUID-VPN}".into(),
                    source_ip: vpn_v4,
                }
            }),
            Some((11, "{GUID-WIFI}".into(), wifi_v4))
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_direct_with(overlay_v4, |_| {
                EgressLookup::Routed {
                    index: 26,
                    alias: "Ethernet 2".into(),
                    name: "{GUID-VPN}".into(),
                    source_ip: vpn_v4,
                }
            }),
            None
        );
        assert_eq!(
            state.physical_bypass_for_tunnel_routed_direct_with(public_v4, |_| {
                EgressLookup::Excluded
            }),
            None
        );
    }
}

//! Conversion from the `netdev` crate into our platform-agnostic types.
//!
//! This module also holds the interface enumeration and home-router lookup
//! shared by all `netdev`-capable platforms (linux, android, bsd, macos,
//! windows).
//!
//! This is the only module that depends on `netdev`. Everything it produces is
//! expressed in terms of the types defined in [`crate::interfaces`].

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::{Interface, InterfaceKind, IpNet, Ipv6AddrFlags, State};
#[cfg(any(target_os = "windows", test))]
use crate::address_scope::{AddressScope, classify_ip_scope, is_advertisable_ip};
use crate::address_scope::{
    build_local_addresses, is_cgnat_overlay_ip, is_excluded_virtual_interface,
    is_excluded_virtual_ip, is_virtual_bridge_interface_name,
};
use crate::ip::LocalAddresses;

const IFF_LOOPBACK: u32 = 0x8;

fn is_real_lan_gateway_v4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_excluded_virtual_ip(IpAddr::V4(ip))
        && !is_cgnat_overlay_ip(IpAddr::V4(ip))
}

fn is_real_lan_gateway_v6(ip: Ipv6Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !is_excluded_virtual_ip(IpAddr::V6(ip))
}

/// Converts netdev's IPv6 address flags into our mirrored [`Ipv6AddrFlags`].
///
/// This is a free function rather than a `From` impl on purpose: a public
/// `From<netdev::...>` would re-expose the `netdev` type in our public API,
/// which is exactly what the [`Ipv6AddrFlags`] mirror exists to avoid.
fn to_ipv6_addr_flags(flags: netdev::interface::ipv6_addr_flags::Ipv6AddrFlags) -> Ipv6AddrFlags {
    Ipv6AddrFlags {
        deprecated: flags.deprecated,
        temporary: flags.temporary,
        tentative: flags.tentative,
        duplicated: flags.duplicated,
        permanent: flags.permanent,
    }
}

/// Converts a [`netdev::Interface`] into our platform-agnostic [`Interface`].
///
/// Addresses are sorted (IPv4 first, then IPv6, each by address) so that
/// comparisons between successive snapshots are stable.
pub(super) fn to_interface(iface: netdev::Interface) -> Interface {
    // netdev keeps these three IPv6 arrays parallel, one entry per address.
    // The zip below relies on that; assert it so a netdev change that breaks
    // the invariant surfaces in tests rather than silently dropping addresses.
    debug_assert_eq!(iface.ipv6.len(), iface.ipv6_scope_ids.len());
    debug_assert_eq!(iface.ipv6.len(), iface.ipv6_addr_flags.len());

    let mut v4: Vec<IpNet> = iface.ipv4.iter().copied().map(IpNet::V4).collect();
    let mut v6: Vec<IpNet> = iface
        .ipv6
        .iter()
        .copied()
        .zip(iface.ipv6_scope_ids.iter().copied())
        .zip(iface.ipv6_addr_flags.iter().copied())
        .map(|((net, scope_id), flags)| IpNet::V6 {
            net,
            scope_id,
            flags: to_ipv6_addr_flags(flags),
        })
        .collect();

    // Sort each family by address so successive snapshots compare equal, then
    // concatenate as IPv4-first.
    v4.sort_by_key(IpNet::addr);
    v6.sort_by_key(IpNet::addr);
    let mut addrs = v4;
    addrs.append(&mut v6);

    let friendly_name = iface.friendly_name.clone();
    let description = iface.description.clone();
    let os_hint = if matches!(
        iface.if_type,
        netdev::interface::types::InterfaceType::Tunnel
            | netdev::interface::types::InterfaceType::Ppp
            | netdev::interface::types::InterfaceType::Slip
            | netdev::interface::types::InterfaceType::GenericModem
    ) || iface.is_point_to_point()
        || iface.is_tun()
        || (iface.if_type == netdev::interface::types::InterfaceType::ProprietaryVirtual
            && !is_virtual_bridge_interface_name(
                &iface.name,
                friendly_name.as_deref(),
                description.as_deref(),
            )) {
        InterfaceKind::Tunnel
    } else if iface.if_type == netdev::interface::types::InterfaceType::Bridge {
        InterfaceKind::VirtualBridge
    } else {
        InterfaceKind::Regular
    };
    let mut kind = InterfaceKind::classify(
        os_hint,
        &iface.name,
        friendly_name.as_deref(),
        description.as_deref(),
    );
    if kind == InterfaceKind::Regular && super::has_only_host_scoped_overlay_addrs(&addrs) {
        kind = InterfaceKind::Tunnel;
    }

    let has_gateway_ip = iface.gateway.as_ref().is_some_and(|gw| {
        gw.ipv4.iter().copied().any(is_real_lan_gateway_v4)
            || gw.ipv6.iter().copied().any(is_real_lan_gateway_v6)
    });
    let is_loopback = (iface.flags & IFF_LOOPBACK != 0)
        || iface.name.eq_ignore_ascii_case("lo")
        || iface.name.to_ascii_lowercase().starts_with("loopback");

    let mut converted = Interface {
        name: iface.name,
        friendly_name,
        description,
        index: iface.index,
        flags: iface.flags & !super::MIOCUBE_IFF_LAN_GATEWAY,
        mac_addr: iface.mac_addr.as_ref().map(|a| a.octets()),
        addrs,
        kind,
        is_default_route: iface.default,
    };
    if has_gateway_ip
        && !is_loopback
        && converted.kind() != InterfaceKind::Tunnel
        && !is_excluded_virtual_interface(&converted)
    {
        converted = converted.with_lan_gateway(true);
    }
    converted
}

/// One default-route entry extracted from the Windows IP forward table (`0.0.0.0/0` or `::/0`).
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowsDefaultRouteCandidate {
    pub(super) interface_index: u32,
    pub(super) is_ipv4: bool,
    pub(super) is_active: bool,
    pub(super) effective_metric: u32,
}

#[cfg(any(target_os = "windows", test))]
fn interface_has_advertisable_source_ip(iface: &Interface, is_ipv4: bool) -> bool {
    iface.addrs().any(|net| match net {
        IpNet::V4(v4) if is_ipv4 => is_advertisable_ip(IpAddr::V4(v4.addr())),
        IpNet::V6 { net: v6, flags, .. } if !is_ipv4 => {
            !flags.tentative
                && !flags.duplicated
                && is_advertisable_ip(IpAddr::V6(v6.addr()))
        }
        _ => false,
    })
}

#[cfg(any(target_os = "windows", test))]
fn interface_has_global_ipv6_source(iface: &Interface) -> bool {
    iface.addrs().any(|net| match net {
        IpNet::V6 { net: v6, flags, .. } => {
            !flags.tentative
                && !flags.duplicated
                && classify_ip_scope(IpAddr::V6(v6.addr())) == Some(AddressScope::Public)
        }
        _ => false,
    })
}

/// Resolves the Windows default-route interface name (matching `State.interfaces` GUID keys)
/// by joining routing-table candidates against enumerated interfaces by `iface.index`.
///
/// Filters out down, excluded, or source-less blackhole routes (such as VPN `::/0 -> ::`
/// leak-prevention entries with only link-local IPv6), prefers Tier 1 non-tunnel interfaces
/// (`Regular` / `VirtualBridge`) over Tier 2 `Tunnel` interfaces, and returns `iface.name()`.
#[cfg(any(target_os = "windows", test))]
pub(super) fn select_windows_default_route_interface(
    interfaces: &[Interface],
    candidates: &[WindowsDefaultRouteCandidate],
) -> Option<String> {
    candidates
        .iter()
        .filter_map(|c| {
            let iface = interfaces.iter().find(|i| i.index() == c.interface_index)?;
            if !iface.is_up()
                || is_excluded_virtual_interface(iface)
                || !interface_has_advertisable_source_ip(iface, c.is_ipv4)
            {
                return None;
            }
            let has_v4_or_global_v6 = c.is_ipv4 || interface_has_global_ipv6_source(iface);
            let key = (
                u8::from(!c.is_active),
                u8::from(iface.is_tunnel()),
                u8::from(!has_v4_or_global_v6),
                c.effective_metric,
                u8::from(!c.is_ipv4),
                c.interface_index,
            );
            Some((key, iface.name()))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, name)| name.to_string())
}

/// Enumerates the machine's network interfaces and assembles the [`State`].
pub(super) async fn get_state() -> State {
    #[cfg(target_os = "android")]
    if let Some(snapshot) = super::linux::android_interfaces() {
        let default = super::linux::android_default(&snapshot);
        return State::from_interfaces(snapshot, default);
    }
    #[cfg(target_os = "linux")]
    let raw = match super::linux::interface_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(%error, "route netlink unavailable for interface snapshot");
            enumerate().await
        }
    };
    #[cfg(target_os = "windows")]
    let mut raw = enumerate().await;
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let raw = enumerate().await;

    #[cfg(target_os = "windows")]
    let default_route_interface = {
        let candidates = super::windows::default_route_candidates().await;
        let resolved = select_windows_default_route_interface(&raw, &candidates);
        for iface in &mut raw {
            iface.is_default_route = resolved.as_deref() == Some(iface.name());
        }
        resolved
    };
    #[cfg(not(target_os = "windows"))]
    let default_route_interface = super::default_route_interface().await;

    State::from_interfaces(raw, default_route_interface)
}

async fn enumerate() -> Vec<Interface> {
    tokio::task::spawn_blocking(|| {
        netdev::interface::get_interfaces()
            .into_iter()
            .map(to_interface)
            .collect()
    })
    .await
    .expect("interface enumeration task")
}

/// Selects a usable non-virtual IPv4 source address on the same interface as `gateway`.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
fn same_interface_ipv4(iface: &Interface, gateway: Ipv4Addr) -> Option<IpAddr> {
    let usable = |ip: Ipv4Addr| {
        !ip.is_unspecified()
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_multicast()
            && !is_excluded_virtual_ip(IpAddr::V4(ip))
    };
    // Prefer an IPv4 address whose subnet directly contains the gateway.
    if let Some(ip) = iface.addrs().find_map(|net| match net {
        IpNet::V4(v4) if usable(v4.addr()) && v4.contains(&gateway) => Some(IpAddr::V4(v4.addr())),
        _ => None,
    }) {
        return Some(ip);
    }
    iface.addrs().find_map(|net| match net {
        IpNet::V4(v4) if usable(v4.addr()) => Some(IpAddr::V4(v4.addr())),
        _ => None,
    })
}

/// Builds a [`super::HomeRouter`] from one interface and its gateway IP lists, rejecting
/// excluded virtual interfaces and excluded virtual gateways.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
fn home_router_from_interface(
    iface: &Interface,
    gateway_v4: &[Ipv4Addr],
    gateway_v6: &[Ipv6Addr],
) -> Option<super::HomeRouter> {
    if !iface.is_up()
        || is_excluded_virtual_interface(iface)
        || iface.is_tunnel()
        || (iface.is_virtual_bridge() && !iface.is_default_route() && !iface.has_lan_gateway())
    {
        return None;
    }
    if let Some(&gw) = gateway_v4.iter().find(|&&ip| is_real_lan_gateway_v4(ip)) {
        return Some(super::HomeRouter {
            gateway: IpAddr::V4(gw),
            my_ip: same_interface_ipv4(iface, gw),
        });
    }
    let gw6 = gateway_v6
        .iter()
        .copied()
        .find(|ip| is_real_lan_gateway_v6(*ip))?;
    Some(super::HomeRouter {
        gateway: IpAddr::V6(gw6),
        my_ip: iface.addrs().find_map(|net| match net {
            IpNet::V6 { net, .. }
                if !net.addr().is_unspecified()
                    && !net.addr().is_loopback()
                    && !is_excluded_virtual_ip(IpAddr::V6(net.addr())) =>
            {
                Some(IpAddr::V6(net.addr()))
            }
            _ => None,
        }),
    })
}

/// Selects the residential [`super::HomeRouter`], preferring an IPv4 gateway on the OS default
/// interface and falling back to scanning non-excluded, non-tunnel physical/bridge interfaces
/// with a real IPv4 gateway when the default interface is a `Tunnel` or lacks an IPv4 gateway.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
fn select_home_router_from_interfaces<'a>(
    default_iface: Option<(&'a Interface, &'a [Ipv4Addr], &'a [Ipv6Addr])>,
    all_ifaces: impl IntoIterator<Item = (&'a Interface, &'a [Ipv4Addr], &'a [Ipv6Addr])>,
) -> Option<super::HomeRouter> {
    let mut default_v6_fallback = None;
    if let Some((iface, gw_v4, gw_v6)) = default_iface
        && let Some(router) = home_router_from_interface(iface, gw_v4, gw_v6)
    {
        if router.gateway.is_ipv4() {
            return Some(router);
        }
        default_v6_fallback = Some(router);
    }

    let fallback_v4 = all_ifaces
        .into_iter()
        .filter_map(|(iface, gw_v4, _gw_v6)| {
            if !iface.is_running()
                || is_excluded_virtual_interface(iface)
                || iface.is_tunnel()
                || iface.name().eq_ignore_ascii_case("lo")
                || iface.name().to_ascii_lowercase().starts_with("loopback")
            {
                return None;
            }
            if iface.is_virtual_bridge() && !iface.is_default_route() && !iface.has_lan_gateway() {
                return None;
            }
            let &gw = gw_v4.iter().find(|&&ip| is_real_lan_gateway_v4(ip))?;
            let my_ip = same_interface_ipv4(iface, gw);
            let key = (
                u8::from(iface.is_virtual_bridge()),
                u8::from(!iface.is_default_route()),
                u8::from(my_ip.is_none()),
                iface.index(),
            );
            Some((
                key,
                super::HomeRouter {
                    gateway: IpAddr::V4(gw),
                    my_ip,
                },
            ))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, router)| router);

    fallback_v4.or(default_v6_fallback)
}

/// The shared home-router lookup for linux, android and windows.
///
/// BSD platforms do not use this as `netdev` cannot yet determine their default
/// gateway, so they provide their own implementation.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
pub(super) fn home_router() -> Option<super::HomeRouter> {
    #[cfg(target_os = "android")]
    if let Some(snapshot) = super::linux::android_interfaces() {
        super::linux::android_default(&snapshot)?;
    }
    let default_entry = netdev::get_default_interface().ok().map(|default_iface| {
        let (gw_v4, gw_v6) = match default_iface.gateway.as_ref() {
            Some(gw) => (gw.ipv4.clone(), gw.ipv6.clone()),
            None => (Vec::new(), Vec::new()),
        };
        let mut converted = to_interface(default_iface);
        // `netdev::get_default_interface()` may resolve via fallback without setting `default = true`.
        converted.is_default_route = true;
        (converted, gw_v4, gw_v6)
    });

    if let Some((ref iface, ref gw_v4, ref gw_v6)) = default_entry
        && let Some(router) = home_router_from_interface(iface, gw_v4, gw_v6)
        && router.gateway.is_ipv4()
    {
        return Some(router);
    }

    let enumerated: Vec<(Interface, Vec<Ipv4Addr>, Vec<Ipv6Addr>)> =
        netdev::interface::get_interfaces()
            .into_iter()
            .map(|raw| {
                let (gw_v4, gw_v6) = match raw.gateway.as_ref() {
                    Some(gw) => (gw.ipv4.clone(), gw.ipv6.clone()),
                    None => (Vec::new(), Vec::new()),
                };
                (to_interface(raw), gw_v4, gw_v6)
            })
            .collect();

    let default_ref = default_entry
        .as_ref()
        .map(|(i, v4, v6)| (i, v4.as_slice(), v6.as_slice()));
    if let Some(router) = select_home_router_from_interfaces(
        default_ref,
        enumerated
            .iter()
            .map(|(i, v4, v6)| (i, v4.as_slice(), v6.as_slice())),
    ) {
        return Some(router);
    }

    if default_entry.is_some() {
        return None;
    }

    let gateway = netdev::get_default_gateway().ok()?;
    let gateway = gateway
        .ipv4
        .iter()
        .copied()
        .filter(|&ip| is_real_lan_gateway_v4(ip))
        .map(IpAddr::V4)
        .chain(
            gateway
                .ipv6
                .iter()
                .copied()
                .filter(|&ip| is_real_lan_gateway_v6(ip))
                .map(IpAddr::V6),
        )
        .next()?;

    let my_ip = local_ip().filter(|ip| !is_excluded_virtual_ip(*ip));
    Some(super::HomeRouter { gateway, my_ip })
}

/// The local IP address of this machine, as reported by `netdev`.
pub(super) fn local_ip() -> Option<IpAddr> {
    #[cfg(target_os = "android")]
    if let Some(snapshot) = super::linux::android_interfaces() {
        let default = super::linux::android_default(&snapshot);
        return build_local_addresses(&snapshot, default.as_deref())
            .regular
            .into_iter()
            .next();
    }
    netdev::net::ip::get_local_ipaddr()
}

impl LocalAddresses {
    /// Returns the machine's IP addresses ordered by unified [`super::AddressScope`] priority.
    pub fn new() -> Self {
        #[cfg(target_os = "android")]
        if let Some(snapshot) = super::linux::android_interfaces() {
            let default = super::linux::android_default(&snapshot);
            return build_local_addresses(&snapshot, default.as_deref());
        }
        let interfaces: Vec<Interface> = netdev::interface::get_interfaces()
            .into_iter()
            .map(to_interface)
            .collect();
        build_local_addresses(&interfaces, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_addresses() {
        let addrs = LocalAddresses::new();
        dbg!(&addrs);
        assert!(!addrs.loopback.is_empty());
        assert!(addrs.regular.iter().all(|ip| is_advertisable_ip(*ip)));
    }

    #[test]
    fn test_is_advertisable_v6() {
        let loopback = Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0x1);
        assert!(!is_advertisable_ip(loopback.into()));

        let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0xcbc9, 0x6aff, 0x5b07, 0x4a9e);
        assert!(!is_advertisable_ip(link_local.into()));

        let relay_use1 = Ipv6Addr::new(0x2a01, 0x4ff, 0xf0, 0xc4a1, 0, 0, 0, 0x1);
        assert!(is_advertisable_ip(relay_use1.into()));

        let random_2603 = Ipv6Addr::new(0x2603, 0x3ff, 0xf1, 0xc3aa, 0x1, 0x2, 0x3, 0x1);
        assert!(is_advertisable_ip(random_2603.into()));
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
    #[test]
    fn home_router_from_interface_prefers_same_subnet_and_rejects_virtual() {
        use ipnet::Ipv4Net;

        use crate::address_scope::{
            InterfaceKind, InterfaceSpec, VirtualNetworkExclusionSpec,
            register_virtual_network_exclusion,
        };

        let _guard = register_virtual_network_exclusion(VirtualNetworkExclusionSpec {
            interface_names: vec!["custom-virt0".to_string()],
            ipv4_cidrs: vec![(Ipv4Addr::new(100, 126, 250, 0), 24)],
            ..Default::default()
        });

        let make_iface = |name: &str,
                          friendly_name: Option<&str>,
                          description: Option<&str>,
                          kind: InterfaceKind,
                          is_default_route: bool,
                          addrs: Vec<IpNet>| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: friendly_name.map(str::to_string),
                description: description.map(str::to_string),
                index: 1,
                is_up: true,
                mac_addr: None,
                addrs,
                kind,
                is_default_route,
            })
        };

        let physical = make_iface(
            "eth0",
            None,
            None,
            InterfaceKind::Regular,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 0, 0, 5), 24).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 50, 22), 24).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 126, 250, 2), 24).unwrap()),
            ],
        );
        let router = home_router_from_interface(&physical, &[Ipv4Addr::new(192, 168, 50, 1)], &[])
            .expect("physical gateway should be accepted");
        assert_eq!(router.gateway, IpAddr::V4(Ipv4Addr::new(192, 168, 50, 1)));
        assert_eq!(
            router.my_ip,
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 50, 22)))
        );

        // Tunnel, non-default virtual bridge, and registered virtual interfaces must be rejected.
        for (name, friendly, desc, kind, is_default) in [
            ("miocube0", None, None, InterfaceKind::Tunnel, true),
            ("wg0", None, None, InterfaceKind::Tunnel, true),
            ("docker0", None, None, InterfaceKind::VirtualBridge, false),
            (
                "{GUID-WSL}",
                Some("vEthernet (WSL)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
                InterfaceKind::VirtualBridge,
                false,
            ),
            ("custom-virt0", None, None, InterfaceKind::Regular, true),
        ] {
            let virt = make_iface(
                name,
                friendly,
                desc,
                kind,
                is_default,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(192, 168, 50, 22), 24).unwrap(),
                )],
            );
            assert!(
                home_router_from_interface(&virt, &[Ipv4Addr::new(192, 168, 50, 1)], &[]).is_none(),
                "virtual interface {name} ({friendly:?}) must be rejected"
            );
        }

        // Default-route external virtual bridge (e.g. Hyper-V external switch) MUST be accepted.
        let default_bridge = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            InterfaceKind::VirtualBridge,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
            )],
        );
        let bridge_router =
            home_router_from_interface(&default_bridge, &[Ipv4Addr::new(192, 168, 5, 1)], &[])
                .expect("default-route vEthernet (bridge) should be accepted");
        assert_eq!(
            bridge_router.gateway,
            IpAddr::V4(Ipv4Addr::new(192, 168, 5, 1))
        );
        assert_eq!(
            bridge_router.my_ip,
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165)))
        );

        // Excluded virtual gateway IP (registered 100.126.250.0/24) must be rejected.
        assert!(
            home_router_from_interface(&physical, &[Ipv4Addr::new(100, 126, 250, 1)], &[]).is_none()
        );

        // Link-local / loopback / excluded virtual source IPs must never be chosen as my_ip.
        let bad_ips = make_iface(
            "enp3s0",
            None,
            None,
            InterfaceKind::Regular,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 1, 10), 16).unwrap()),
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 126, 250, 10), 24).unwrap()),
            ],
        );
        let router = home_router_from_interface(&bad_ips, &[Ipv4Addr::new(192, 168, 1, 1)], &[])
            .expect("gateway valid even when source ip absent");
        assert_eq!(router.my_ip, None);
    }

    #[test]
    fn windows_default_route_join_skips_sourceless_vpn_ipv6_blackhole_and_returns_wifi_guid() {
        use ipnet::{Ipv4Net, Ipv6Net};

        use crate::address_scope::InterfaceSpec;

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

        // LAPTOP split-tunnel VPN: `Ethernet 2` has `::/0 -> ::` (metric 26) with only link-local
        // `fe80::`, while `Wi-Fi` has `0.0.0.0/0` (metric 35) with an advertisable IPv4 source.
        let vpn_eth2 = make_iface(
            "{GUID-VPN-ETH2}",
            Some("Ethernet 2"),
            Some("WireGuard Tunnel"),
            20,
            InterfaceKind::Tunnel,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(172, 29, 195, 110), 16).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::abcd".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                    scope_id: 20,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let wifi = make_iface(
            "{GUID-WIFI}",
            Some("Wi-Fi"),
            Some("Intel(R) Wi-Fi 6E AX211"),
            11,
            InterfaceKind::Regular,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 20), 24).unwrap(),
            )],
        );
        let miocube = make_iface(
            "{GUID-MIOCUBE}",
            Some("MioCube"),
            Some("MioCube Wintun Tunnel"),
            77,
            InterfaceKind::Tunnel,
            true,
            vec![IpNet::V6 {
                net: Ipv6Net::new("fd39:1234::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                scope_id: 0,
                flags: Ipv6AddrFlags::default(),
            }],
        );

        let interfaces = vec![vpn_eth2.clone(), wifi.clone(), miocube.clone()];
        let candidates = vec![
            WindowsDefaultRouteCandidate {
                interface_index: 77,
                is_ipv4: false,
                is_active: true,
                effective_metric: 5,
            },
            WindowsDefaultRouteCandidate {
                interface_index: 20,
                is_ipv4: false,
                is_active: true,
                effective_metric: 26,
            },
            WindowsDefaultRouteCandidate {
                interface_index: 11,
                is_ipv4: true,
                is_active: true,
                effective_metric: 35,
            },
        ];
        assert_eq!(
            select_windows_default_route_interface(&interfaces, &candidates).as_deref(),
            Some("{GUID-WIFI}")
        );

        // Even if the split-tunnel VPN also installs a lower-metric IPv4 `0.0.0.0/0`,
        // Tier 1 non-tunnel `Wi-Fi` still wins over Tier 2 `Tunnel`.
        let mut with_vpn_v4 = candidates.clone();
        with_vpn_v4.push(WindowsDefaultRouteCandidate {
            interface_index: 20,
            is_ipv4: true,
            is_active: true,
            effective_metric: 10,
        });
        assert_eq!(
            select_windows_default_route_interface(&interfaces, &with_vpn_v4).as_deref(),
            Some("{GUID-WIFI}")
        );

        // Tier 1 also accepts external `VirtualBridge` (e.g. MAIN Hyper-V `vEthernet (bridge)`).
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
        assert_eq!(
            select_windows_default_route_interface(
                &[vpn_eth2.clone(), hyperv_bridge, wifi.clone()],
                &[
                    WindowsDefaultRouteCandidate {
                        interface_index: 12,
                        is_ipv4: true,
                        is_active: true,
                        effective_metric: 25,
                    },
                    WindowsDefaultRouteCandidate {
                        interface_index: 11,
                        is_ipv4: true,
                        is_active: true,
                        effective_metric: 35,
                    },
                ],
            )
            .as_deref(),
            Some("{GUID-BRIDGE}")
        );

        // Pure full-tunnel VPN host (no Tier 1 default route at all): Tier 2 falls back to
        // the VPN `Tunnel` that holds an advertisable unicast source IP.
        let full_vpn = make_iface(
            "{GUID-FULL-VPN}",
            Some("WireGuard"),
            Some("WireGuard Tunnel"),
            30,
            InterfaceKind::Tunnel,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap(),
            )],
        );
        assert_eq!(
            select_windows_default_route_interface(
                &[full_vpn, miocube],
                &[
                    WindowsDefaultRouteCandidate {
                        interface_index: 77,
                        is_ipv4: false,
                        is_active: true,
                        effective_metric: 5,
                    },
                    WindowsDefaultRouteCandidate {
                        interface_index: 30,
                        is_ipv4: true,
                        is_active: true,
                        effective_metric: 15,
                    },
                ],
            )
            .as_deref(),
            Some("{GUID-FULL-VPN}")
        );
    }

    #[test]
    fn select_windows_default_route_prefers_active_then_lowest_metric_then_ipv4() {
        use ipnet::{Ipv4Net, Ipv6Net};

        use crate::address_scope::InterfaceSpec;

        let make_iface = |name: &str,
                          friendly: Option<&str>,
                          desc: Option<&str>,
                          index: u32,
                          kind: InterfaceKind,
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
                is_default_route: false,
            })
        };

        let disconnected = make_iface(
            "{GUID-DISCONNECTED}",
            Some("Disconnected"),
            None,
            2,
            InterfaceKind::Regular,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 10, 2), 24).unwrap(),
            )],
        );
        let eth_v6 = make_iface(
            "{GUID-ETH-V6}",
            Some("Ethernet IPv6"),
            None,
            4,
            InterfaceKind::Regular,
            vec![IpNet::V6 {
                net: Ipv6Net::new("2a01:4ff:f0:c4a1::2".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                scope_id: 4,
                flags: Ipv6AddrFlags::default(),
            }],
        );
        let bridge_v4 = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            5,
            InterfaceKind::VirtualBridge,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
            )],
        );
        let wifi_v4 = make_iface(
            "{GUID-WIFI}",
            Some("Wi-Fi"),
            None,
            3,
            InterfaceKind::Regular,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 20), 24).unwrap(),
            )],
        );

        let interfaces = vec![disconnected, eth_v6, bridge_v4, wifi_v4];
        let inactive = WindowsDefaultRouteCandidate {
            interface_index: 2,
            is_ipv4: true,
            is_active: false,
            effective_metric: 5,
        };
        let active_v6 = WindowsDefaultRouteCandidate {
            interface_index: 4,
            is_ipv4: false,
            is_active: true,
            effective_metric: 25,
        };
        let active_bridge_v4 = WindowsDefaultRouteCandidate {
            interface_index: 5,
            is_ipv4: true,
            is_active: true,
            effective_metric: 25,
        };
        let active_wifi_v4 = WindowsDefaultRouteCandidate {
            interface_index: 3,
            is_ipv4: true,
            is_active: true,
            effective_metric: 50,
        };

        // Active beats lower-metric inactive; equal lowest metric breaks ties toward IPv4 even
        // when the IPv6 interface has a smaller interface_index.
        assert_eq!(
            select_windows_default_route_interface(
                &interfaces,
                &[inactive, active_v6, active_bridge_v4, active_wifi_v4],
            )
            .as_deref(),
            Some("{GUID-BRIDGE}")
        );

        // Among active routes, lowest effective metric wins over IPv4 preference.
        assert_eq!(
            select_windows_default_route_interface(
                &interfaces,
                &[inactive, active_v6, active_wifi_v4],
            )
            .as_deref(),
            Some("{GUID-ETH-V6}")
        );

        // Active route still beats a lower-metric inactive route.
        assert_eq!(
            select_windows_default_route_interface(&interfaces, &[inactive, active_wifi_v4])
                .as_deref(),
            Some("{GUID-WIFI}")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
    #[test]
    fn home_router_falls_back_to_physical_or_gateway_bridge_when_default_is_tunnel_or_lacks_v4() {
        use ipnet::Ipv4Net;

        use crate::address_scope::InterfaceSpec;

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

        let vpn_tunnel = make_iface(
            "{GUID-VPN}",
            Some("Ethernet 2"),
            Some("WireGuard Tunnel"),
            20,
            InterfaceKind::Tunnel,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 29, 195, 110), 16).unwrap(),
            )],
        );
        let wifi = make_iface(
            "{GUID-WIFI}",
            Some("Wi-Fi"),
            Some("Intel(R) Wi-Fi 6E AX211"),
            11,
            InterfaceKind::Regular,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 20), 24).unwrap(),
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
        let external_bridge = make_iface(
            "{GUID-BRIDGE}",
            Some("vEthernet (bridge)"),
            Some("Hyper-V Virtual Ethernet Adapter"),
            12,
            InterfaceKind::VirtualBridge,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap(),
            )],
        )
        .with_lan_gateway(true);

        let vpn_gw = [Ipv4Addr::new(172, 29, 0, 1)];
        let wifi_gw = [Ipv4Addr::new(192, 168, 1, 1)];
        let wsl_gw = [Ipv4Addr::new(172, 24, 16, 254)];
        let bridge_gw = [Ipv4Addr::new(192, 168, 5, 1)];

        // When default interface is a Tunnel, fallback selects Wi-Fi (Regular) ahead of bridges.
        let router = select_home_router_from_interfaces(
            Some((&vpn_tunnel, &vpn_gw, &[])),
            [
                (&vpn_tunnel, vpn_gw.as_slice(), &[][..]),
                (&wsl_bridge, wsl_gw.as_slice(), &[][..]),
                (&external_bridge, bridge_gw.as_slice(), &[][..]),
                (&wifi, wifi_gw.as_slice(), &[][..]),
            ],
        )
        .expect("should fall back to Wi-Fi IPv4 gateway");
        assert_eq!(router.gateway, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(router.my_ip, Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))));

        // When no Regular NIC has an IPv4 gateway, fallback accepts a gateway-bearing external
        // VirtualBridge (`vEthernet (bridge)`) while still rejecting WSL bridge.
        let bridge_router = select_home_router_from_interfaces(
            Some((&vpn_tunnel, &[], &[])),
            [
                (&vpn_tunnel, &[][..], &[][..]),
                (&wsl_bridge, wsl_gw.as_slice(), &[][..]),
                (&external_bridge, bridge_gw.as_slice(), &[][..]),
            ],
        )
        .expect("should fall back to gateway-bearing vEthernet (bridge)");
        assert_eq!(
            bridge_router.gateway,
            IpAddr::V4(Ipv4Addr::new(192, 168, 5, 1))
        );
        assert_eq!(
            bridge_router.my_ip,
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165)))
        );

        // WSL bridge without `has_lan_gateway` or `is_default_route` is still rejected.
        assert!(
            select_home_router_from_interfaces(
                Some((&vpn_tunnel, &vpn_gw, &[])),
                [(&wsl_bridge, wsl_gw.as_slice(), &[][..])],
            )
            .is_none()
        );
    }
}

//! Conversion from the `netdev` crate into our platform-agnostic types.
//!
//! This module also holds the interface enumeration and home-router lookup
//! shared by all `netdev`-capable platforms (linux, android, bsd, macos,
//! windows).
//!
//! This is the only module that depends on `netdev`. Everything it produces is
//! expressed in terms of the types defined in [`crate::interfaces`].

use std::net::IpAddr;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
use std::net::Ipv4Addr;

use super::{Interface, InterfaceKind, IpNet, Ipv6AddrFlags, State};
use crate::address_scope::{build_local_addresses, is_virtual_bridge_interface_name};
#[cfg(any(target_os = "linux", target_os = "android", target_os = "windows"))]
use crate::address_scope::{is_excluded_virtual_interface, is_excluded_virtual_ip};
use crate::ip::LocalAddresses;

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
fn to_interface(iface: netdev::Interface) -> Interface {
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
    let kind = InterfaceKind::classify(
        os_hint,
        &iface.name,
        friendly_name.as_deref(),
        description.as_deref(),
    );

    Interface {
        name: iface.name,
        friendly_name,
        description,
        index: iface.index,
        flags: iface.flags,
        mac_addr: iface.mac_addr.as_ref().map(|a| a.octets()),
        addrs,
        kind,
        is_default_route: iface.default,
    }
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
    #[cfg(not(target_os = "linux"))]
    let raw = enumerate().await;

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
    gateway_v6: &[std::net::Ipv6Addr],
) -> Option<super::HomeRouter> {
    if is_excluded_virtual_interface(iface)
        || iface.is_tunnel()
        || (iface.is_virtual_bridge() && !iface.is_default_route())
    {
        return None;
    }
    if let Some(&gw) = gateway_v4
        .iter()
        .find(|&&ip| !ip.is_unspecified() && !is_excluded_virtual_ip(IpAddr::V4(ip)))
    {
        return Some(super::HomeRouter {
            gateway: IpAddr::V4(gw),
            my_ip: same_interface_ipv4(iface, gw),
        });
    }
    let gw6 = gateway_v6
        .iter()
        .copied()
        .find(|ip| !ip.is_unspecified() && !is_excluded_virtual_ip(IpAddr::V6(*ip)))?;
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
    if let Ok(default_iface) = netdev::get_default_interface() {
        let (gw_v4, gw_v6) = match default_iface.gateway.as_ref() {
            Some(gw) => (gw.ipv4.clone(), gw.ipv6.clone()),
            None => return None,
        };
        let mut converted = to_interface(default_iface);
        // `netdev::get_default_interface()` may resolve via fallback without setting `default = true`.
        converted.is_default_route = true;
        return home_router_from_interface(&converted, &gw_v4, &gw_v6);
    }
    let gateway = netdev::get_default_gateway().ok()?;
    let gateway = gateway
        .ipv4
        .iter()
        .copied()
        .map(IpAddr::V4)
        .chain(gateway.ipv6.iter().copied().map(IpAddr::V6))
        .find(|ip| !ip.is_unspecified() && !is_excluded_virtual_ip(*ip))?;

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
    use std::net::Ipv6Addr;

    use super::{super::is_advertisable_ip, *};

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
}

//! Conversion from the `netdev` crate into our platform-agnostic types.
//!
//! This module also holds the interface enumeration and home-router lookup
//! shared by all `netdev`-capable platforms (linux, android, bsd, macos,
//! windows).
//!
//! This is the only module that depends on `netdev`. Everything it produces is
//! expressed in terms of the types defined in [`crate::interfaces`].

use std::net::IpAddr;

use super::{Interface, InterfaceKind, IpNet, Ipv6AddrFlags, State};
use crate::address_scope::{build_local_addresses, is_virtual_bridge_interface_name};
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
    let gateway = netdev::get_default_gateway().ok()?;
    let gateway = gateway
        .ipv4
        .iter()
        .copied()
        .map(IpAddr::V4)
        .chain(gateway.ipv6.iter().copied().map(IpAddr::V6))
        .next()?;

    Some(super::HomeRouter {
        gateway,
        my_ip: local_ip(),
    })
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
}

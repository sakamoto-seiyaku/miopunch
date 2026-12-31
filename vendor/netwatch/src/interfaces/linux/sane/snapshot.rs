//! Bounded Linux link/address enumeration for the MioCube monitor.

use std::{collections::BTreeMap, net::IpAddr};

use n0_error::e;
use n0_future::StreamExt;
use netlink_packet_core::{NLM_F_DUMP, NLM_F_REQUEST, NetlinkMessage};
use netlink_packet_route::{
    RouteNetlinkMessage,
    address::{AddressAttribute, AddressFlags, AddressMessage},
    link::{InfoKind, LinkAttribute, LinkInfo, LinkMessage},
};
use netlink_sys::protocols::NETLINK_ROUTE;

use super::Error;
use crate::interfaces::{Interface, InterfaceKind, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net};

/// Only link identity, flags and assigned prefixes are part of a monitor snapshot.
/// Dump links and addresses once each; querying DHCP, speeds and gateways per
/// interface can consume the deadline of a live network-change notification.
pub(in crate::interfaces) async fn interface_snapshot() -> Result<Vec<Interface>, Error> {
    const IFF_POINTOPOINT: u32 = 0x10;

    let (connection, handle, _receiver) =
        netlink_proto::new_connection::<RouteNetlinkMessage>(NETLINK_ROUTE)?;
    let _driver = n0_future::task::AbortOnDropHandle::new(tokio::spawn(connection));
    let mut links = BTreeMap::new();
    let mut request = NetlinkMessage::from(RouteNetlinkMessage::GetLink(LinkMessage::default()));
    request.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
    let mut replies = handle
        .request(request, netlink_proto::sys::SocketAddr::new(0, 0))
        .map_err(|source| e!(Error::Netlink, source))?;
    while let Some(reply) = replies.next().await {
        let link = try_rtnl!(reply, RouteNetlinkMessage::NewLink);
        let mut name = None;
        let mut mac_addr = None;
        let mut info_kind = None;
        for attr in link.attributes {
            match attr {
                LinkAttribute::IfName(value) => name = Some(value),
                LinkAttribute::Address(bytes) => mac_addr = bytes.as_slice().try_into().ok(),
                LinkAttribute::LinkInfo(infos) => {
                    for info in infos {
                        if let LinkInfo::Kind(kind) = info {
                            info_kind = Some(kind);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(name) = name {
            let flags = link.header.flags.bits();
            let is_p2p = flags & IFF_POINTOPOINT != 0;
            let is_tunnel_kind = matches!(
                info_kind,
                Some(
                    InfoKind::Tun
                        | InfoKind::Wireguard
                        | InfoKind::GreTap
                        | InfoKind::GreTap6
                        | InfoKind::IpIp
                        | InfoKind::Ip6Tnl
                        | InfoKind::SitTun
                        | InfoKind::GreTun
                        | InfoKind::GreTun6
                        | InfoKind::Vti
                        | InfoKind::Gtp
                        | InfoKind::Xfrm
                        | InfoKind::Geneve
                )
            );
            let is_bridge_kind = matches!(
                info_kind,
                Some(
                    InfoKind::Bridge
                        | InfoKind::Veth
                        | InfoKind::MacVlan
                        | InfoKind::MacVtap
                        | InfoKind::Dummy
                )
            );
            let os_hint = if is_tunnel_kind || is_p2p {
                InterfaceKind::Tunnel
            } else if is_bridge_kind {
                InterfaceKind::VirtualBridge
            } else {
                InterfaceKind::Regular
            };
            let kind = InterfaceKind::classify(os_hint, &name, None, None);
            links.insert(
                link.header.index,
                Interface {
                    name,
                    friendly_name: None,
                    description: None,
                    index: link.header.index,
                    flags,
                    mac_addr,
                    addrs: Vec::new(),
                    kind,
                    is_default_route: false,
                },
            );
        }
    }
    let mut request =
        NetlinkMessage::from(RouteNetlinkMessage::GetAddress(AddressMessage::default()));
    request.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
    let mut replies = handle
        .request(request, netlink_proto::sys::SocketAddr::new(0, 0))
        .map_err(|source| e!(Error::Netlink, source))?;
    while let Some(reply) = replies.next().await {
        let addr = try_rtnl!(reply, RouteNetlinkMessage::NewAddress);
        let Some(link) = links.get_mut(&addr.header.index) else {
            continue;
        };
        let mut address = None;
        let mut flags = AddressFlags::from_bits_retain(u32::from(addr.header.flags.bits()));
        for attr in addr.attributes {
            match attr {
                AddressAttribute::Local(ip) => address = Some(ip),
                AddressAttribute::Address(ip) if address.is_none() => address = Some(ip),
                AddressAttribute::Flags(value) => flags = value,
                _ => {}
            }
        }
        match address {
            Some(IpAddr::V4(ip)) => {
                if let Ok(net) = Ipv4Net::new(ip, addr.header.prefix_len) {
                    link.addrs.push(IpNet::V4(net));
                }
            }
            Some(IpAddr::V6(ip)) => {
                if let Ok(net) = Ipv6Net::new(ip, addr.header.prefix_len) {
                    link.addrs.push(IpNet::V6 {
                        net,
                        scope_id: if ip.is_unicast_link_local() {
                            link.index
                        } else {
                            0
                        },
                        flags: Ipv6AddrFlags {
                            deprecated: flags.contains(AddressFlags::Deprecated),
                            temporary: flags.contains(AddressFlags::Secondary),
                            tentative: flags.contains(AddressFlags::Tentative),
                            duplicated: flags.contains(AddressFlags::Dadfailed),
                            permanent: flags.contains(AddressFlags::Permanent),
                        },
                    });
                }
            }
            None => {}
        }
    }
    for link in links.values_mut() {
        link.addrs.sort_by_key(IpNet::addr);
        if link.kind == InterfaceKind::Regular
            && crate::interfaces::has_only_host_scoped_overlay_addrs(&link.addrs)
        {
            link.kind = InterfaceKind::Tunnel;
        }
    }
    Ok(links.into_values().collect())
}

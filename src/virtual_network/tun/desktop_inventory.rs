//! Source selection for the driver snapshot. Preserve the original address
//! order on ties: Iterator::max_by_key returns the last equal maximum.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr},
};

use super::super::{
    HostInterfaces, HostNetworkInventory, HostRoute, Ipv4Cidr, PhysicalSubnetInfo,
    local_interface_ips, overlay_interface_prefixes, physical_prefixes,
};

pub(super) fn project(links: HostInterfaces) -> HostNetworkInventory {
    let mut seen = BTreeSet::new();
    let mut physical_subnets = Vec::new();
    for link in links.values().filter(|link| link.is_physical()) {
        let mut sources: Vec<_> = link
            .addresses
            .iter()
            .enumerate()
            .filter_map(|(order, &(ip, len))| match ip {
                IpAddr::V4(ip)
                    if !ip.is_link_local() && !ip.is_loopback() && !ip.is_unspecified() =>
                {
                    Some((len, order, ip))
                }
                _ => None,
            })
            .collect();
        sources.sort_unstable();
        let Some(&(_, _, fallback)) = sources.last() else {
            continue;
        };
        // Index only the prefix lengths actually queried. Each address can
        // update at most 32 ancestors regardless of the number of routes.
        let mut best = BTreeMap::<Ipv4Cidr, Ipv4Addr>::new();
        let mut indexed = [false; 33];
        let connected = link.addresses.iter().map(|&(ip, len)| HostRoute {
            ip,
            len,
            on_link: true,
            metric: link.interface_metric,
        });
        for route in connected.chain(link.routes.iter().copied()) {
            let IpAddr::V4(ip) = route.ip else { continue };
            if route.len == 0 || ip.is_loopback() {
                continue;
            }
            let Ok(cidr) = Ipv4Cidr::new(ip, route.len) else {
                continue;
            };
            let done = &mut indexed[usize::from(route.len)];
            if sources.len() > 1 && !*done {
                for &(_, _, addr) in &sources {
                    best.insert(Ipv4Cidr::new(addr, route.len).unwrap(), addr);
                }
                *done = true;
            }
            let local_ip = best.get(&cidr).copied().unwrap_or(fallback);
            if seen.insert((link.index, cidr, local_ip, route.on_link, route.metric)) {
                physical_subnets.push(
                    PhysicalSubnetInfo {
                        cidr,
                        interface_name: link.name.clone(),
                        interface_index: link.index,
                        local_ip,
                        on_link: route.on_link,
                        metric: route.metric,
                    }
                    .into(),
                );
            }
        }
    }
    HostNetworkInventory {
        physical_subnets,
        physical_prefixes: physical_prefixes(&links),
        overlay_prefixes: overlay_interface_prefixes(&links),
        local_ips: local_interface_ips(links).into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{HostInterface, physical_subnets};
    use super::*;

    #[test]
    fn matches_original_projection_for_ties_gateway_and_duplicates() {
        let gateway = HostRoute {
            ip: "192.168.20.0".parse().unwrap(),
            len: 24,
            on_link: false,
            metric: 9,
        };
        let links = HostInterfaces::from([(
            1,
            HostInterface {
                up: true,
                index: 1,
                addresses: vec![
                    ("10.0.0.2".parse().unwrap(), 24),
                    ("10.0.0.1".parse().unwrap(), 24),
                    ("10.2.0.3".parse().unwrap(), 28),
                ],
                routes: vec![
                    gateway,
                    gateway,
                    HostRoute {
                        metric: 20,
                        ..gateway
                    },
                ],
                ..Default::default()
            },
        )]);
        let expected: Vec<_> = physical_subnets(&links)
            .into_iter()
            .map(super::super::super::ExitCandidate::from)
            .collect();
        assert_eq!(project(links).physical_subnets, expected);
    }
}

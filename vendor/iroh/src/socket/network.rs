//! Lifetimes of actual local bindings across interface updates.
use std::{collections::HashSet, net::IpAddr, sync::Arc};

#[cfg(not(wasm_browser))]
use super::{MappedAddrs, ObservationValidity, transports};
#[cfg(not(wasm_browser))]
use iroh_base::CustomAddr;
#[cfg(not(wasm_browser))]
use netwatch::interfaces::{Interface, IpNet, State};
#[cfg(not(wasm_browser))]
use std::{
    collections::HashMap,
    io,
    sync::{Mutex, Weak},
};

// Unspecified addresses represent work still waiting for a source in each
// family. They participate in the same intersection as concrete bindings.
#[cfg(not(wasm_browser))]
const WILDCARDS: [IpAddr; 2] = [
    IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
    IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
];

/// The same change is queued independently for remote actors and gateway recovery.
#[derive(Debug, Clone)]
pub(super) struct NetworkChange {
    pub(super) is_major: bool,
    pub(super) families: [bool; 2],
    pub(super) unaffected_ips: Option<Arc<HashSet<IpAddr>>>,
}

impl NetworkChange {
    pub(super) fn forced(&self) -> bool {
        self.unaffected_ips.is_none()
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn affects_round(
        &self,
        sources: &std::collections::BTreeSet<IpAddr>,
        bindings: &[std::net::SocketAddr],
    ) -> bool {
        let Some(unchanged) = &self.unaffected_ips else {
            return true;
        };
        if sources.is_empty() {
            bindings
                .iter()
                .any(|addr| self.families[usize::from(addr.is_ipv6())])
        } else {
            sources.iter().any(|ip| !unchanged.contains(ip))
        }
    }

    pub(super) fn merge(&mut self, newer: Self) {
        self.is_major |= newer.is_major;
        for (pending, new) in self.families.iter_mut().zip(newer.families) {
            *pending |= new;
        }
        // An IP is unaffected only if every coalesced change kept it intact.
        // None means there is no reliable per-IP exemption.
        self.unaffected_ips =
            self.unaffected_ips
                .take()
                .zip(newer.unaffected_ips)
                .map(|(mut old, new)| {
                    if !Arc::ptr_eq(&old, &new) {
                        Arc::make_mut(&mut old).retain(|ip| new.contains(ip));
                    }
                    old
                });
    }
}

#[cfg(not(wasm_browser))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    interface: Interface,
    address: IpNet,
}

#[cfg(not(wasm_browser))]
fn binding(state: &State, ip: IpAddr) -> Option<Binding> {
    state
        .interfaces
        .values()
        .filter(|interface| interface.is_up())
        .find_map(|interface| {
            interface
                .addrs()
                .find(|address| {
                    address.addr() == ip
                        || (ip.is_loopback()
                            && matches!((address, ip),
                (IpNet::V4(network), IpAddr::V4(ip)) if network.contains(&ip)))
                })
                .map(|address| Binding {
                    interface: interface.clone(),
                    address,
                })
        })
}

#[cfg(not(wasm_browser))]
pub(super) fn has_binding(state: &State, ip: IpAddr) -> bool {
    binding(state, ip).is_some()
}

#[cfg(not(wasm_browser))]
#[derive(Debug)]
struct Generation {
    binding: Binding,
    route_source: Option<IpAddr>,
    epoch: Weak<Mutex<u64>>,
}

#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub(super) struct Bindings {
    state: State,
    generations: HashMap<(IpAddr, Option<std::net::SocketAddr>), Generation>,
    families: [Arc<Mutex<u64>>; 2],
    direct: HashMap<CustomAddr, Weak<Mutex<u64>>>,
}

#[cfg(not(wasm_browser))]
impl Bindings {
    pub(super) fn new(state: State) -> Self {
        Self {
            state,
            generations: HashMap::new(),
            direct: HashMap::new(),
            families: std::array::from_fn(|_| Arc::default()),
        }
    }

    pub(super) fn state(&self) -> &State {
        &self.state
    }

    pub(super) fn capture_route(
        &mut self,
        ip: IpAddr,
        destination: Option<std::net::SocketAddr>,
        state: &State,
        changed: &tokio::sync::Notify,
    ) -> io::Result<ObservationValidity> {
        let current = binding(state, ip).ok_or(io::ErrorKind::AddrNotAvailable)?;
        let route_source = destination
            .map(|dest| route_source_for(ip, dest, state))
            .transpose()?;
        let key = (ip, destination);
        if let Some(generation) = self.generations.get(&key)
            && generation.binding == current
            && generation.route_source == route_source
            && let Some(epoch) = generation.epoch.upgrade()
        {
            return Ok(ObservationValidity {
                observed_generation: *epoch.lock().expect("binding epoch"),
                generation: epoch.clone(),
            });
        }
        let epoch = Arc::new(Mutex::new(0));
        if let Some(previous) = self.generations.insert(
            key,
            Generation {
                binding: current,
                route_source,
                epoch: Arc::downgrade(&epoch),
            },
        ) && let Some(epoch) = previous.epoch.upgrade()
        {
            let mut value = epoch.lock().expect("binding epoch");
            *value = value.wrapping_add(1);
            drop(value);
            // A new capture can discover a route change before netmon.
            changed.notify_waiters();
        }
        Ok(ObservationValidity {
            generation: epoch,
            observed_generation: 0,
        })
    }

    pub(super) fn family(&self, ipv6: bool) -> ObservationValidity {
        let generation = self.families[usize::from(ipv6)].clone();
        let observed_generation = *generation.lock().expect("family epoch");
        ObservationValidity {
            generation,
            observed_generation,
        }
    }

    /// The sender owns the actual channel source, which can become known only
    /// after the first packet. Check it at each change, not after a later wake
    /// when a removed address may already have returned.
    pub(super) fn direct_validation(&mut self, address: &CustomAddr) -> ObservationValidity {
        self.direct.retain(|_, epoch| epoch.strong_count() > 0);
        let epoch = self.direct.entry(address.clone()).or_default();
        let generation = epoch.upgrade().unwrap_or_else(|| {
            let generation = Arc::default();
            *epoch = Arc::downgrade(&generation);
            generation
        });
        ObservationValidity {
            generation,
            observed_generation: 0,
        }
    }

    /// Explicit notifications with no visible difference also report NAT-only changes.
    pub(super) fn update(
        &mut self,
        state: State,
        is_major: bool,
        force_if_unchanged: bool,
        extra_sources: impl Iterator<Item = IpAddr>,
        mapped: &MappedAddrs,
    ) -> Option<NetworkChange> {
        let same = self.state == state;
        let forced = same && force_if_unchanged;
        let mut changed = std::array::from_fn(|family| {
            forced
                || self.state.default_route_interface != state.default_route_interface
                || self.state.last_unsuspend != state.last_unsuspend
                || self.state.interfaces.iter().any(|(name, old)| {
                    let before: Vec<_> = old
                        .addrs()
                        .filter(|address| address.addr().is_ipv6() == (family == 1))
                        .collect();
                    state
                        .interfaces
                        .get(name)
                        .map_or(!before.is_empty(), |new| {
                            (!before.is_empty() && old != new)
                                || before
                                    != new
                                        .addrs()
                                        .filter(|address| address.addr().is_ipv6() == (family == 1))
                                        .collect::<Vec<_>>()
                        })
                })
                || state.interfaces.iter().any(|(name, new)| {
                    !self.state.interfaces.contains_key(name)
                        && new
                            .addrs()
                            .any(|address| address.addr().is_ipv6() == (family == 1))
                })
        });
        self.generations.retain(|(ip, destination), generation| {
            let Some(epoch) = generation.epoch.upgrade() else {
                return false;
            };
            if forced
                || binding(&state, *ip).as_ref() != Some(&generation.binding)
                || destination.is_some_and(|destination| {
                    route_source_for(*ip, destination, &state).ok() != generation.route_source
                })
                || (destination.is_none()
                    && self.state.default_route_interface != state.default_route_interface)
                || self.state.last_unsuspend != state.last_unsuspend
            {
                changed[usize::from(ip.is_ipv6())] = true;
                let mut value = epoch.lock().expect("binding epoch");
                *value = value.wrapping_add(1);
                false
            } else {
                true
            }
        });
        for (changed, epoch) in changed.iter().zip(&self.families) {
            if *changed {
                let mut value = epoch.lock().expect("family epoch");
                *value = value.wrapping_add(1);
            }
        }
        if !changed.contains(&true) {
            self.state = state;
            return None;
        }
        let unaffected_ips = (!forced).then(|| {
            // Loopback aliases can be used without individual interface entries.
            let mut ips: HashSet<_> = state
                .interfaces
                .values()
                .flat_map(Interface::addrs)
                .map(|address| address.addr())
                .chain(extra_sources)
                .chain(self.generations.keys().map(|(ip, _)| *ip))
                .filter(|ip| {
                    binding(&self.state, *ip).is_some_and(|old| Some(old) == binding(&state, *ip))
                })
                .collect();
            for (ip, changed) in WILDCARDS.into_iter().zip(changed) {
                if !changed {
                    ips.insert(ip);
                }
            }
            Arc::new(ips)
        });
        self.direct.retain(|address, epoch| {
            let Some(epoch) = epoch.upgrade() else {
                return false;
            };
            if unaffected_ips
                .as_deref()
                .is_some_and(|ips| custom_survives(mapped, address, ips))
            {
                return true;
            }
            *epoch.lock().expect("direct path epoch") += 1;
            false
        });
        self.state = state;
        Some(NetworkChange {
            is_major,
            families: changed,
            unaffected_ips,
        })
    }
}

#[cfg(not(wasm_browser))]
fn route_source_for(
    ip: IpAddr,
    destination: std::net::SocketAddr,
    state: &State,
) -> io::Result<IpAddr> {
    if !ip.is_unspecified() {
        let bound = std::net::SocketAddr::new(ip, 0);
        if let Ok(socket) = std::net::UdpSocket::bind(bound)
            && socket.connect(destination).is_ok()
            && let Ok(local) = socket.local_addr()
        {
            return Ok(local.ip());
        }
        if binding(state, ip).is_some() {
            return Ok(ip);
        }
    }
    let source = if destination.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = std::net::UdpSocket::bind(source)?;
    socket.connect(destination)?;
    Ok(socket.local_addr()?.ip())
}

#[cfg(not(wasm_browser))]
fn custom_survives(
    mapped: &MappedAddrs,
    address: &CustomAddr,
    unchanged: &HashSet<IpAddr>,
) -> bool {
    // Until the TCP sender has a channel (e.g. waiting for path IDs), only
    // the family of the admitted IP + port is known. Once that family
    // changes, only the sender can prove the actual source survived.
    mapped.custom_network_path_is_current(address, unchanged)
        || match address.data().len() {
            6 => unchanged.contains(&WILDCARDS[0]),
            18 => unchanged.contains(&WILDCARDS[1]),
            _ => false,
        }
}

#[cfg(not(wasm_browser))]
/// A transport with an unchanged actual source keeps its current QUIC path.
pub(super) fn path_is_affected(
    mapped: &MappedAddrs,
    path: noq_proto::FourTuple,
    unchanged: Option<&HashSet<IpAddr>>,
) -> bool {
    match mapped.to_transport_addr(path.remote()) {
        Some(transports::Addr::Relay(..)) => false,
        Some(transports::Addr::Ip(remote)) => {
            let Some(ips) = unchanged else { return true };
            let mut source = path.local_ip();
            if let Some(id) = path.local_socket_id() {
                let Some(socket) = mapped
                    .udp_socket_pool
                    .get(transports::LocalSocketId::from_noq(id))
                else {
                    return true;
                };
                let bound = socket.binding().local_addr.ip();
                if !bound.is_unspecified() {
                    source = Some(bound);
                }
            }
            !ips.contains(&source.unwrap_or(WILDCARDS[usize::from(remote.is_ipv6())]))
        }
        Some(transports::Addr::Custom(address)) => {
            // A reconnectable relay can survive even a forced NAT refresh.
            match unchanged {
                Some(ips) => !custom_survives(mapped, &address, ips),
                None => !mapped.custom_network_path_is_current(&address, &HashSet::new()),
            }
        }
        _ => true,
    }
}

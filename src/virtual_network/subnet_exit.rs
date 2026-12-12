//! Provider-side LAN authority. A probe can select a persistent physical pin,
//! but only an approved offer can acquire a lease. Neither needs a TUN handle.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv6Addr},
};

use super::{
    BindingChange, ClientError, Hash, HostOffers, Ipv4Cidr, LanTarget, VerifyingKey,
    VirtualNetworkError, VirtualNetworkPool, VnBinding, VnPolicySnapshot,
    lan_forward::{FlowClock, LanForwarder, LanInterfaceBinding, LanReplyPacket, SnatFlowMeta},
    tun::PhysicalSubnetInfo,
};
use tokio::sync::mpsc;

type ExitError = io::Error;
type RetiredFlows = usize;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ApprovedExit {
    pub route_id: String,
    pub site_id: u32,
    pub prefix: Ipv4Cidr,
}

#[derive(Debug, Default)]
pub(super) struct ExitInventory {
    interfaces: Vec<PhysicalSubnetInfo>,
    local_ips: BTreeSet<IpAddr>,
}

pub(super) struct CheckedExits {
    inventory: ExitInventory,
    usable: BTreeMap<Hash, (ApprovedExit, LanInterfaceBinding)>,
    retry: bool,
}

#[derive(Clone)]
pub(super) enum SubnetExitProvider {
    #[cfg(target_os = "linux")]
    Linux,
    #[cfg(windows)]
    Windows,
    #[cfg(any(target_os = "android", test))]
    Android,
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    Unsupported,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    InMemory(std::sync::Arc<std::sync::Mutex<Vec<PhysicalSubnetInfo>>>),
}

impl SubnetExitProvider {
    pub(super) fn platform() -> Self {
        #[cfg(target_os = "linux")]
        return Self::Linux;
        #[cfg(windows)]
        return Self::Windows;
        #[cfg(target_os = "android")]
        return Self::Android;
        #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
        return Self::Unsupported;
    }

    fn supported(&self) -> Result<(), ExitError> {
        match self {
            #[cfg(any(target_os = "android", test))]
            Self::Android => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Android clients cannot advertise subnet routes",
            )),
            #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
            Self::Unsupported => Err(io::ErrorKind::Unsupported.into()),
            #[cfg(any(target_os = "linux", windows, test, feature = "miocube-test-hooks"))]
            _ => Ok(()),
        }
    }

    /// An empty *successful* inventory is authoritative. A failed read is
    /// never evidence that the requested subnet is not a physical LAN.
    pub(super) fn probe_advertisable_exits(&self) -> Result<ExitInventory, ExitError> {
        self.supported()?;
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let Self::InMemory(interfaces) = self {
            let interfaces = interfaces.lock().unwrap().clone();
            return Ok(ExitInventory {
                local_ips: interfaces.iter().map(|p| IpAddr::V4(p.local_ip)).collect(),
                interfaces,
            });
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            let (interfaces, local_ips) = super::tun::exit_interfaces()?;
            Ok(ExitInventory {
                interfaces,
                local_ips,
            })
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn check_binding(&self, pin: &LanInterfaceBinding) -> Result<(), ExitError> {
        self.supported()?;
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let Self::InMemory(_) = self {
            return Ok(());
        }
        #[cfg(any(target_os = "linux", windows))]
        return super::lan_forward::probe_binding(pin);
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = pin;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub(super) fn publication_pin(
        &self,
        prefix: Ipv4Cidr,
        existing: Option<&LanInterfaceBinding>,
    ) -> Result<LanInterfaceBinding, ClientError> {
        let inventory = self.probe_advertisable_exits()?;
        let pin = match existing {
            Some(pin) if inventory.covers(prefix, pin) => pin.clone(),
            Some(_) => {
                return Err(VirtualNetworkError::Conflict(
                    "the advertised subnet's original interface or source IP is no longer available",
                )
                .into());
            }
            None => LanInterfaceBinding::for_advertised_subnet(prefix, inventory.interfaces)?,
        };
        self.check_binding(&pin)?;
        Ok(pin)
    }

    /// Socket binding can itself enter the OS. Check it against the same
    /// immutable pins that will be used to publish the leases.
    pub(super) fn probe(
        &self,
        offers: &HostOffers,
        pins: &BTreeMap<String, LanInterfaceBinding>,
    ) -> io::Result<CheckedExits> {
        let inventory = self.probe_advertisable_exits()?;
        let mut usable = BTreeMap::new();
        let mut retry = false;
        for (&id, approval) in offers {
            let Some(pin) = pins.get(&id.to_hex()) else {
                continue;
            };
            if !inventory.covers(approval.prefix, pin) {
                continue;
            }
            match self.check_binding(pin) {
                Ok(()) => {
                    usable.insert(id, (approval.clone(), pin.clone()));
                }
                Err(error) => {
                    tracing::warn!(%error, offer = %id, "pinned LAN exit unavailable");
                    retry = true;
                }
            }
        }
        Ok(CheckedExits {
            inventory,
            usable,
            retry,
        })
    }
}

struct ExitLease {
    approval: ApprovedExit,
    pin: LanInterfaceBinding,
    generation: u64,
    sessions: BTreeMap<VerifyingKey, u64>,
}

pub(super) enum RevocationScope<'a> {
    All,
    Offer(Hash, u64),
    Peer {
        peer: VerifyingKey,
        changes: &'a super::RevocationScope,
        acl: &'a VnPolicySnapshot,
    },
}

#[derive(Default)]
pub(super) struct ExitDelta {
    pub granted: bool,
    pub retry: bool,
    retired: BTreeSet<Hash>,
    new_local_ips: BTreeSet<IpAddr>,
}

impl ExitDelta {
    pub(super) fn requires_revocation(&self) -> bool {
        !self.retired.is_empty() || !self.new_local_ips.is_empty()
    }

    pub(super) fn session_changes(&self, offers: &HostOffers) -> super::RevocationScope {
        let mut scope = super::RevocationScope::withdrawn(self.retired.iter().copied());
        for (&id, offer) in offers {
            if self
                .new_local_ips
                .iter()
                .any(|ip| matches!(ip, IpAddr::V4(dst) if offer.prefix.contains_ip(*dst)))
            {
                scope.include(
                    VnBinding::Offer(id),
                    BindingChange::LocalAddresses(self.new_local_ips.clone()),
                );
            }
        }
        scope
    }
}

pub(super) struct SubnetExit {
    provider: SubnetExitProvider,
    inventory: ExitInventory,
    leases: BTreeMap<Hash, ExitLease>,
    next_generation: u64,
    // One forwarder enforces the aggregate node and member limits across offers.
    lan: LanForwarder,
}

impl SubnetExit {
    pub(super) fn new(pool: VirtualNetworkPool, replies: mpsc::Sender<LanReplyPacket>) -> Self {
        Self {
            provider: SubnetExitProvider::platform(),
            inventory: ExitInventory::default(),
            leases: BTreeMap::new(),
            next_generation: 0,
            lan: LanForwarder::new(
                replies,
                pool,
                #[cfg(any(test, feature = "miocube-test-hooks"))]
                false,
            ),
        }
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub(super) fn use_memory(
        &mut self,
        interfaces: std::sync::Arc<std::sync::Mutex<Vec<PhysicalSubnetInfo>>>,
        loopback: bool,
    ) {
        if cfg!(target_os = "android") {
            return;
        }
        // Replacing a simulated consumer driver on the same host is not
        // revocation. Reconciliation will still retire every mismatched pin.
        if !matches!(self.provider, SubnetExitProvider::InMemory(_))
            || self.lan.allow_loopback_lan != loopback
        {
            self.revoke(RevocationScope::All);
        }
        self.provider = SubnetExitProvider::InMemory(interfaces);
        self.lan.allow_loopback_lan = loopback;
    }

    pub(super) fn ensure_supported(&self) -> Result<(), ExitError> {
        self.provider.supported()
    }

    pub(super) fn provider(&self) -> SubnetExitProvider {
        self.provider.clone()
    }

    pub(super) fn retire_offer(&mut self, id: Hash) {
        if let Some(lease) = self.leases.get(&id) {
            self.revoke(RevocationScope::Offer(id, lease.generation));
        }
    }

    pub(super) fn reconcile(
        &mut self,
        pool: VirtualNetworkPool,
        result: io::Result<CheckedExits>,
    ) -> ExitDelta {
        self.lan.update_pool(pool);
        let mut delta = ExitDelta::default();
        let checked = match result {
            Ok(checked) => checked,
            Err(error) => {
                delta.retired.extend(self.leases.keys().copied());
                self.revoke(RevocationScope::All);
                if error.kind() != io::ErrorKind::Unsupported {
                    tracing::warn!(%error, "LAN exit inventory unavailable");
                    delta.retry = true;
                }
                return delta;
            }
        };
        delta.retry = checked.retry;
        if !self.leases.is_empty() {
            delta.new_local_ips = checked
                .inventory
                .local_ips
                .difference(&self.inventory.local_ips)
                .copied()
                .collect();
        }
        self.inventory = checked.inventory;

        for (&id, lease) in &self.leases {
            if !checked
                .usable
                .get(&id)
                .is_some_and(|(offer, pin)| offer == &lease.approval && pin == &lease.pin)
            {
                delta.retired.insert(id);
            }
        }
        for &id in &delta.retired {
            self.retire_offer(id);
        }
        for (id, (approval, pin)) in checked.usable {
            if self.leases.contains_key(&id) {
                continue;
            }
            self.next_generation += 1;
            self.leases.insert(
                id,
                ExitLease {
                    approval,
                    pin,
                    generation: self.next_generation,
                    sessions: BTreeMap::new(),
                },
            );
            delta.granted = true;
        }
        delta
    }

    pub(super) fn revoke(&mut self, scope: RevocationScope<'_>) -> RetiredFlows {
        let (peer, changes, acl) = match scope {
            RevocationScope::All => {
                self.inventory = ExitInventory::default();
                self.leases.clear();
                return self.lan.revoke_flows(|_| true);
            }
            RevocationScope::Offer(id, generation) => {
                if self.leases.get(&id).map(|l| l.generation) != Some(generation) {
                    return 0;
                }
                self.leases.remove(&id);
                return self.lan.revoke_flows(|meta| meta.offer_id == id);
            }
            RevocationScope::Peer { peer, changes, acl } => (peer, changes, acl),
        };
        let mut changed = false;
        for (&id, lease) in &mut self.leases {
            let Some(generation) = lease.sessions.get_mut(&peer) else {
                continue;
            };
            match changes.change(VnBinding::Offer(id)) {
                Some(BindingChange::Withdrawn) => {
                    lease.sessions.remove(&peer);
                }
                Some(
                    BindingChange::SendHandle
                    | BindingChange::SubnetAcl(_)
                    | BindingChange::LocalAddresses(_),
                ) => {
                    // Invalidate queued replies, not the surviving TCP sockets.
                    self.next_generation += 1;
                    *generation = self.next_generation;
                }
                _ => continue,
            }
            changed = true;
        }
        if !changed {
            return 0;
        }
        self.lan.reconcile_sessions(|meta| {
            let lease = self.leases.get(&meta.offer_id)?;
            let target = (meta.dst_ipv4, meta.proto, meta.dst_port);
            if meta.peer == peer
                && changes
                    .change(VnBinding::Offer(meta.offer_id))
                    .is_some_and(|change| change.denies_target(acl, target))
            {
                return None;
            }
            lease.sessions.get(&meta.peer).copied()
        })
    }

    pub(super) fn has_leases(&self) -> bool {
        !self.leases.is_empty()
    }

    pub(super) fn ready(&self, id: Hash) -> bool {
        self.leases.contains_key(&id)
    }

    pub(super) fn permits_target(&self, id: Hash, target: LanTarget) -> bool {
        self.leases.get(&id).is_some_and(|lease| {
            lease.approval.prefix.contains_unicast_host(target.0)
                && lease.pin.local_ip != target.0
                && !self.inventory.local_ips.contains(&IpAddr::V4(target.0))
        })
    }

    pub(super) fn forward(
        &mut self,
        offer_id: Hash,
        peer: VerifyingKey,
        target: LanTarget,
        via6_peer_src: Option<Ipv6Addr>,
        packet: &[u8],
    ) -> io::Result<()> {
        if !self.permits_target(offer_id, target) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let lease = self.leases.get_mut(&offer_id).unwrap();
        let generation = lease.sessions.entry(peer).or_insert_with(|| {
            self.next_generation += 1;
            self.next_generation
        });
        self.lan.handle_outbound_from_member(
            SnatFlowMeta {
                peer,
                route_id: lease.approval.route_id.clone(),
                site_id: lease.approval.site_id,
                via6_peer_src,
                dst_ipv4: target.0,
                proto: target.1,
                dst_port: target.2,
                offer_id,
                session_generation: *generation,
            },
            packet,
            &lease.pin,
            &self.inventory.local_ips,
        )
    }

    pub(super) fn accepts_reply(&self, meta: &SnatFlowMeta) -> bool {
        self.leases
            .get(&meta.offer_id)
            .and_then(|lease| lease.sessions.get(&meta.peer))
            == Some(&meta.session_generation)
            && self.permits_target(meta.offer_id, (meta.dst_ipv4, meta.proto, meta.dst_port))
    }

    pub(super) fn interfaces(&self) -> &[PhysicalSubnetInfo] {
        &self.inventory.interfaces
    }

    pub(super) fn clock(&self) -> &FlowClock {
        &self.lan.clock
    }

    pub(super) fn active_flow_count(&self) -> usize {
        self.lan.active_flow_count()
    }
}

impl ExitInventory {
    fn covers(&self, prefix: Ipv4Cidr, pin: &LanInterfaceBinding) -> bool {
        pin.interface_index != 0
            && prefix.is_subnet_of(&pin.subnet)
            && self.local_ips.contains(&IpAddr::V4(pin.local_ip))
            && self.interfaces.iter().any(|entry| pin.matches(entry))
    }
}

impl LanInterfaceBinding {
    fn for_advertised_subnet(
        prefix: Ipv4Cidr,
        mut physical: Vec<PhysicalSubnetInfo>,
    ) -> Result<Self, ClientError> {
        physical.retain(|entry| entry.interface_index != 0 && prefix.is_subnet_of(&entry.cidr));
        physical.sort_by_key(|entry| {
            (
                Reverse(entry.on_link),
                Reverse(entry.cidr.prefix_len()),
                entry.metric,
                entry.local_ip,
            )
        });
        let mut physical = physical.into_iter();
        let entry = physical.next().ok_or(VirtualNetworkError::NotPhysicalLan)?;

        if physical
            .take_while(|other| {
                other.cidr == entry.cidr
                    && other.on_link == entry.on_link
                    && other.metric == entry.metric
            })
            .any(|other| other.interface_index != entry.interface_index)
        {
            return Err(VirtualNetworkError::Conflict(
                "multiple physical interfaces cover the advertised subnet",
            )
            .into());
        }
        Ok(Self {
            local_ip: entry.local_ip,
            interface_name: entry.interface_name,
            interface_index: entry.interface_index,
            subnet: entry.cidr,
        })
    }

    fn matches(&self, entry: &PhysicalSubnetInfo) -> bool {
        self.local_ip == entry.local_ip
            && self.interface_name == entry.interface_name
            && self.interface_index == entry.interface_index
            && self.subnet == entry.cidr
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn pool() -> VirtualNetworkPool {
        VirtualNetworkPool {
            ipv4: "100.64.0.0/10".parse().unwrap(),
            ipv6_ula: "fd12:3456:789a::/48".parse().unwrap(),
        }
    }

    fn lan() -> PhysicalSubnetInfo {
        PhysicalSubnetInfo {
            cidr: "198.18.0.0/24".parse().unwrap(),
            interface_name: "test-lan".into(),
            interface_index: 42,
            local_ip: Ipv4Addr::new(198, 18, 0, 20),
            on_link: true,
            metric: 10,
        }
    }

    fn approved() -> ApprovedExit {
        ApprovedExit {
            route_id: "office".into(),
            site_id: 7,
            prefix: lan().cidr,
        }
    }

    #[test]
    fn android_rejects_both_provider_operations_even_with_a_persisted_pin() {
        let (tx, _) = mpsc::channel(1);
        let mut exit = SubnetExit::new(pool(), tx);
        exit.provider = SubnetExitProvider::Android;
        let pin = LanInterfaceBinding::for_advertised_subnet(lan().cidr, vec![lan()]).unwrap();
        let error = exit
            .provider
            .publication_pin(lan().cidr, Some(&pin))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert!(matches!(
            exit.provider.probe(
                &HostOffers::from([(Hash::digest(b"office"), approved())]),
                &BTreeMap::from([(Hash::digest(b"office").to_hex(), pin)]),
            ),
            Err(error) if error.kind() == io::ErrorKind::Unsupported
        ));
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn only_a_current_approved_lease_can_forward_or_return_a_packet() {
        use super::super::{
            VnProto,
            lan_forward::{ipv4_packet, udp_segment},
        };
        use std::{sync::Arc, time::Duration};
        use tokio::{net::UdpSocket, time::timeout};

        let (tx, mut replies) = mpsc::channel(4);
        let mut exit = SubnetExit::new(pool(), tx);
        let interfaces = Arc::new(std::sync::Mutex::new(vec![lan()]));
        exit.use_memory(interfaces.clone(), true);
        let id = Hash::digest(b"office");
        let pin = exit.provider.publication_pin(lan().cidr, None).unwrap();
        let pins = BTreeMap::from([(id.to_hex(), pin)]);
        let offers = HostOffers::from([(id, approved())]);
        let peer = p2panda_core::SigningKey::generate().verifying_key();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dst = Ipv4Addr::new(198, 18, 0, 10);
        let port = socket.local_addr().unwrap().port();
        let target = (dst, VnProto::Udp, Some(port));
        let packet = ipv4_packet(
            Ipv4Addr::new(100, 64, 0, 5),
            dst,
            VnProto::Udp,
            udp_segment((12345, port), b"request"),
        );
        let send = |exit: &mut SubnetExit| exit.forward(id, peer, target, None, &packet);
        let reconcile = |exit: &mut SubnetExit, offers: &HostOffers| {
            let checked = exit.provider.probe(offers, &pins);
            exit.reconcile(pool(), checked);
        };
        reconcile(&mut exit, &HostOffers::new());
        assert_eq!(
            send(&mut exit).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        reconcile(&mut exit, &offers);
        let old_generation = exit.leases[&id].generation;
        let round_trip = async |exit: &mut SubnetExit, rx: &mut mpsc::Receiver<LanReplyPacket>| {
            send(exit).unwrap();
            timeout(Duration::from_secs(3), async {
                let mut buf = [0; 32];
                let (size, from) = socket.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..size], b"request");
                socket.send_to(b"response", from).await.unwrap();
                let reply = rx.recv().await.unwrap();
                assert!(reply.inner_ip_packet.ends_with(b"response"));
                reply.meta
            })
            .await
            .unwrap()
        };
        let old = round_trip(&mut exit, &mut replies).await;
        assert!(exit.accepts_reply(&old));
        interfaces.lock().unwrap()[0].interface_name = "renamed".into();
        reconcile(&mut exit, &offers);
        assert!(send(&mut exit).is_err());
        assert!(!exit.accepts_reply(&old));

        *interfaces.lock().unwrap() = vec![lan()];
        reconcile(&mut exit, &offers);
        let live = round_trip(&mut exit, &mut replies).await;
        exit.revoke(RevocationScope::Offer(id, old_generation));
        assert!(exit.accepts_reply(&live));
        assert!(!exit.accepts_reply(&old));
        let current = round_trip(&mut exit, &mut replies).await;
        assert!(exit.accepts_reply(&current));
        interfaces.lock().unwrap().clear();
        // Publication must not reuse the previous reconciliation snapshot.
        let error = exit.provider.publication_pin(lan().cidr, None).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<VirtualNetworkError>(),
            Some(VirtualNetworkError::NotPhysicalLan)
        ));
        assert!(
            exit.provider
                .probe_advertisable_exits()
                .unwrap()
                .interfaces
                .is_empty()
        );
        reconcile(&mut exit, &offers);
        assert!(send(&mut exit).is_err());
        assert!(!exit.accepts_reply(&live));
    }

    #[test]
    fn subnet_offer_prefers_directly_attached_interface_over_gateway_route() {
        let cidr = "192.168.63.0/24".parse().unwrap();
        let gateway = PhysicalSubnetInfo {
            cidr,
            on_link: false,
            metric: 0,
            interface_name: "Ethernet".into(),
            interface_index: 2,
            local_ip: Ipv4Addr::new(10, 0, 0, 2),
        };
        let wifi = PhysicalSubnetInfo {
            cidr,
            on_link: true,
            metric: 0,
            interface_name: "Wi-Fi".into(),
            interface_index: 3,
            local_ip: Ipv4Addr::new(192, 168, 63, 23),
        };

        let binding =
            LanInterfaceBinding::for_advertised_subnet(cidr, vec![gateway, wifi.clone()]).unwrap();
        assert!(binding.matches(&wifi));
    }

    #[test]
    fn subnet_offer_rejects_two_directly_attached_interfaces() {
        let cidr = "192.168.63.0/24".parse().unwrap();
        let ethernet = PhysicalSubnetInfo {
            cidr,
            on_link: true,
            metric: 0,
            interface_name: "Ethernet".into(),
            interface_index: 2,
            local_ip: Ipv4Addr::new(192, 168, 63, 2),
        };
        let wifi = PhysicalSubnetInfo {
            cidr,
            on_link: true,
            metric: 0,
            interface_name: "Wi-Fi".into(),
            interface_index: 3,
            local_ip: Ipv4Addr::new(192, 168, 63, 23),
        };

        let error =
            LanInterfaceBinding::for_advertised_subnet(cidr, vec![ethernet, wifi]).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<VirtualNetworkError>(),
            Some(VirtualNetworkError::Conflict(
                "multiple physical interfaces cover the advertised subnet"
            ))
        ));
    }
}

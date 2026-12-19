//! Only approved offers with a current physical pin can acquire a lease.
//! Android additionally requires a live VPN lease for per-socket protection.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use super::{
    BindingChange, ClientError, Hash, HostOffers, Ipv4Cidr, LanTarget, VerifyingKey,
    VirtualNetworkError, VirtualNetworkPool, VnBinding, VnPolicySnapshot,
    lan_forward::{
        FlowClock, LanForwarder, LanInterfaceBinding, LanReplyPacket, SnatFlowMeta, TcpDownstream,
    },
    tun::ExitCandidate,
};
use miocube_core::virtual_network::packet::ValidatedPacket;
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
    interfaces: Vec<ExitCandidate>,
    local_ips: BTreeSet<IpAddr>,
    #[cfg(target_os = "android")]
    unavailable: Vec<(LanInterfaceBinding, String)>,
}

impl From<super::tun::HostNetworkInventory> for ExitInventory {
    fn from(snapshot: super::tun::HostNetworkInventory) -> Self {
        Self {
            interfaces: snapshot.physical_subnets,
            local_ips: snapshot.local_ips.into_iter().collect(),
            #[cfg(target_os = "android")]
            unavailable: Vec::new(),
        }
    }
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
    #[cfg(target_os = "android")]
    Android,
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    Unsupported,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    InMemory(std::sync::Arc<std::sync::Mutex<Vec<ExitCandidate>>>),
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
            #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
            Self::Unsupported => Err(io::ErrorKind::Unsupported.into()),
            #[cfg(any(
                target_os = "linux",
                windows,
                target_os = "android",
                test,
                feature = "miocube-test-hooks"
            ))]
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
                local_ips: interfaces
                    .iter()
                    .map(|p| IpAddr::V4(p.physical.local_ip))
                    .collect(),
                interfaces,
                #[cfg(target_os = "android")]
                unavailable: Vec::new(),
            });
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            let (interfaces, local_ips) = super::tun::exit_interfaces()?;
            Ok(ExitInventory {
                interfaces: interfaces.into_iter().map(Into::into).collect(),
                local_ips,
            })
        }
        #[cfg(target_os = "android")]
        {
            Ok(super::tun::android::inventory()?.into())
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn check_binding(&self, pin: &LanInterfaceBinding) -> Result<(), ExitError> {
        self.supported()?;
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if let Self::InMemory(_) = self {
            return Ok(());
        }
        #[cfg(any(target_os = "linux", windows, target_os = "android"))]
        return super::lan_forward::probe_binding(pin);
        #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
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
        #[cfg(target_os = "android")]
        if inventory.interfaces.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "没有可用的直连 Wi-Fi 私网",
            )
            .into());
        }
        let pin = match existing {
            Some(pin) if inventory.covers(prefix, pin) => pin.clone(),
            Some(_) => {
                return Err(VirtualNetworkError::Conflict(
                    "the advertised subnet's original interface or source IP is no longer available",
                )
                .into());
            }
            None => LanInterfaceBinding::for_advertised_subnet(prefix, &inventory.interfaces)?,
        };
        if !inventory.permits_prefix(prefix) {
            return Err(VirtualNetworkError::NotPhysicalLan.into());
        }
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
        self.probe_inventory(offers, pins, inventory)
    }

    pub(super) fn probe_inventory(
        &self,
        offers: &HostOffers,
        pins: &BTreeMap<String, LanInterfaceBinding>,
        inventory: ExitInventory,
    ) -> io::Result<CheckedExits> {
        let mut usable = BTreeMap::new();
        #[cfg(not(target_os = "android"))]
        let mut tested = BTreeMap::new();
        let mut retry = false;
        // The UI needs capability even before the first offer. Probe once per
        // physical binding, not once per approved route on that binding.
        #[cfg(target_os = "android")]
        let inventory = {
            let mut inventory = inventory;
            for entry in &inventory.interfaces {
                let pin = LanInterfaceBinding::from(entry);
                if let Err(error) =
                    super::tun::android::probe_once(&pin, || self.check_binding(&pin))
                {
                    retry |= error.kind() != io::ErrorKind::NotConnected;
                    inventory.unavailable.push((pin, error.to_string()));
                }
            }
            inventory
        };
        for (&id, approval) in offers {
            let Some(pin) = pins.get(&id.to_hex()) else {
                continue;
            };
            if !inventory.covers(approval.prefix, pin) {
                continue;
            }
            #[cfg(target_os = "android")]
            if inventory
                .unavailable
                .iter()
                .any(|(failed, _)| failed == pin)
            {
                continue;
            }
            #[cfg(not(target_os = "android"))]
            if let Err(error) = tested
                .entry((
                    pin.interface_index,
                    pin.interface_name.as_str(),
                    pin.local_ip,
                    pin.subnet,
                ))
                .or_insert_with(|| self.check_binding(pin))
            {
                tracing::warn!(%error, offer = %id, "pinned LAN exit unavailable");
                retry = true;
                continue;
            }
            usable.insert(id, (approval.clone(), pin.clone()));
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
    pool: VirtualNetworkPool,
    #[cfg(target_os = "android")]
    pub(super) failure: Option<String>,
    inventory: ExitInventory,
    leases: BTreeMap<Hash, ExitLease>,
    next_generation: u64,
    retry_delay: Duration,
    // One forwarder enforces the aggregate node and member limits across offers.
    lan: LanForwarder,
}

impl SubnetExit {
    pub(super) fn new(pool: VirtualNetworkPool, replies: mpsc::Sender<LanReplyPacket>) -> Self {
        Self {
            provider: SubnetExitProvider::platform(),
            pool,
            #[cfg(target_os = "android")]
            failure: None,
            inventory: ExitInventory::default(),
            leases: BTreeMap::new(),
            next_generation: 0,
            retry_delay: Duration::from_secs(1),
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
        interfaces: std::sync::Arc<std::sync::Mutex<Vec<ExitCandidate>>>,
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

    /// Install before publishing any exit lease. Existing flow workers own
    /// their sink for their lifetime.
    pub(super) fn set_tcp_downstream(&mut self, sink: Arc<dyn TcpDownstream>) {
        self.lan.downstream = Some(sink);
    }

    /// Called once when arming a new exit retry, not on a coalesced wake.
    pub(super) fn next_retry_delay(&mut self) -> Duration {
        let delay = self.retry_delay;
        self.retry_delay = (delay * 2).min(Duration::from_secs(30));
        delay
    }

    pub(super) fn reset_retry_delay(&mut self) {
        self.retry_delay = Duration::from_secs(1);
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
        self.pool = pool;
        self.lan.update_pool(pool);
        let mut delta = ExitDelta::default();
        let mut checked = match result {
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
        checked
            .usable
            .retain(|_, (_, pin)| pin.android.is_none() || !pin.subnet.overlaps(&pool.ipv4));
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
        self.retire_offers(&delta.retired);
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
        if delta.granted || delta.requires_revocation() {
            self.reset_retry_delay();
        }
        delta
    }

    fn retire_offers(&mut self, retired: &BTreeSet<Hash>) {
        if !retired.is_empty() {
            self.leases.retain(|id, _| !retired.contains(id));
            self.lan
                .revoke_flows(|meta| retired.contains(&meta.offer_id));
        }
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
        self.lan.reconcile_peer(peer, |meta| {
            let lease = self.leases.get(&meta.offer_id)?;
            let target = (meta.dst_ipv4, meta.proto, meta.dst_port);
            if changes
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

    #[cfg(any(test, target_os = "android"))]
    pub(super) fn retire_matching(
        &mut self,
        matches: impl Fn(&LanInterfaceBinding) -> bool,
    ) -> ExitDelta {
        let mut delta = ExitDelta::default();
        for (&id, lease) in &self.leases {
            if matches(&lease.pin) {
                delta.retired.insert(id);
            }
        }
        self.retire_offers(&delta.retired);
        delta
    }

    #[cfg(any(test, target_os = "android"))]
    pub(super) fn binding_failed(
        &mut self,
        pin: &LanInterfaceBinding,
        meta: &SnatFlowMeta,
    ) -> ExitDelta {
        if !self.leases.get(&meta.offer_id).is_some_and(|lease| {
            &lease.pin == pin && lease.sessions.get(&meta.peer) == Some(&meta.session_generation)
        }) {
            return ExitDelta::default();
        }
        self.retire_matching(|binding| binding == pin)
    }

    pub(super) fn ready(&self, id: Hash) -> bool {
        #[cfg(target_os = "android")]
        return self
            .leases
            .get(&id)
            .is_some_and(|lease| super::tun::android::current_binding(&lease.pin, None));
        #[cfg(not(target_os = "android"))]
        self.leases.contains_key(&id)
    }

    pub(super) fn permits_target(&self, id: Hash, target: LanTarget) -> bool {
        let Some(lease) = self.leases.get(&id) else {
            return false;
        };
        #[cfg(target_os = "android")]
        if !super::tun::android::current_binding(&lease.pin, Some(target.0)) {
            return false;
        }
        lease.approval.prefix.contains_unicast_host(target.0)
            && lease.pin.local_ip != target.0
            && !self.inventory.local_ips.contains(&IpAddr::V4(target.0))
    }

    /// For original validated TCP/UDP packets, before translation or TTL
    /// mutation. The caller has already authenticated the source VIP.
    pub(super) fn forward_validated(
        &mut self,
        offer_id: Hash,
        peer: VerifyingKey,
        target: LanTarget,
        member_v4: Ipv4Addr,
        packet: &ValidatedPacket<'_>,
    ) -> io::Result<()> {
        let via6 = match packet.parsed().src {
            IpAddr::V4(src) if src == member_v4 => None,
            IpAddr::V6(src) => Some(src),
            _ => return Err(io::ErrorKind::PermissionDenied.into()),
        };
        let site = self
            .leases
            .get(&offer_id)
            .ok_or(io::ErrorKind::PermissionDenied)?
            .approval
            .site_id;
        let (dst, _) = packet
            .socket_target(&self.pool, site)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if (dst, packet.parsed().proto, packet.parsed().dst_port) != target {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let meta = self.authorize(offer_id, peer, target, via6)?;
        self.lan.handle_view(
            meta,
            packet,
            member_v4,
            &self.leases[&offer_id].pin,
            &self.inventory.local_ips,
        )
    }

    pub(super) fn forward(
        &mut self,
        offer_id: Hash,
        peer: VerifyingKey,
        target: LanTarget,
        via6_peer_src: Option<Ipv6Addr>,
        packet: &[u8],
    ) -> io::Result<()> {
        let meta = self.authorize(offer_id, peer, target, via6_peer_src)?;
        self.lan.handle_outbound_from_member(
            meta,
            packet,
            &self.leases[&offer_id].pin,
            &self.inventory.local_ips,
        )
    }

    fn authorize(
        &mut self,
        offer_id: Hash,
        peer: VerifyingKey,
        target: LanTarget,
        via6_peer_src: Option<Ipv6Addr>,
    ) -> io::Result<SnatFlowMeta> {
        if !self.permits_target(offer_id, target) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let lease = self.leases.get_mut(&offer_id).unwrap();
        let generation = lease.sessions.entry(peer).or_insert_with(|| {
            self.next_generation += 1;
            self.next_generation
        });
        Ok(SnatFlowMeta {
            peer,
            route_id: lease.approval.route_id.clone(),
            site_id: lease.approval.site_id,
            via6_peer_src,
            dst_ipv4: target.0,
            proto: target.1,
            dst_port: target.2,
            offer_id,
            session_generation: *generation,
        })
    }

    /// The caller holds VN state throughout authorization and queue admission.
    /// A replacement socket for the same tuple cannot inherit a pending reply.
    pub(super) fn reply_generation(&self, reply: &LanReplyPacket) -> Option<u64> {
        let meta = &reply.meta;
        let generation = *self.leases.get(&meta.offer_id)?.sessions.get(&meta.peer)?;
        if !self.permits_target(meta.offer_id, (meta.dst_ipv4, meta.proto, meta.dst_port))
            || (meta.proto == super::VnProto::Tcp && reply.live_generation() != Some(generation))
        {
            return None;
        }
        Some(generation)
    }

    #[cfg(target_os = "android")]
    pub(super) fn failure(&self) -> Option<String> {
        self.inventory
            .unavailable
            .first()
            .map(|(_, reason)| reason.clone())
            .or_else(|| self.failure.clone())
    }

    #[cfg(target_os = "android")]
    pub(super) fn confirmation(
        &self,
        prefix: Ipv4Cidr,
        pool: VirtualNetworkPool,
    ) -> Result<LanInterfaceBinding, ClientError> {
        let pin = LanInterfaceBinding::for_advertised_subnet(prefix, &self.inventory.interfaces)?;
        if pin.subnet.overlaps(&pool.ipv4) || !self.inventory.permits_prefix(prefix) {
            return Err(VirtualNetworkError::NotPhysicalLan.into());
        }
        if !super::tun::android::current_binding(&pin, None) {
            return Err(
                VirtualNetworkError::Conflict("Wi-Fi 或 VPN 已变更，请刷新后重新确认").into(),
            );
        }
        Ok(pin)
    }

    pub(super) fn advertisable_prefixes(&self, pool: VirtualNetworkPool) -> BTreeSet<String> {
        self.inventory
            .interfaces
            .iter()
            .filter_map(|entry| {
                let prefix = entry.physical.cidr;
                #[cfg(target_os = "android")]
                if self
                    .inventory
                    .unavailable
                    .iter()
                    .any(|(pin, _)| pin.matches(entry))
                    || !super::tun::android::current_binding(
                        &LanInterfaceBinding::from(entry),
                        None,
                    )
                {
                    return None;
                }
                if entry.android.is_some()
                    && (prefix.overlaps(&pool.ipv4)
                        || !self.inventory.permits_prefix(prefix)
                        || LanInterfaceBinding::for_advertised_subnet(
                            prefix,
                            &self.inventory.interfaces,
                        )
                        .is_err())
                {
                    return None;
                }
                Some(prefix.to_string())
            })
            .collect()
    }

    pub(super) fn describe_local_subnet(&self, cidr_text: &str) -> String {
        fn push_name(names: &mut Vec<String>, name: &str) {
            let trimmed = name.trim();
            if !trimmed.is_empty() && !names.iter().any(|existing| existing == trimmed) {
                names.push(trimmed.to_owned());
            }
        }

        let parsed = cidr_text.parse::<Ipv4Cidr>().ok();
        let mut names = Vec::new();
        for entry in &self.inventory.interfaces {
            if entry.physical.cidr.to_string() == cidr_text {
                push_name(&mut names, &entry.physical.interface_name);
            }
        }
        if names.is_empty()
            && let Some(parsed) = parsed
        {
            for entry in &self.inventory.interfaces {
                if entry.physical.cidr.overlaps(&parsed) {
                    push_name(&mut names, &entry.physical.interface_name);
                }
            }
        }
        if names.is_empty() {
            cidr_text.to_owned()
        } else {
            format!("{} · {cidr_text}", names.join("/"))
        }
    }

    pub(super) fn clock(&self) -> &FlowClock {
        &self.lan.clock
    }

    pub(super) fn active_flow_count(&self) -> usize {
        self.lan.active_flow_count()
    }
}

impl ExitInventory {
    // A LAN normally contains its source IP. A host-only offer for that
    // address, however, can never have a valid target.
    fn permits_prefix(&self, prefix: Ipv4Cidr) -> bool {
        prefix.prefix_len() != 32 || !self.local_ips.contains(&IpAddr::V4(prefix.addr()))
    }

    fn covers(&self, prefix: Ipv4Cidr, pin: &LanInterfaceBinding) -> bool {
        pin.interface_index != 0
            && prefix.is_subnet_of(&pin.subnet)
            && self.local_ips.contains(&IpAddr::V4(pin.local_ip))
            && self.permits_prefix(prefix)
            && self.interfaces.iter().any(|entry| pin.matches(entry))
            && (pin.android.is_none()
                || LanInterfaceBinding::for_advertised_subnet(prefix, &self.interfaces)
                    .is_ok_and(|selected| selected == *pin))
    }
}

impl LanInterfaceBinding {
    fn for_advertised_subnet(
        prefix: Ipv4Cidr,
        physical: &[ExitCandidate],
    ) -> Result<Self, ClientError> {
        let mut physical: Vec<_> = physical
            .iter()
            .filter(|candidate| {
                let entry = &candidate.physical;
                entry.interface_index != 0 && prefix.is_subnet_of(&entry.cidr)
            })
            .collect();
        physical.sort_by_key(|candidate| {
            let entry = &candidate.physical;
            (
                Reverse(entry.on_link),
                Reverse(entry.cidr.prefix_len()),
                entry.metric,
                entry.local_ip,
            )
        });
        let mut physical = physical.into_iter();
        let best = physical.next().ok_or(VirtualNetworkError::NotPhysicalLan)?;
        let entry = &best.physical;

        if physical
            .take_while(|other| {
                other.physical.cidr == entry.cidr
                    && other.physical.on_link == entry.on_link
                    && other.physical.metric == entry.metric
            })
            .any(|other| {
                other.physical.interface_index != entry.interface_index
                    || other.android != best.android
            })
        {
            return Err(VirtualNetworkError::Conflict(
                "multiple physical interfaces cover the advertised subnet",
            )
            .into());
        }
        Ok(Self::from(best))
    }

    pub(super) fn matches(&self, candidate: &ExitCandidate) -> bool {
        let entry = &candidate.physical;
        self.android == candidate.android
            && self.local_ip == entry.local_ip
            && self.interface_name == entry.interface_name
            && self.interface_index == entry.interface_index
            && self.subnet == entry.cidr
    }
}

impl From<&ExitCandidate> for LanInterfaceBinding {
    fn from(candidate: &ExitCandidate) -> Self {
        let entry = &candidate.physical;
        Self {
            local_ip: entry.local_ip,
            android: candidate.android,
            interface_name: entry.interface_name.clone(),
            interface_index: entry.interface_index,
            subnet: entry.cidr,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tun::{AndroidExitBinding, PhysicalSubnetInfo};
    use super::*;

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
    fn retry_delay_saturates_and_resets_on_a_new_revision() {
        let mut exit = SubnetExit::new(pool(), mpsc::channel(1).0);
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            assert_eq!(exit.next_retry_delay(), Duration::from_secs(seconds));
        }
        exit.reset_retry_delay();
        assert_eq!(exit.next_retry_delay(), Duration::from_secs(1));
    }

    #[test]
    fn ambiguous_wifi_handles_on_the_same_interface_are_not_a_site() {
        let candidate = |network_handle| ExitCandidate {
            physical: lan(),
            android: Some(AndroidExitBinding {
                network_handle,
                network_generation: 1,
            }),
        };
        assert!(
            LanInterfaceBinding::for_advertised_subnet(lan().cidr, &[candidate(1), candidate(2)])
                .is_err()
        );
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn only_a_current_approved_lease_can_forward_or_return_a_packet() {
        use super::super::{
            VnProto,
            lan_forward::{ipv4_packet, udp_segment},
        };
        use tokio::{net::UdpSocket, time::timeout};

        let (tx, mut replies) = mpsc::channel(4);
        let mut exit = SubnetExit::new(pool(), tx);
        let interfaces = Arc::new(std::sync::Mutex::new(vec![lan().into()]));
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
        let view = ValidatedPacket::parse(&packet, 1280).unwrap();
        let vip = Ipv4Addr::new(100, 64, 0, 5);
        let wrong = (dst, VnProto::Udp, Some(1));
        assert!(exit.forward_validated(id, peer, wrong, vip, &view).is_err());
        assert_eq!(exit.active_flow_count(), 0);
        let round_trip = async |exit: &mut SubnetExit, rx: &mut mpsc::Receiver<LanReplyPacket>| {
            send(exit).unwrap();
            timeout(Duration::from_secs(3), async {
                let mut buf = [0; 32];
                let (size, from) = socket.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..size], b"request");
                socket.send_to(b"response", from).await.unwrap();
                let reply = rx.recv().await.unwrap();
                assert!(reply.inner_ip_packet.ends_with(b"response"));
                reply
            })
            .await
            .unwrap()
        };
        let accepts = |exit: &SubnetExit, reply: &LanReplyPacket| {
            exit.reply_generation(reply) == Some(reply.meta.session_generation)
        };
        let old = round_trip(&mut exit, &mut replies).await;
        let peer6 = "fd12:3456:789a:1::5".parse().unwrap();
        let alias =
            miocube_core::virtual_network::ip_pool::encode_via6(&pool(), approved().site_id, dst);
        let udp = udp_segment((12345, port), b"request");
        let raw = miocube_core::virtual_network::packet::build_transport_reply(
            IpAddr::V6(peer6),
            IpAddr::V6(alias),
            VnProto::Udp,
            &udp[..8],
            &udp[8..],
        )
        .unwrap();
        let view = ValidatedPacket::parse(&raw, 1280).unwrap();
        exit.forward_validated(id, peer, target, vip, &view)
            .unwrap();
        let mut buf = [0; 32];
        let (size, from) = timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..size], b"request");
        socket.send_to(b"response", from).await.unwrap();
        let reply = timeout(Duration::from_secs(3), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let view = ValidatedPacket::parse(&reply.inner_ip_packet, 1280).unwrap();
        assert_eq!(view.parsed().src, IpAddr::V6(alias));
        assert_eq!(view.parsed().dst, IpAddr::V6(peer6));
        assert_eq!(&view.transport()[8..], b"response");
        assert!(accepts(&exit, &old));
        interfaces.lock().unwrap()[0].physical.interface_name = "renamed".into();
        reconcile(&mut exit, &offers);
        assert!(send(&mut exit).is_err());
        assert!(!accepts(&exit, &old));

        *interfaces.lock().unwrap() = vec![lan().into()];
        reconcile(&mut exit, &offers);
        let live = round_trip(&mut exit, &mut replies).await;
        exit.revoke(RevocationScope::Offer(id, old_generation));
        assert!(accepts(&exit, &live));
        assert!(!accepts(&exit, &old));
        let current = round_trip(&mut exit, &mut replies).await;
        assert!(accepts(&exit, &current));
        let pin = &pins[&id.to_hex()];
        assert!(!exit.binding_failed(pin, &old.meta).requires_revocation());
        assert!(exit.ready(id));
        assert!(
            exit.binding_failed(pin, &current.meta)
                .requires_revocation()
        );
        assert!(!exit.ready(id));
        assert_eq!(exit.active_flow_count(), 0);
        assert!(!accepts(&exit, &current));
        reconcile(&mut exit, &offers);
        let restored = round_trip(&mut exit, &mut replies).await;
        assert!(accepts(&exit, &restored));
        assert!(!accepts(&exit, &current));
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
        assert!(!accepts(&exit, &live));
        assert!(!accepts(&exit, &restored));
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

        let binding = LanInterfaceBinding::for_advertised_subnet(
            cidr,
            &[gateway.into(), wifi.clone().into()],
        )
        .unwrap();
        assert!(binding.matches(&wifi.into()));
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
            LanInterfaceBinding::for_advertised_subnet(cidr, &[ethernet.into(), wifi.into()])
                .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<VirtualNetworkError>(),
            Some(VirtualNetworkError::Conflict(
                "multiple physical interfaces cover the advertised subnet"
            ))
        ));
    }
}

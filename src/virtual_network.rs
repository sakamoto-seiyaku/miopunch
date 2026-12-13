mod arbiter;
mod grants;
mod host_inventory;
pub mod lan_forward;
mod subnet_exit;
pub mod tun;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::pin,
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::{EndpointAddr, EndpointId, endpoint::MemberConnection};
use miocube_core::virtual_network::{
    acl_conntrack::{
        CapacityPolicy, ConntrackTable, FlowDecision, FlowDirection, FlowTuple, L3Flow,
        MAX_CONNTRACK_FLOWS, OutboundDecision, TcpRecovery, VirtualIpSelector, VnPolicySnapshot,
        VnRuleEffect,
    },
    fragment::{
        MAX_INNER_PACKET_BYTES, ReassemblyTable, SINGLE_HEADER, VnFlowBinding, binding_handle,
        datagram_charge, encode_datagrams, frame_single_in_place,
    },
    ip_pool::{
        Ipv4Cidr, Ipv6Cidr, PeerVirtualIpAssignment, VirtualNetworkPool, decode_via6,
        derive_raw_vips, derive_site_id, encode_via6, resolve_network_vips, suggest_conflict_claim,
    },
    packet::{
        PacketDropReason, ParsedPacket, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, VN_MTU,
        ValidatedPacket, VnProto, build_icmp_packet_too_big, decrement_ttl_or_hop_limit,
        parse_unicast_l3_packet, translate_via6_to_ipv4,
    },
    route_table::{
        DestinationIndex, LocalRouteAcceptance as RoutingAcceptance, LogicalSubnetRoute,
        PhysicalPrefixes, ProviderBinding, RouteMode, RouteStatus, SubnetOfferRecord,
        SubnetRoutingTable,
    },
};
use miocube_types::host_ipc::{LocalApiErrorCode, LocalApiOfferSelector, LocalApiPeerSelector};
use miocube_types::{DigestId, VerifyingKeyId, virtual_network::*};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    address_scope::{
        VirtualNetworkExclusionGuard, VirtualNetworkExclusionSpec,
        register_virtual_network_exclusion,
    },
    admission_gate::AdmissionGate,
    management_auth::NetworkAnchor,
    native_client::ClientError,
    native_member_services::datagram_scheduler::DatagramScheduler,
    native_network::NativeNetwork,
    native_services::{LocalPolicyEdit, NativeServices, PolicyCommits},
    resources::ResourceEndpoint,
    service_policy::{ServiceAccess, ServiceAction, valid_route_id, validate_subnet_offer_fields},
};
use arbiter::VnSendTag;
use grants::{BindingChange, FlowGrant, RevocationScope, VnBinding};
use lan_forward::{LanInterfaceBinding, LanReplyPacket, SnatFlowMeta};
use subnet_exit::{ApprovedExit, RevocationScope as ExitRevocation, SubnetExit};
use tun::{
    TunAddressConfig, TunConfig, TunDesired, TunDriver, TunIdentity, TunRoute, TunRouteIntent,
};

#[cfg(target_os = "android")]
impl crate::native_client::NativeClient {
    /// Publication makes the live membership check available to VpnService.
    /// Only the committed host may start restoration of a saved preference.
    pub fn android_vpn_host_ready(&self) {
        let runtime = self.runtime();
        let vpn = &runtime.virtual_network;
        let mut state = vpn.state.lock().unwrap();
        if state.host_published {
            return;
        }
        state.host_published = true;
        if vpn.network_enabled(&state) && !state.ready {
            state.last_error = None;
            state.advance_config();
            vpn.reconcile_wake.notify_one();
        }
    }

    pub fn android_exit_failure(&self) -> Option<String> {
        self.runtime()
            .virtual_network
            .state
            .lock()
            .unwrap()
            .exits
            .failure()
    }

    pub fn android_vpn_member(&self) -> bool {
        let runtime = self.runtime();
        let vpn = &runtime.virtual_network;
        vpn.require_member(&vpn.state.lock().unwrap()).is_ok()
    }
}

#[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
impl crate::native_client::NativeClient {
    /// Reconstruct the authorization requirement after a process restart,
    /// even if there are no VIPs yet and no attempt to establish a descriptor.
    pub fn android_restore_vpn_authorization_required(&self) {
        let runtime = self.runtime();
        let mut state = runtime.virtual_network.state.lock().unwrap();
        if state.settings.enabled {
            state.set_vpn_revoked(true);
        }
    }
}

#[cfg(any(test, feature = "miocube-test-hooks"))]
impl crate::native_client::NativeClient {
    /// Advance only L3 flow ages; the live member session keeps its real clock.
    pub fn advance_test_l3_time(&self, by: Duration) {
        let runtime = self.runtime();
        let state = runtime.virtual_network.state.lock().unwrap();
        assert!(state.running.as_ref().is_some_and(|tun| tun.injected));
        state.exits.clock().advance(by);
    }
}

const INBOUND_CAPACITY: usize = 256;
const DIAL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct LocalSettings {
    enabled: bool,
    accepted_routes: BTreeMap<String, LocalRouteAcceptance>,
    offer_interfaces: BTreeMap<String, LanInterfaceBinding>,
}

impl LocalSettings {
    // Network handles and generations belong only to this process. Do not
    // put even an unqualified Android pin in the durable policy image.
    fn durable(&self) -> Self {
        let mut settings = self.clone();
        settings
            .offer_interfaces
            .retain(|_, pin| pin.android.is_none());
        settings
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
struct LocalRouteAcceptance {
    mode: SubnetAcceptMode,
    preferred_provider: Option<VerifyingKey>,
    #[serde(default)]
    accepted_prefix: Option<Ipv4Cidr>,
    #[serde(default)]
    accepted_site_id: Option<u32>,
}

impl LocalRouteAcceptance {
    fn routing_choice(&self) -> RoutingAcceptance {
        RoutingAcceptance {
            enabled: true,
            via6: self.mode == SubnetAcceptMode::Via6,
            accepted_prefix: self.accepted_prefix,
            accepted_site_id: self.accepted_site_id,
        }
    }
}

const VN_CONTROL_LEASE: Duration = Duration::from_secs(8);

// Receiver-issued handles, scoped to one authenticated member connection.
// ready_offers is a subset: a consumer also grants handles for LAN replies.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct VnControlSnapshot {
    sequence: u64,
    l1_handle: Option<u64>,
    bindings: BTreeMap<u64, VnFlowBinding>,
    ready_offers: BTreeSet<Hash>,
    // Confirm the consumer's current return path before it selects a provider.
    #[serde(default)]
    confirmed_return_handles: BTreeSet<u64>,
}

impl VnControlSnapshot {
    pub(crate) fn advertises_handles(&self) -> bool {
        self.l1_handle.is_some() || !self.bindings.is_empty()
    }
}

// A blocked TUN write holds a clone of this grant's lifetime. Evicting
// just this handle wakes that write without cancelling sibling traffic.
struct ReceiveGrant<T> {
    value: T,
    lifetime: CancellationToken,
}

impl<T> ReceiveGrant<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            lifetime: CancellationToken::new(),
        }
    }
}

impl<T> Drop for ReceiveGrant<T> {
    fn drop(&mut self) {
        self.lifetime.cancel();
    }
}

struct PeerDatagramSession {
    changed: tokio::sync::watch::Sender<()>,
    cached: Option<(u64, Arc<VnControlSnapshot>)>,
    local_by_offer: BTreeMap<Hash, u64>,
    local_l1: Option<ReceiveGrant<u64>>,
    remote_l1: Option<u64>,
    local_handles: BTreeMap<u64, ReceiveGrant<VnFlowBinding>>,
    next_handle: u64,
    snapshot_sequence: u64,
    remote_sequence: u64,
    remote_handles: BTreeMap<Hash, (u64, VnFlowBinding)>,
    ready_offers: BTreeSet<Hash>,
    valid_until: Instant,
    connection_stable_id: usize,
    scheduler: DatagramScheduler,
    peer_verifying_key: VerifyingKey,
    connection: MemberConnection,
}

// Only immutable handles cross the shared reader. Replacing a view is a
// pointer swap; cancellation of a grant fences even an already cloned view.
#[derive(Clone)]
struct Admission {
    stable: usize,
    epoch: u64,
    until: Instant,
    handles: Arc<BTreeMap<u64, CancellationToken>>,
}

struct TunWrite {
    driver: Arc<dyn TunDriver>,
    sender: InboundFrame,
    addresses: (IpAddr, IpAddr),
    packet: Bytes,
}

struct InboundFrame {
    handle: u64,
    peer: EndpointId,
    stable_id: usize,
    epoch: u64,
    generation: CancellationToken,
    bytes: Bytes,
}

struct Control {
    policy: Weak<PolicyCommits>,
    resources: Weak<ResourceEndpoint>,
}

struct Policy {
    access: Arc<ServiceAccess>,
    members: BTreeSet<VerifyingKey>,
    local_endpoint: Option<EndpointId>,
    index: DestinationIndex,
    active: bool,
    guest: bool,
    assignments: BTreeMap<VerifyingKey, PeerVirtualIpAssignment>,
    offers: Vec<SubnetOfferRecord>,
    route_names: BTreeMap<Hash, Arc<str>>,
    pool: VirtualNetworkPool,
    names: crate::device_name::DeviceNames,
    can_edit_pool: bool,
    can_manage_remote: bool,
    acl: VnPolicySnapshot,
}

type SubnetAclKey = (VerifyingKey, VerifyingKey, String);
type LanTarget = (Ipv4Addr, VnProto, Option<u16>);
type HostOffers = BTreeMap<Hash, ApprovedExit>;
type InstalledBindings = BTreeMap<Hash, (VerifyingKey, String, u32, Ipv4Cidr, RouteMode)>;

fn changed_keys<K: Ord + Clone, V: PartialEq>(
    old: &BTreeMap<K, V>,
    new: &BTreeMap<K, V>,
) -> BTreeSet<K> {
    old.keys()
        .chain(new.keys())
        .filter(|key| old.get(*key) != new.get(*key))
        .cloned()
        .collect()
}

// A newly installed binding needs a control advertisement, not a revocation.
fn retired_offers<V: PartialEq>(
    old: &BTreeMap<Hash, V>,
    new: &BTreeMap<Hash, V>,
) -> BTreeSet<Hash> {
    old.iter()
        .filter_map(|(id, binding)| (new.get(id) != Some(binding)).then_some(*id))
        .collect()
}

fn consumer_bindings(state: &State) -> InstalledBindings {
    let local = state.policy.access.local;
    state
        .table
        .routes()
        .filter(|route| route.is_install_candidate())
        .flat_map(|route| {
            route
                .providers
                .iter()
                .filter(move |p| p.provider != local)
                .map(|provider| {
                    (
                        provider.offer_id,
                        (
                            provider.provider,
                            route.route_id.clone(),
                            route.site_id,
                            route.prefix,
                            route.mode,
                        ),
                    )
                })
        })
        .collect()
}

impl Policy {
    fn new(node: &NativeNetwork, access: Arc<ServiceAccess>, guest: bool) -> Self {
        let active = !guest && !node.membership_ended() && access.member(access.local);
        let can_manage_remote = active && require_route_admin(&access).is_ok();
        let can_edit_pool = can_manage_remote && node.saved_genesis_credential().is_ok();
        let members: Vec<_> = access
            .auth
            .nodes()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let assignments = access.ledger.virtual_ip_assignments(&members);
        let offers = access.ledger.subnet_offers();
        Self {
            active,
            guest,
            members: members.into_iter().collect(),
            local_endpoint: endpoint_id(access.local),
            index: DestinationIndex::new(&assignments, &offers),
            assignments,
            route_names: offers
                .iter()
                .filter_map(|offer| {
                    let approval = offer.approval.as_ref()?;
                    Some((offer.offer_id, Arc::from(approval.route_id.as_str())))
                })
                .collect(),
            offers,
            pool: access.ledger.virtual_network_pool(),
            access: access.clone(),
            names: node.device_naming.names.clone(),
            can_edit_pool,
            can_manage_remote,
            acl: access.ledger.virtual_network_acl(access.local),
        }
    }

    fn member(&self, peer: VerifyingKey) -> bool {
        self.active && self.members.contains(&peer)
    }

    fn offer(&self, id: Hash) -> Option<&SubnetOfferRecord> {
        self.offers.get(self.index.offer_position(id)?)
    }

    fn vip(&self, peer: VerifyingKey) -> Option<&PeerVirtualIpAssignment> {
        self.assignments
            .get(&peer)
            .filter(|vip| vip.ipv4.is_some() || vip.ipv6.is_some())
    }

    fn local_addresses(&self) -> TunAddressConfig {
        self.vip(self.access.local)
            .map_or_else(TunAddressConfig::default, |vip| TunAddressConfig {
                ipv4: vip.ipv4,
                ipv6: vip.ipv6,
            })
    }

    fn subnet_target(&self, ip: IpAddr, proto: VnProto, port: Option<u16>) -> Option<LanTarget> {
        let dst = match ip {
            IpAddr::V4(ip) => ip,
            IpAddr::V6(ip) => decode_via6(&self.pool, ip)?.1,
        };
        Some((dst, proto, port))
    }

    fn host_offers(&self) -> HostOffers {
        self.offers
            .iter()
            .filter_map(|offer| {
                let approval = offer.approval.as_ref()?;
                (offer.provider == self.access.local && !offer.withdrawn && !offer.conflicted).then(
                    || {
                        (
                            offer.offer_id,
                            ApprovedExit {
                                route_id: approval.route_id.clone(),
                                site_id: approval.site_id,
                                prefix: offer.prefix,
                            },
                        )
                    },
                )
            })
            .collect()
    }

    fn provider_offer(&self, id: Hash, dst: IpAddr) -> Option<(&SubnetOfferRecord, Ipv4Addr)> {
        let (site, ip) = match dst {
            IpAddr::V4(ip) => (None, ip),
            IpAddr::V6(ip) => {
                let (site, dst) = decode_via6(&self.pool, ip)?;
                (Some(site), dst)
            }
        };
        let offer = self.offer(id)?;
        let approval = offer.approval.as_ref()?;
        if offer.provider != self.access.local
            || offer.withdrawn
            || offer.conflicted
            || site.is_some_and(|s| s != approval.site_id)
            || self
                .local_addresses()
                .ipv4
                .is_some_and(|vip| offer.prefix.contains_ip(vip))
            || !offer.prefix.contains_unicast_host(ip)
        {
            return None;
        }
        Some((offer, ip))
    }
}

struct RunningTun {
    driver: Arc<dyn TunDriver>,
    applied: tun::TunApplied,
    cancel: CancellationToken,
    reader: Option<JoinHandle<()>>,
    pool: VirtualNetworkPool,
    addresses: Option<TunAddressConfig>,
    routes: Vec<TunRouteIntent>,
    hosts: BTreeSet<IpAddr>,
    subnets: BTreeSet<TunRoute>,
    exclusion: VirtualNetworkExclusionGuard,
    installing: Option<VirtualNetworkExclusionGuard>,
    injected: bool,
}

impl RunningTun {
    async fn close(&mut self) -> io::Result<()> {
        self.cancel.cancel();
        let result = self.driver.close().await;
        if let Some(reader) = self.reader.take() {
            let _ = reader.await;
        }
        result
    }
}

// Offer identity also binds the approved route and site. Neither a handle
// rotation nor a new session may consume a control receipt from its predecessor.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RecoveryGrant {
    peer: VerifyingKey,
    offer: Hash,
    site: u32,
    stable: usize,
    epoch: u64,
    local: u64,
    remote: u64,
    remote_epoch: u64,
}

struct FirstSend {
    until: Instant,
    offer: Option<Hash>,
    packet: Vec<u8>,
}

struct BoundFlow {
    topology: u64,
    binding: ProviderBinding,
    conntrack: L3Flow,
    retired: bool,
}

struct State {
    settings: LocalSettings,
    service_mode: bool,
    requires_service: bool,
    #[cfg(feature = "miocube-test-hooks")]
    hold_confirmations: bool,
    policy: Policy,
    table: SubnetRoutingTable,
    exits: SubnetExit,
    physical_prefixes: PhysicalPrefixes,
    #[cfg(target_os = "android")]
    host_published: bool,
    last_sample: Option<host_inventory::Probe>,
    support: Option<(bool, Instant, tun::PlatformTunSupport)>,
    support_pending: bool,
    inventory_retry: Option<CancellationToken>,
    inventory_delay: Duration,
    close_delay: Duration,
    close_retry: Option<CancellationToken>,
    exit_retry: Option<CancellationToken>,
    inventory: host_inventory::Inventory,
    guarantees_physical_precedence: bool,
    running: Option<RunningTun>,
    ready: bool,
    last_error: Option<String>,
    config_revision: u64,
    epoch_cancel: CancellationToken,
    l1: ConntrackTable,
    flow_bindings: BTreeMap<FlowTuple, BoundFlow>,
    flow_deadlines: BTreeSet<(Instant, FlowTuple)>,
    recovery: TcpRecovery<RecoveryGrant>,
    lease_deadlines: BTreeSet<(Instant, EndpointId)>,
    first_sends: BTreeMap<EndpointId, FirstSend>,
    armed: Option<Instant>,
    reassembly: ReassemblyTable,
    dials: BTreeMap<EndpointId, (Instant, bool)>,
    #[cfg(any(test, feature = "miocube-test-hooks"))]
    test_tun: Option<Arc<dyn TunDriver>>,
    #[cfg(all(feature = "miocube-test-hooks", not(target_os = "android")))]
    test_vpn_revoked: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum L1Send {
    Denied,
    QueueRefused,
    Queued,
}

// Consent outlives the driver. On other platforms each simulated host owns its own.
#[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
impl State {
    fn vpn_revoked(&self) -> bool {
        #[cfg(target_os = "android")]
        return tun::android::reauthorization_required();
        #[cfg(not(target_os = "android"))]
        self.test_vpn_revoked
    }

    fn set_vpn_revoked(&mut self, revoked: bool) {
        #[cfg(target_os = "android")]
        tun::android::set_revoked(revoked);
        #[cfg(not(target_os = "android"))]
        {
            self.test_vpn_revoked = revoked;
        }
    }
}

impl State {
    fn reset_probe_retries(&mut self) {
        for timer in [self.inventory_retry.take(), self.exit_retry.take()]
            .into_iter()
            .flatten()
        {
            timer.cancel();
        }
        self.inventory_delay = Duration::from_millis(200);
        self.exits.reset_retry_delay();
    }

    fn l3_now(&self) -> Instant {
        self.exits.clock().now().into_std()
    }

    fn local_addresses(&self) -> TunAddressConfig {
        let mut a = self.policy.local_addresses();
        a.ipv4 = a.ipv4.filter(|ip| !self.table.overlaps_vip((*ip).into()));
        a.ipv6 = a.ipv6.filter(|ip| !self.table.overlaps_vip((*ip).into()));
        a
    }

    fn send_l1(
        &mut self,
        peer: VerifyingKey,
        packet: &ParsedPacket,
        now: Instant,
        enqueue: impl FnOnce((FlowDirection, FlowTuple)) -> bool,
    ) -> L1Send {
        let pending = self.l1.preflight_outbound(peer, packet, now);
        let Some(id) = pending.flow_id() else {
            return L1Send::Denied;
        };
        if pending.decision() == OutboundDecision::InitiateFlow
            && !self.policy.acl.allows_l1(
                FlowDirection::OutboundInitiated,
                peer,
                packet.proto,
                packet.dst_port,
            )
        {
            return L1Send::Denied;
        }
        if !enqueue(id) {
            return L1Send::QueueRefused;
        }
        self.l1.commit_outbound(pending);
        L1Send::Queued
    }

    fn rebuild_routes(&mut self, ready_offers: &BTreeSet<Hash>) {
        let choices = self
            .settings
            .accepted_routes
            .iter()
            .map(|(id, choice)| (id.clone(), choice.routing_choice()))
            .collect();
        self.table = SubnetRoutingTable::from_ledger(
            &self.policy.access.ledger,
            &choices,
            &self.physical_prefixes,
            ready_offers,
            &self.policy.pool,
            self.guarantees_physical_precedence,
        );
    }

    // Route removal takes effect in the policy table immediately. Keeping
    // already-installed routes usable does not depend on the OS removing it.
    fn keep_installed_paths_ready(&mut self) {
        self.ready &= self.running.as_ref().is_some_and(|tun| {
            tun.addresses.as_ref() == Some(&self.local_addresses())
                && tun.pool == self.policy.pool
                && !tun.cancel.is_cancelled()
                && tun.driver.is_active()
        });
    }

    fn installed_host(&self, ip: IpAddr) -> bool {
        self.ready
            && !self.table.overlaps_vip(ip)
            && self
                .running
                .as_ref()
                .is_some_and(|tun| tun.hosts.contains(&ip))
    }

    fn installed_subnet(&self, route: &LogicalSubnetRoute) -> bool {
        self.ready
            && route.is_install_candidate()
            && self.running.as_ref().is_some_and(|tun| match route.mode {
                RouteMode::BareIpv4 => tun.subnets.contains(&TunRoute::V4(route.prefix)),
                RouteMode::Via6 => route
                    .via6_prefix
                    .is_some_and(|net| tun.subnets.contains(&TunRoute::V6(net))),
            })
    }

    fn clear_consumer(&mut self) {
        self.first_sends.clear();
        self.dials.clear();
        self.flow_deadlines.clear();
        self.flow_bindings.clear();
        self.recovery = TcpRecovery::default();
        self.l1.clear();
    }

    fn remove_flow(&mut self, key: FlowTuple) {
        if let Some(flow) = self.flow_bindings.remove(&key) {
            self.flow_deadlines
                .remove(&(flow.conntrack.deadline(), key));
        }
    }

    fn expire_flows(&mut self, now: Instant) {
        while let Some(&(deadline, key)) = self.flow_deadlines.first() {
            if deadline > now {
                break;
            }
            self.remove_flow(key);
        }
        self.recovery.purge_expired(now);
    }

    fn update_flow(&mut self, key: FlowTuple, next: L3Flow) {
        let flow = self.flow_bindings.get_mut(&key).unwrap();
        if flow.conntrack.deadline() != next.deadline() {
            self.flow_deadlines
                .remove(&(flow.conntrack.deadline(), key));
            self.flow_deadlines.insert((next.deadline(), key));
        }
        flow.conntrack = next;
    }

    fn next_deadline(&self) -> Option<Instant> {
        [
            self.l1.next_deadline(),
            self.reassembly.next_deadline(),
            self.flow_deadlines.first().map(|d| d.0),
            self.recovery.next_deadline(),
            self.lease_deadlines.first().map(|d| d.0),
            self.first_sends.values().map(|pending| pending.until).min(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn clear_flows(&mut self) {
        self.clear_consumer();
        self.exits.revoke(ExitRevocation::All);
        self.reassembly = ReassemblyTable::default();
    }

    fn stop_data_plane(&mut self) {
        self.ready = false;
        self.clear_flows();
        self.physical_prefixes = PhysicalPrefixes::default();
        self.inventory.clear_driver();
        self.guarantees_physical_precedence = cfg!(target_os = "linux");
        self.dials.clear();
        if let Some(tun) = &self.running {
            tun.cancel.cancel();
        }
    }

    fn matches_host_offer(&self, meta: &SnatFlowMeta) -> bool {
        let target = if meta.via6_peer_src.is_some() {
            encode_via6(&self.policy.pool, meta.site_id, meta.dst_ipv4).into()
        } else {
            meta.dst_ipv4.into()
        };
        self.policy
            .provider_offer(meta.offer_id, target)
            .is_some_and(|(offer, _)| offer.offer_id == meta.offer_id)
    }
}

/// Native virtual IP and subnet routing on the ordinary member connection.
pub struct NativeVirtualNetwork {
    anchor: NetworkAnchor,
    gate: AdmissionGate,
    control: OnceLock<Control>,
    state: Arc<Mutex<State>>,
    peers: RwLock<BTreeMap<EndpointId, PeerDatagramSession>>,
    admissions: RwLock<BTreeMap<EndpointId, Arc<Admission>>>,
    control_revision: AtomicU64,
    stale_frames: AtomicU64,
    policy_drops: AtomicU64,
    tun_queue_full: AtomicU64,
    driver_full: AtomicU64,
    policy_epoch: AtomicU64,
    message_id: AtomicU32,
    spoofed_packets: AtomicU64,
    inbound_congestion_drops: AtomicU64,
    exit_probe_lock: AsyncMutex<()>,
    reconcile_lock: AsyncMutex<()>,
    reconcile_wake: Arc<Notify>,
    expiry_wake: Notify,
    registered: tokio::sync::watch::Sender<()>,
    control_changed: tokio::sync::watch::Sender<()>,
    signed_edit_wake: Notify,
    inbound_tx: mpsc::Sender<InboundFrame>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

pub(crate) struct VirtualNetworkOwner(pub Arc<NativeVirtualNetwork>);

impl Drop for VirtualNetworkOwner {
    fn drop(&mut self) {
        self.0.stop_now();
    }
}

/// The signed edit is durable and published; only local TUN setup failed.
#[derive(Debug, thiserror::Error)]
#[error("virtual network policy {revision} saved; local TUN setup failed: {source}")]
pub struct CommittedPolicyApplyError {
    pub revision: Hash,
    #[source]
    source: ClientError,
}

pub use crate::native_services::ApplyPending;

#[derive(Debug, thiserror::Error)]
pub(crate) enum VirtualNetworkError {
    #[error("guest devices cannot use virtual networking")]
    Guest,
    #[error("virtual networking requires active membership")]
    MembershipRequired,
    #[error("changing the virtual-network pool requires verified genesis custody")]
    GenesisCustodyRequired,
    #[error("this operation requires network manage permission")]
    NetworkManageRequired,
    #[error("only the offer's provider or a network administrator can withdraw it")]
    NotOfferProvider,
    #[error("{0}")]
    NotFound(&'static str),
    #[error("multiple subnet offers match; use the offer ID")]
    AmbiguousOffer,
    #[error("the requested subnet is not covered by an advertisable local physical LAN")]
    NotPhysicalLan,
    #[error("{0}")]
    Conflict(&'static str),
}

pub(crate) enum SubnetOfferTarget<'a> {
    Id(DigestId),
    Route { id: &'a str, provider: VerifyingKey },
}

pub(crate) enum VirtualNetworkRuleTarget<'a> {
    VirtualIp,
    Subnet {
        route_id: &'a str,
        sub_prefix: Option<&'a str>,
    },
}

impl NativeVirtualNetwork {
    pub(crate) fn open(
        node: &NativeNetwork,
        access: &ServiceAccess,
        guest: bool,
        service_mode: bool,
    ) -> Result<Arc<Self>, ClientError> {
        let settings = NativeServices::virtual_network_settings(&node.directory)?;
        Self::open_with_settings(
            node,
            Arc::new(access.clone()),
            guest,
            service_mode,
            settings,
        )
    }

    pub(crate) fn open_with_settings(
        node: &NativeNetwork,
        access: Arc<ServiceAccess>,
        guest: bool,
        service_mode: bool,
        settings: LocalSettings,
    ) -> Result<Arc<Self>, ClientError> {
        let policy = Policy::new(node, access.clone(), guest);
        let choices = settings
            .accepted_routes
            .iter()
            .map(|(id, choice)| (id.clone(), choice.routing_choice()))
            .collect();
        let table = SubnetRoutingTable::from_ledger(
            &access.ledger,
            &choices,
            &PhysicalPrefixes::default(),
            &BTreeSet::new(),
            &policy.pool,
            cfg!(target_os = "linux"),
        );
        let (reply_tx, reply_rx) = mpsc::channel(INBOUND_CAPACITY);
        let exits = SubnetExit::new(policy.pool, reply_tx);
        #[cfg(target_os = "android")]
        let restore_pending = settings.enabled;
        let state = State {
            settings,
            service_mode,
            requires_service: cfg!(windows),
            #[cfg(feature = "miocube-test-hooks")]
            hold_confirmations: false,
            policy,
            table,
            exits,
            physical_prefixes: PhysicalPrefixes::default(),
            #[cfg(target_os = "android")]
            host_published: !restore_pending,
            last_sample: None,
            support: None,
            support_pending: false,
            inventory_retry: None,
            inventory_delay: Duration::from_millis(200),
            close_delay: Duration::from_secs(1),
            close_retry: None,
            exit_retry: None,
            inventory: host_inventory::Inventory::default(),
            guarantees_physical_precedence: cfg!(target_os = "linux"),
            running: None,
            ready: false,
            last_error: None,
            config_revision: 0,
            epoch_cancel: CancellationToken::new(),
            l1: ConntrackTable::with_capacity_policy(CapacityPolicy::RejectNew),
            flow_bindings: BTreeMap::new(),
            flow_deadlines: BTreeSet::new(),
            recovery: TcpRecovery::default(),
            lease_deadlines: BTreeSet::new(),
            first_sends: BTreeMap::new(),
            armed: None,
            reassembly: ReassemblyTable::default(),
            dials: BTreeMap::new(),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            test_tun: None,
            #[cfg(all(feature = "miocube-test-hooks", not(target_os = "android")))]
            test_vpn_revoked: false,
        };
        let (inbound_tx, mut inbound_rx) = mpsc::channel(INBOUND_CAPACITY);
        let vn = Arc::new(Self {
            anchor: node.anchor,
            gate: node.admission_gate().clone(),
            control: OnceLock::new(),
            state: Arc::new(Mutex::new(state)),
            peers: RwLock::default(),
            admissions: RwLock::default(),
            control_revision: AtomicU64::new(0),
            stale_frames: AtomicU64::new(0),
            policy_drops: AtomicU64::new(0),
            tun_queue_full: AtomicU64::new(0),
            driver_full: AtomicU64::new(0),
            policy_epoch: AtomicU64::new(1),
            message_id: AtomicU32::new(rand::random()),
            spoofed_packets: AtomicU64::new(0),
            inbound_congestion_drops: AtomicU64::new(0),
            exit_probe_lock: AsyncMutex::new(()),
            reconcile_lock: AsyncMutex::new(()),
            reconcile_wake: Arc::new(Notify::new()),
            expiry_wake: Notify::new(),
            registered: tokio::sync::watch::channel(()).0,
            control_changed: tokio::sync::watch::channel(()).0,
            signed_edit_wake: Notify::new(),
            inbound_tx,
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        vn.state
            .lock()
            .unwrap()
            .exits
            .set_tcp_downstream(Arc::new(TcpSink(Arc::downgrade(&vn))));
        vn.spawn_exit_replies(reply_rx);
        vn.tasks.spawn(vn.clone().expire_idle());
        // The lifecycle task owns teardown after VirtualNetworkOwner drops,
        // keeping the exclusion alive until the driver has actually closed.
        let lifecycle = vn.clone();
        let stop = vn.stop.clone();
        let wake = vn.reconcile_wake.clone();
        vn.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        let mut delay = Duration::from_secs(1);
                        while let Err(error) = lifecycle.reconcile_state().await {
                            tracing::warn!(%error, "retrying MioCube TUN cleanup");
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(Duration::from_secs(30));
                        }
                        return;
                    }
                    _ = wake.notified() => {}
                }
                if let Err(error) = lifecycle.reconcile_state().await {
                    tracing::warn!(%error, "could not reconcile MioCube virtual networking");
                }
            }
        });
        let (writes, mut writer) = mpsc::channel::<TunWrite>(INBOUND_CAPACITY);
        let sink = vn.clone();
        vn.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = sink.stop.cancelled() => return,
                    item = writer.recv() => {
                        let Some(item) = item else { return };
                        sink.write_tun(item.driver, item.sender.epoch, Some((&item.sender, item.addresses)), &item.packet).await;
                    }
                }
            }
        });
        let weak = Arc::downgrade(&vn);
        let stop = vn.stop.clone();
        vn.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    frame = inbound_rx.recv() => {
                        let (Some(vn), Some(frame)) = (weak.upgrade(), frame) else { return };
                        if let Some((driver, packet, addresses)) = vn.classify_inbound(&frame) {
                            let item = TunWrite { driver, packet, addresses, sender: frame };
                            if writes.try_send(item).is_err() {
                                vn.tun_queue_full.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        });
        Ok(vn)
    }

    // A removal or extension may leave one early wake. Only a new earlier
    // deadline has to interrupt the sleeper; Notify retains a racing permit.
    fn arm_expiry(&self, state: &mut State) {
        if let Some(next) = state.next_deadline()
            && state.armed.is_none_or(|armed| next < armed)
        {
            state.armed = Some(next);
            self.expiry_wake.notify_one();
        }
    }

    async fn expire_idle(self: Arc<Self>) {
        loop {
            let deadline = {
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                state.reassembly.purge_expired(now);
                state.l1.purge_expired(now);
                let l3_now = state.l3_now();
                state.expire_flows(l3_now);
                state.first_sends.retain(|_, pending| pending.until > now);
                while let Some(&(until, peer)) = state.lease_deadlines.first() {
                    if until > now {
                        break;
                    }
                    state.lease_deadlines.pop_first();
                    if let Some(session) = self.peers.write().unwrap().get_mut(&peer)
                        && session.valid_until == until
                    {
                        session.expire_control(&mut state);
                        session.changed.send_replace(());
                    }
                }
                state.armed = state.next_deadline();
                state.armed
            };
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = self.expiry_wake.notified() => {},
                _ = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
    }

    pub(crate) fn attach_control(
        &self,
        policy: &Arc<PolicyCommits>,
        resources: &Arc<ResourceEndpoint>,
    ) {
        assert!(
            self.control
                .set(Control {
                    policy: Arc::downgrade(policy),
                    resources: Arc::downgrade(resources),
                })
                .is_ok()
        );
    }

    pub(crate) fn start(&self) {
        self.platform_support(&mut self.state.lock().unwrap());
        self.reconcile_wake.notify_one();
    }

    pub(crate) fn notify_signed_edit(&self) {
        self.signed_edit_wake.notify_one();
    }

    pub(crate) async fn signed_edit(&self) {
        self.signed_edit_wake.notified().await;
    }

    pub(crate) fn update_device_names(&self, names: &crate::device_name::DeviceNames) {
        self.state.lock().unwrap().policy.names = names.clone();
    }

    pub(crate) fn notify_policy_changed(
        &self,
        node: &NativeNetwork,
        access: &ServiceAccess,
        guest: bool,
    ) {
        self.notify_shared_policy_changed(node, Arc::new(access.clone()), guest);
    }

    pub(crate) fn notify_shared_policy_changed(
        &self,
        node: &NativeNetwork,
        access: Arc<ServiceAccess>,
        guest: bool,
    ) {
        let active = !guest && !node.membership_ended() && access.member(access.local);
        {
            let mut state = self.state.lock().unwrap();
            if Arc::ptr_eq(&state.policy.access, &access)
                && state.policy.active == active
                && state.policy.guest == guest
                && self
                    .peers
                    .read()
                    .unwrap()
                    .keys()
                    .all(|id| self.gate.member_contact_allowed(*id))
            {
                state.policy.names = node.device_naming.names.clone();
                return;
            }
        }
        let next = Policy::new(node, access.clone(), guest);
        let _previous;
        let mut state = self.state.lock().unwrap();
        let local = access.local;
        let mut reset_all = state.policy.active != next.active
            || state.policy.guest != next.guest
            || state.policy.pool != next.pool
            || state.policy.vip(local) != next.vip(local);
        let changed_vips = changed_keys(&state.policy.assignments, &next.assignments);
        let changed_l1 = state.policy.acl.changed_l1(&next.acl);
        let subnet_acl = state.policy.acl.changed_subnets(&next.acl);
        let old_hosts = state.policy.host_offers();
        let host_offers = next.host_offers();
        let retired_hosts = retired_offers(&old_hosts, &host_offers);
        let installed = consumer_bindings(&state);
        let old_routes = tun_routes(&state);
        let topology_changed = state.policy.offers != next.offers || state.policy.pool != next.pool;
        _previous = std::mem::replace(&mut state.policy, next);
        let State {
            policy,
            dials,
            first_sends,
            ..
        } = &mut *state;
        let live = |id: &EndpointId| {
            self.gate.member_contact_allowed(*id)
                && crate::genesis_recovery::endpoint_key(*id).is_ok_and(|key| policy.member(key))
        };
        dials.retain(|id, _| live(id));
        // A staged packet has no session to recall yet. A membership, ACL
        // or routing change must not let it cross a revoke/regrant boundary.
        first_sends.retain(|peer, pending| {
            live(peer)
                && !reset_all
                && changed_vips.is_empty()
                && match pending.offer {
                    Some(_) => !topology_changed && subnet_acl.is_empty(),
                    None => changed_l1.is_empty(),
                }
        });
        reset_all |= !self.network_enabled(&state)
            && (state.exits.has_leases()
                || state
                    .running
                    .as_ref()
                    .is_some_and(|tun| !tun.cancel.is_cancelled()));
        if topology_changed {
            let online = self.ready_offers(&state);
            state.rebuild_routes(&online);
        }
        let current = consumer_bindings(&state);
        let retired_routes = retired_offers(&installed, &current);
        let kernel_changed = old_routes != tun_routes(&state);
        let needs_start =
            self.network_enabled(&state) && state.running.is_none() && state.last_error.is_none();

        // Clipboard/file records can change without altering a single VN rule.
        if !(reset_all || kernel_changed)
            && changed_vips.is_empty()
            && changed_l1.is_empty()
            && subnet_acl.is_empty()
            && old_hosts == host_offers
            && installed == current
            && self.peers.read().unwrap().iter().all(|(id, session)| {
                self.gate.member_contact_allowed(*id)
                    && state.policy.member(session.peer_verifying_key)
            })
        {
            if needs_start {
                self.reconcile_wake.notify_one();
            }
            return;
        }
        tracing::trace!(
            signed_records = access.ledger.signed_record_count(),
            "applying virtual-network policy delta"
        );

        if reset_all {
            self.advance_epoch(&mut state);
        } else {
            for &id in &retired_hosts {
                state.exits.retire_offer(id);
            }
            let retired = retired_hosts.union(&retired_routes).copied();
            self.revoke_sessions(&mut state, |peer| {
                if changed_vips.contains(&peer) {
                    return RevocationScope::Member;
                }
                let mut scope = RevocationScope::withdrawn(retired.clone());
                let inbound = changed_l1.contains(&(FlowDirection::InboundInitiated, peer));
                let outbound = changed_l1.contains(&(FlowDirection::OutboundInitiated, peer));
                if inbound || outbound {
                    scope.include(
                        VnBinding::L1,
                        BindingChange::L1Acl {
                            inbound,
                            outbound,
                            epoch: self.policy_epoch.load(Ordering::Acquire),
                        },
                    );
                }
                for (id, offer) in &host_offers {
                    let key = (local, peer, offer.route_id.clone());
                    if subnet_acl.contains(&key) {
                        scope.include(VnBinding::Offer(*id), BindingChange::SubnetAcl(key));
                    }
                }
                for (id, (provider, route, ..)) in &installed {
                    let key = (*provider, local, route.clone());
                    if *provider == peer && subnet_acl.contains(&key) {
                        scope.include(VnBinding::Offer(*id), BindingChange::SubnetAcl(key));
                    }
                }
                scope
            });
        }
        self.purge_dead_bindings(&mut state);
        if !self.network_enabled(&state) {
            state.stop_data_plane();
        }
        if reset_all || kernel_changed {
            state.ready &= !reset_all;
            state.keep_installed_paths_ready();
            state.last_error = None;
        }
        if reset_all || kernel_changed || old_hosts != host_offers {
            state.advance_config();
        }
        if reset_all || kernel_changed || needs_start || old_hosts != host_offers {
            self.reconcile_wake.notify_one();
        }
    }

    fn stop_now(&self) {
        let mut state = self.state.lock().unwrap();
        if !self.stop.is_cancelled() {
            self.advance_epoch(&mut state);
            state.stop_data_plane();
            state.advance_config();
            self.peers.write().unwrap().clear();
            self.admissions.write().unwrap().clear();
            self.stop.cancel();
        }
    }

    pub async fn close(&self) {
        self.stop_now();
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn signal_control(&self) {
        self.control_revision.fetch_add(1, Ordering::Release);
        self.control_changed.send_replace(());
        for session in self.peers.read().unwrap().values() {
            session.changed.send_replace(());
        }
    }

    pub(crate) fn subscribe_vn_control(&self) -> tokio::sync::watch::Receiver<()> {
        self.control_changed.subscribe()
    }

    pub(crate) fn register_peer_connection(
        &self,
        peer: EndpointId,
        conn: &MemberConnection,
        scheduler: DatagramScheduler,
    ) {
        let Ok(peer_verifying_key) = crate::genesis_recovery::endpoint_key(peer) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if self.stop.is_cancelled()
            || state.policy.guest
            || conn.remote_id() != peer
            || conn.close_reason().is_some()
            || conn.was_superseded()
            || !self.gate.member_contact_allowed(peer)
        {
            return;
        }
        let stable = conn.stable_id();
        let mut peers = self.peers.write().unwrap();
        if peers
            .get(&peer)
            .is_some_and(|session| session.connection_stable_id == stable)
        {
            return;
        }
        let old = peers.insert(
            peer,
            PeerDatagramSession {
                changed: tokio::sync::watch::channel(()).0,
                cached: None,
                local_by_offer: BTreeMap::new(),
                local_l1: None,
                remote_l1: None,
                local_handles: BTreeMap::new(),
                next_handle: 0,
                snapshot_sequence: 0,
                remote_sequence: 0,
                remote_handles: BTreeMap::new(),
                ready_offers: BTreeSet::new(),
                valid_until: Instant::now(),
                connection_stable_id: stable,
                scheduler,
                peer_verifying_key,
                connection: conn.clone(),
            },
        );
        self.registered.send_replace(());
        if let Some(mut old) = old {
            self.admissions.write().unwrap().remove(&peer);
            state.lease_deadlines.remove(&(old.valid_until, peer));
            RevocationScope::Member.apply(&mut old, &mut state);
        }
    }

    pub(crate) fn unregister_peer_connection(&self, peer: EndpointId, stable_id: usize) {
        let mut state = self.state.lock().unwrap();
        let mut peers = self.peers.write().unwrap();
        if peers
            .get(&peer)
            .is_some_and(|session| session.connection_stable_id == stable_id)
            && let Some(mut old) = peers.remove(&peer)
        {
            state.lease_deadlines.remove(&(old.valid_until, peer));
            RevocationScope::Member.apply(&mut old, &mut state);
            self.admissions.write().unwrap().remove(&peer);
            drop(peers);
            self.purge_dead_bindings(&mut state);
        }
    }

    pub(crate) fn try_receive_datagram(&self, peer: EndpointId, stable_id: usize, bytes: Bytes) {
        let Ok(handle) = binding_handle(&bytes) else {
            self.policy_drops.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let view = self.admissions.read().unwrap().get(&peer).cloned();
        let Some(view) = view.filter(|v| {
            v.stable == stable_id
                && Instant::now() < v.until
                && v.epoch == self.policy_epoch.load(Ordering::Acquire)
        }) else {
            self.stale_frames.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(lifetime) = view.handles.get(&handle).filter(|t| !t.is_cancelled()) else {
            self.stale_frames.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if !self.gate.member_contact_allowed(peer) {
            self.policy_drops.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Err(mpsc::error::TrySendError::Full(_)) = self.inbound_tx.try_send(InboundFrame {
            peer,
            stable_id,
            epoch: view.epoch,
            handle,
            generation: lifetime.clone(),
            bytes,
        }) {
            self.inbound_congestion_drops
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

// PolicyCommits calls finish_policy_edit in the committing future, after
// releasing the writer. Scope the completion rule to this edit: a concurrent
// pool or VIP change must still await setup and report its own apply errors.
tokio::task_local! {
    static ACCESS_EDIT: ();
}

enum TunUpdate {
    Applied,
    Superseded,
    Deferred(io::Error),
}

impl NativeVirtualNetwork {
    async fn reconcile_after_update(self: &Arc<Self>) -> Result<(), ClientError> {
        let vn = self.clone();
        // OS configuration calls can run on a blocking worker. An abandoned
        // control request must not detach the syscall from its exclusion guard.
        self.tasks
            .spawn(async move {
                loop {
                    match vn.reconcile_state().await? {
                        TunUpdate::Applied => return Ok(()),
                        TunUpdate::Superseded => continue,
                        TunUpdate::Deferred(error) => return Err(error.into()),
                    }
                }
            })
            .await?
    }

    // Called after dropping the registry/packet locks. Revoke handles and
    // recall queued frames before waiting for a potentially blocking new probe.
    #[cfg(target_os = "android")]
    fn fence_android_exits(&self) {
        let mut state = self.state.lock().unwrap();
        state.inventory.invalidate();
        let delta = state
            .exits
            .retire_matching(|pin| !tun::android::current_binding(pin, None));
        if delta.requires_revocation() {
            let offers = state.policy.host_offers();
            self.revoke_sessions(&mut state, |_| delta.session_changes(&offers));
        }
    }

    #[cfg(target_os = "android")]
    fn android_binding_failed(
        &self,
        pin: &LanInterfaceBinding,
        meta: &SnatFlowMeta,
        error: &io::Error,
    ) {
        let mut state = self.state.lock().unwrap();
        let delta = state.exits.binding_failed(pin, meta);
        if !delta.requires_revocation() {
            return;
        }
        state
            .settings
            .offer_interfaces
            .retain(|_, binding| binding != pin);
        state.exits.failure = Some(format!("{:?}：{error}", meta.proto));
        state.advance_config();
        let offers = state.policy.host_offers();
        self.revoke_sessions(&mut state, |_| delta.session_changes(&offers));
        tracing::warn!(%error, offer = %meta.offer_id, "Android LAN exit suspended");
    }

    async fn reconcile_exits(self: &Arc<Self>) {
        self.sample_exits(None).await;
    }

    async fn sample_exits(
        self: &Arc<Self>,
        shared: Option<(&host_inventory::Probe, subnet_exit::ExitInventory)>,
    ) {
        // Serialize only competing exit samples, never policy edits or packet I/O.
        let _sampling = self.exit_probe_lock.lock().await;
        let (probe, provider, offers, pins) = {
            let mut state = self.state.lock().unwrap();
            if !self.network_enabled(&state) {
                state.exits.revoke(ExitRevocation::All);
                return;
            }
            if shared
                .as_ref()
                .is_some_and(|(source, _)| !source.current(&state))
            {
                return;
            }
            let offers = state.policy.host_offers();
            let pins = offers
                .keys()
                .filter_map(|id| {
                    let key = id.to_hex();
                    let binding = state.settings.offer_interfaces.get(&key)?;
                    Some((key, binding.clone()))
                })
                .collect();
            (state.probe(), state.exits.provider(), offers, pins)
        };
        let inventory = shared.map(|(_, inventory)| inventory);
        let Some(result) = probe
            .run(move || match inventory {
                Some(inventory) => provider.probe_inventory(&offers, &pins, inventory),
                None => provider.probe(&offers, &pins),
            })
            .await
        else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if !probe.current(&state) || !self.network_enabled(&state) {
            return;
        }
        let offers = state.policy.host_offers();
        let pool = state.policy.pool;
        let delta = state.exits.reconcile(pool, result);
        if delta.granted {
            self.signal_control();
        }
        if delta.requires_revocation() {
            self.revoke_sessions(&mut state, |_| delta.session_changes(&offers));
        }
        // The normal host roaming subscription is unavailable after a driver
        // failure. Keep checking approved pins even without a consumer device.
        if delta.retry || (state.last_error.is_some() && !offers.is_empty()) {
            self.schedule_exit_probe(&mut state);
        } else {
            state.exits.reset_retry_delay();
            if let Some(timer) = state.exit_retry.take() {
                timer.cancel();
            }
        }
    }

    fn schedule_exit_probe(self: &Arc<Self>, state: &mut State) {
        if state.exit_retry.is_some() {
            return;
        }
        let timer = self.stop.child_token();
        state.exit_retry = Some(timer.clone());
        let delay = state.exits.next_retry_delay();
        let weak = Arc::downgrade(self);
        self.tasks.spawn(async move {
            tokio::select! {
                _ = timer.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            if let Some(vn) = weak.upgrade() {
                {
                    let mut state = vn.state.lock().unwrap();
                    if timer.is_cancelled() {
                        return;
                    }
                    state.exit_retry = None;
                }
                vn.reconcile_exits().await;
            }
        });
    }

    fn retire_consumer(&self, state: &mut State) {
        state.ready = false;
        state.inventory.invalidate();
        state.inventory.clear_driver();
        // Wake blocked TUN writes without invalidating the provider epoch.
        state.epoch_cancel.cancel();
        state.epoch_cancel = CancellationToken::new();
        if let Some(tun) = &state.running {
            tun.cancel.cancel();
        }
        let installed = consumer_bindings(state);
        self.revoke_sessions(state, |_| {
            let mut scope = RevocationScope::withdrawn(installed.keys().copied());
            scope.include(VnBinding::L1, BindingChange::Withdrawn);
            scope
        });
        state.clear_consumer();
    }

    async fn reconcile_state(self: &Arc<Self>) -> Result<TunUpdate, ClientError> {
        let _setup = self.reconcile_lock.lock().await;
        let sample = {
            let mut state = self.state.lock().unwrap();
            #[cfg(target_os = "android")]
            if !state.host_published && !self.stop.is_cancelled() {
                return Ok(TunUpdate::Applied);
            }
            // Both the lifecycle and an awaiting editor can request one revision.
            // Reuse only a completed sample, never a cancelled roaming read.
            if self.data_plane_running(&state)
                && state
                    .last_sample
                    .as_ref()
                    .is_some_and(|p| p.current(&state))
            {
                return Ok(TunUpdate::Applied);
            }
            if state
                .last_sample
                .as_ref()
                .is_some_and(|p| !p.current(&state))
            {
                state.reset_probe_retries();
            }
            state.last_sample = None;
            state.probe()
        };
        // Desktop exits are independent of TUN setup. Android needs a live
        // packet lease to probe protect(), and synchronously fences loss.
        #[cfg(not(target_os = "android"))]
        let share_inventory = self
            .state
            .lock()
            .unwrap()
            .running
            .as_ref()
            .is_some_and(|tun| !tun.cancel.is_cancelled());
        #[cfg(target_os = "android")]
        let share_inventory = false;
        #[cfg(not(target_os = "android"))]
        if !share_inventory {
            self.reconcile_exits().await;
        }
        let revision = {
            let state = self.state.lock().unwrap();
            if self.network_enabled(&state)
                && state.running.is_none()
                && let Some(error) = &state.last_error
            {
                return Err(error.clone().into());
            }
            state.config_revision
        };
        let result = self.configure_tun_with_inventory(share_inventory).await;
        #[cfg(target_os = "android")]
        if matches!(&result, Ok(TunUpdate::Applied)) {
            self.reconcile_exits().await;
        }
        let error = match result {
            Ok(TunUpdate::Applied) => {
                let mut state = self.state.lock().unwrap();
                if sample.current(&state) {
                    state.last_sample = Some(sample);
                }
                return Ok(TunUpdate::Applied);
            }
            Ok(update) => return Ok(update),
            Err(error) => error,
        };
        let (running, superseded) = {
            let mut state = self.state.lock().unwrap();
            self.retire_consumer(&mut state);
            let superseded = revision != state.config_revision;
            if !superseded {
                state.last_error = Some(error.to_string());
                if !state.policy.host_offers().is_empty() {
                    self.schedule_exit_probe(&mut state);
                }
            }
            let online = self.ready_offers(&state);
            state.rebuild_routes(&online);
            (state.running.take(), superseded)
        };
        if let Some(running) = running {
            self.close_tun(running).await?;
        }
        if superseded {
            self.reconcile_wake.notify_one();
            return Ok(TunUpdate::Superseded);
        }
        Err(error.into())
    }

    // On partial cleanup, keep both the old and attempted exclusions attached
    // to the cancelled driver until the OS confirms removal.
    async fn close_tun(&self, mut running: RunningTun) -> io::Result<()> {
        let result = running.close().await;
        let mut state = self.state.lock().unwrap();
        if let Some(timer) = state.close_retry.take() {
            timer.cancel();
        }
        if result.is_err() {
            state.running = Some(running);
            if !self.stop.is_cancelled() {
                let delay = state.close_delay;
                state.close_delay = (delay * 2).min(Duration::from_secs(30));
                let timer = self.stop.child_token();
                state.close_retry = Some(timer.clone());
                let wake = self.reconcile_wake.clone();
                self.tasks.spawn(async move {
                    tokio::select! {
                        _ = timer.cancelled() => {}
                        _ = tokio::time::sleep(delay) => wake.notify_one(),
                    }
                });
            }
        } else {
            state.close_delay = Duration::from_secs(1);
        }
        result
    }

    #[cfg(test)]
    async fn configure_tun(self: &Arc<Self>) -> io::Result<TunUpdate> {
        self.configure_tun_with_inventory(false).await
    }

    async fn configure_tun_with_inventory(
        self: &Arc<Self>,
        share_inventory: bool,
    ) -> io::Result<TunUpdate> {
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        let rejected_test_tun;
        let old = {
            let mut state = self.state.lock().unwrap();
            let wanted = self.network_enabled(&state);
            if !wanted {
                state.stop_data_plane();
                let online = self.ready_offers(&state);
                state.rebuild_routes(&online);
            }
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            {
                // Disabled members can stage a driver for their next enable.
                // A Guest must not keep even an unused injected driver open.
                rejected_test_tun = if state.policy.guest || self.stop.is_cancelled() {
                    state.test_tun.take()
                } else {
                    None
                };
            }
            if !wanted
                || state
                    .running
                    .as_ref()
                    .is_some_and(|tun| tun.cancel.is_cancelled())
            {
                state.running.take()
            } else {
                None
            }
        };
        let closed = if let Some(old) = old {
            self.close_tun(old).await
        } else {
            Ok(())
        };
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        let closed = match rejected_test_tun {
            Some(driver) => closed.and(driver.close().await),
            None => closed,
        };
        closed?;

        // The reconciliation mutex is the exclusive opening reservation.
        // Never race cancellation against a blocking open: even a superseded
        // success owns a device and must finish its normal close protocol.
        let opening = {
            let state = self.state.lock().unwrap();
            if !self.network_enabled(&state) {
                return Ok(TunUpdate::Applied);
            }
            if let Some(error) = &state.last_error {
                return Ok(TunUpdate::Deferred(io::Error::other(error.clone())));
            }
            state.running.is_none().then_some((
                state.config_revision,
                state.service_mode,
                state.policy.pool,
            ))
        };
        if let Some((revision, service_mode, pool)) = opening {
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            let staged = {
                let mut state = self.state.lock().unwrap();
                if state.config_revision != revision {
                    return Ok(TunUpdate::Superseded);
                }
                state.test_tun.take()
            };
            #[cfg(not(any(test, feature = "miocube-test-hooks")))]
            let staged: Option<Arc<dyn TunDriver>> = None;
            let injected = staged.is_some();
            let driver = match staged {
                Some(driver) => driver,
                None => self
                    .tasks
                    .spawn_blocking(move || {
                        tun::open_platform_tun(TunConfig {
                            service_mode,
                            ..TunConfig::default()
                        })
                    })
                    .await
                    .map_err(io::Error::other)??,
            };
            let identity = driver.identity();
            let exclusion = register_virtual_network_exclusion(tun_exclusion(&identity, pool, &[]));
            let running = RunningTun {
                driver,
                applied: tun::TunApplied {
                    identity,
                    active: false,
                    lease_generation: None,
                },
                cancel: self.stop.child_token(),
                reader: None,
                pool,
                addresses: None,
                routes: Vec::new(),
                hosts: BTreeSet::new(),
                subnets: BTreeSet::new(),
                exclusion,
                installing: None,
                injected,
            };
            let stale = {
                let mut state = self.state.lock().unwrap();
                if state.config_revision != revision || !self.network_enabled(&state) {
                    Some(running)
                } else {
                    #[cfg(target_os = "android")]
                    tun::android::watch_exits(Arc::downgrade(self));
                    self.watch_roaming(&running.driver, &running.cancel);
                    state.running = Some(running);
                    None
                }
            };
            if let Some(stale) = stale {
                self.close_tun(stale).await?;
                return Ok(TunUpdate::Superseded);
            }
        }
        let (driver, cancel, probe) = {
            let state = self.state.lock().unwrap();
            let running = state.running.as_ref().unwrap();
            (
                running.driver.clone(),
                running.cancel.clone(),
                state.probe(),
            )
        };
        let inventory = if share_inventory {
            // A live desktop driver's image already excludes our own interface.
            // Keep the independent exit path on startup and on driver failures.
            let source = driver.clone();
            let Some(result) = probe.run(move || source.host_network_inventory()).await else {
                return Ok(TunUpdate::Superseded);
            };
            match result {
                Ok(mut image) => {
                    let mut prefixes = PhysicalPrefixes::default();
                    for prefix in image.physical_prefixes.drain(..) {
                        match prefix {
                            TunRoute::V4(net) => prefixes.ipv4.push(net),
                            TunRoute::V6(net) => prefixes.ipv6.push(net),
                        }
                    }
                    let overlays = std::mem::take(&mut image.overlay_prefixes);
                    self.sample_exits(Some((&probe, image.into()))).await;
                    Ok((prefixes, overlays, driver.guarantees_physical_precedence()))
                }
                Err(error) => {
                    self.reconcile_exits().await;
                    Err(error)
                }
            }
        } else {
            let Some(result) = probe.read_driver(driver.clone()).await else {
                return Ok(TunUpdate::Superseded);
            };
            result
        };
        let (revision, desired) = {
            let mut state = self.state.lock().unwrap();
            if !probe.current(&state) || !self.network_enabled(&state) || cancel.is_cancelled() {
                self.reconcile_wake.notify_one();
                return Ok(TunUpdate::Superseded);
            }
            let (prefixes, overlays, guarantees) = match inventory {
                Ok(inventory) => inventory,
                Err(tun::TunError::InventoryTransient(error)) => {
                    state.inventory.clear_driver();
                    tracing::debug!(%error, "retrying transient host inventory");
                    if state.inventory_retry.is_none() {
                        let timer = self.stop.child_token();
                        state.inventory_retry = Some(timer.clone());
                        let delay = state.inventory_delay;
                        state.inventory_delay = (delay * 2).min(Duration::from_secs(30));
                        let weak = Arc::downgrade(self);
                        self.tasks.spawn(async move {
                            tokio::select! {
                                _ = timer.cancelled() => return,
                                _ = tokio::time::sleep(delay) => {}
                            }
                            if let Some(vn) = weak.upgrade() {
                                let mut state = vn.state.lock().unwrap();
                                if timer.is_cancelled() {
                                    return;
                                }
                                state.inventory_retry = None;
                                vn.reconcile_wake.notify_one();
                            }
                        });
                    }
                    return Ok(TunUpdate::Deferred(error));
                }
                Err(error @ tun::TunError::InventoryFatal(_)) => {
                    return Err(io::Error::other(error));
                }
            };
            if let Some(timer) = state.inventory_retry.take() {
                timer.cancel();
            }
            state.inventory_delay = Duration::from_millis(200);
            probe.record_driver(&mut state, overlays);
            if state.physical_prefixes.ipv4 != prefixes.ipv4
                || state.physical_prefixes.ipv6 != prefixes.ipv6
                || state.guarantees_physical_precedence != guarantees
            {
                let old_bindings = consumer_bindings(&state);
                let old_routes = tun_routes(&state);
                let old_vips = state.local_addresses();
                state.physical_prefixes = prefixes;
                state.guarantees_physical_precedence = guarantees;
                let online = self.ready_offers(&state);
                state.rebuild_routes(&online);
                let retired_routes = retired_offers(&old_bindings, &consumer_bindings(&state));
                self.revoke_sessions(&mut state, |_| {
                    RevocationScope::withdrawn(retired_routes.iter().copied())
                });
                if old_vips != state.local_addresses() || old_routes != tun_routes(&state) {
                    state.keep_installed_paths_ready();
                }
                self.purge_dead_bindings(&mut state);
            }

            let desired = TunDesired {
                addresses: state.local_addresses(),
                routes: tun_routes(&state),
                pool: state.policy.pool,
            };
            let ready = state.ready;
            let running = state.running.as_mut().unwrap();
            if ready
                && running.pool == desired.pool
                && running.addresses.as_ref() == Some(&desired.addresses)
                && running.routes == desired.routes
                && driver.is_active()
            {
                let identity = driver.identity();
                if running.applied.identity != identity {
                    running.exclusion.update(tun_exclusion(
                        &identity,
                        desired.pool,
                        &desired.routes,
                    ));
                    running.applied.identity = identity;
                }
                return Ok(TunUpdate::Applied);
            }
            // Keep both scopes registered even if the driver fails halfway through.
            let scope = tun_exclusion(&running.applied.identity, desired.pool, &desired.routes);
            running.installing = Some(register_virtual_network_exclusion(scope));
            #[cfg(target_os = "android")]
            {
                state.ready = false;
                state.epoch_cancel.cancel();
                state.epoch_cancel = CancellationToken::new();
            }
            (state.config_revision, desired)
        };

        let applied = driver.apply_config(desired.clone()).await?;
        let mut state = self.state.lock().unwrap();
        let current = self.network_enabled(&state) && revision == state.config_revision;
        let running = state.running.as_mut().unwrap();
        // Even a superseded submission describes the OS state the next one replaces.
        let installed = running.installing.take().expect("installation guard");
        if running.applied.identity != applied.identity {
            installed.update(tun_exclusion(
                &applied.identity,
                desired.pool,
                &desired.routes,
            ));
        }
        let applied_active = applied.active;
        running.applied = applied;
        running.pool = desired.pool;
        running.addresses = Some(desired.addresses);
        running.hosts.clear();
        running.subnets.clear();
        for intent in &desired.routes {
            match intent {
                TunRouteIntent::L1PeerHost(TunRoute::V4(net)) => {
                    running.hosts.insert(net.addr().into());
                }
                TunRouteIntent::L1PeerHost(TunRoute::V6(net)) => {
                    running.hosts.insert(net.addr().into());
                }
                TunRouteIntent::L3BareSubnet(net) => {
                    running.subnets.insert(TunRoute::V4(*net));
                }
                TunRouteIntent::L3Via6Subnet(net) => {
                    running.subnets.insert(TunRoute::V6(*net));
                }
            }
        }
        running.routes = desired.routes;
        running.exclusion = installed;
        if !current || cancel.is_cancelled() {
            // A newer additive request may already be waiting. Only keep
            // previously live paths also covered by this acknowledged apply.
            state.ready &= !cancel.is_cancelled() && applied_active;
            state.keep_installed_paths_ready();
            self.reconcile_wake.notify_one();
            return Ok(TunUpdate::Superseded);
        }
        if running.reader.is_none() {
            running.reader = Some(self.spawn_tun_reader(driver.clone(), cancel));
        }
        state.ready = running.applied.active && driver.is_active();
        self.signal_control();
        state.last_error = None;
        Ok(TunUpdate::Applied)
    }

    fn spawn_tun_reader(
        self: &Arc<Self>,
        driver: Arc<dyn TunDriver>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        self.tasks.spawn(async move {
            let mut burst = 0;
            loop {
                if burst == 16 {
                    tokio::task::yield_now().await;
                    burst = 0;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    packet = driver.read_packet() => {
                        let Some(vn) = weak.upgrade() else { return };
                        match packet {
                            Ok(packet) => {
                                burst += 1;
                                vn.handle_outbound(packet).await;
                            }
                            Err(error) => {
                                let mut state = vn.state.lock().unwrap();
                                if !cancel.is_cancelled() {
                                    vn.retire_consumer(&mut state);
                                    state.last_error = Some(error.to_string());
                                    vn.reconcile_wake.notify_one();
                                }
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    fn watch_roaming(self: &Arc<Self>, driver: &Arc<dyn TunDriver>, cancel: &CancellationToken) {
        if let Some(mut roaming) = driver.subscribe_roaming() {
            let cancel = cancel.clone();
            let state = self.state.clone();
            let wake = self.reconcile_wake.clone();
            self.tasks.spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        changed = roaming.changed() => {
                            if changed.is_err() { return; }
                            let mut state = state.lock().unwrap();
                            if cancel.is_cancelled() { return; }
                            state.inventory.invalidate();
                            state.reset_probe_retries();
                            wake.notify_one();
                        }
                    }
                }
            });
        }
    }

    fn spawn_exit_replies(self: &Arc<Self>, mut reply_rx: mpsc::Receiver<LanReplyPacket>) {
        let cancel = self.stop.clone();
        let weak = Arc::downgrade(self);
        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    reply = reply_rx.recv() => {
                        let (Some(vn), Some(reply)) = (weak.upgrade(), reply) else { return };
                        let _ = vn.handle_lan_reply(&reply);
                    }
                }
            }
        });
    }

    // Poll each actual write under the same authorization gate as enqueue.
    // A blocked driver never holds the mutex between polls.
    async fn write_tun(
        &self,
        driver: Arc<dyn TunDriver>,
        epoch: u64,
        sender: Option<(&InboundFrame, (IpAddr, IpAddr))>,
        packet: &[u8],
    ) {
        let cancel = {
            let state = self.state.lock().unwrap();
            state.epoch_cancel.clone()
        };
        let mut write = pin!(driver.write_packet(packet));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = async {
                if let Some((frame, _)) = sender {
                    frame.generation.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            result = poll_fn(|cx| {
                let state = self.state.lock().unwrap();
                if !state.ready || !self.network_enabled(&state)
                    || epoch != self.policy_epoch.load(Ordering::Acquire)
                    || !state.running.as_ref().is_some_and(|tun| Arc::ptr_eq(&driver, &tun.driver)
                        && !tun.cancel.is_cancelled() && tun.driver.is_active())
                    || sender.is_some_and(|(frame, (src, dst))| {
                        frame.generation.is_cancelled()
                            || !self.gate.member_contact_allowed(frame.peer) || !self.peers.read().unwrap()
                                .get(&frame.peer).is_some_and(|session| {
                                    session.connection_stable_id == frame.stable_id && session.is_open()
                                    && !state.table.overlaps_vip(dst)
                                    && match session.receive_binding(&state, frame.handle) {
                                        Some((None, _)) => state.installed_host(src),
                                        Some((Some(binding), _)) => lookup_route(&state.table, src)
                                            .is_some_and(|route| route.site_id == binding.site_id
                                                && state.installed_subnet(route)),
                                        None => false,
                                    }
                                })
                    })
                {
                    self.stale_frames.fetch_add(1, Ordering::Relaxed);
                    return Poll::Ready(Ok(()));
                }
                write.as_mut().poll(cx)
            }) => {
                if let Err(error) = result {
                    if error.kind() == io::ErrorKind::WouldBlock {
                        self.driver_full.fetch_add(1, Ordering::Relaxed);
                    } else {
                        tracing::debug!(%error, "TUN write failed");
                    }
                }
            }
        }
    }

    fn enqueue(
        &self,
        peer: EndpointId,
        bytes: &[u8],
        epoch: u64,
        subnet: Option<(&Policy, Hash, LanTarget)>,
        l1_flow: Option<(FlowDirection, FlowTuple)>,
    ) -> io::Result<()> {
        let peers = self.peers.read().unwrap();
        let Some(session) = peers
            .get(&peer)
            .filter(|s| s.is_open() && self.gate.member_contact_allowed(peer))
        else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let handle = match subnet {
            None => {
                let Some(handle) = session
                    .remote_l1
                    .filter(|_| Instant::now() < session.valid_until)
                else {
                    return Err(io::ErrorKind::NotConnected.into());
                };
                handle
            }
            Some((_, offer, _)) => {
                let Some(handle) = session.remote_handle(offer) else {
                    return Err(io::ErrorKind::NotConnected.into());
                };
                handle
            }
        };
        let message = self.message_id.fetch_add(1, Ordering::Relaxed);
        enqueue_inner_packet(
            &session.scheduler,
            message,
            handle,
            bytes,
            VnSendTag {
                policy_epoch: epoch,
                l1_flow,
                route_id: subnet
                    .and_then(|(policy, offer, _)| policy.route_names.get(&offer).cloned()),
                offer_id: subnet.map(|(_, offer, _)| offer),
                lan_target: subnet.map(|(_, _, target)| target),
            },
        )?;
        session.connection.record_vn_activity();
        Ok(())
    }

    fn dial_missing(self: &Arc<Self>, state: &mut State, peer: EndpointId) -> bool {
        let now = Instant::now();
        if !self.gate.member_contact_allowed(peer)
            || state.dials.get(&peer).is_some_and(|(started, inflight)| {
                *inflight || now.duration_since(*started) < DIAL_INTERVAL
            })
        {
            return false;
        }
        let Some(resources) = self.control.get().map(|control| control.resources.clone()) else {
            return false;
        };
        let cancel = state.running.as_ref().unwrap().cancel.clone();
        state.dials.retain(|_, (started, inflight)| {
            *inflight || now.duration_since(*started) < DIAL_INTERVAL
        });
        state.dials.insert(peer, (now, true));
        let weak = Arc::downgrade(self);
        self.tasks.spawn(async move {
            let connected = if let Some(resources) = resources.upgrade() {
                let deadline = resources.contact_deadline().into();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => false,
                    result = resources.connect_member_background(EndpointAddr::new(peer), deadline) => result.is_ok()
                }
            } else { false };
            if let Some(vn) = weak.upgrade() {
                let mut state = vn.state.lock().unwrap();
                if let Some((started, inflight)) = state.dials.get_mut(&peer)
                    && *started == now
                {
                    *inflight = false;
                    if !connected && !vn.peer_is_connected(peer) {
                        state.first_sends.remove(&peer);
                    }
                }
            }
        });
        true
    }
}

fn enqueue_inner_packet(
    scheduler: &DatagramScheduler,
    message_id: u32,
    handle: u64,
    packet: &[u8],
    tag: VnSendTag,
) -> io::Result<()> {
    let budget = scheduler
        .max_datagram_size()
        .ok_or(io::ErrorKind::NotConnected)?;
    let (count, bytes) =
        datagram_charge(packet.len(), budget).map_err(|_| io::ErrorKind::InvalidInput)?;
    let credit = scheduler.try_reserve_normal(bytes)?;
    if count == 1 {
        let mut frame = Vec::with_capacity(bytes);
        frame.resize(SINGLE_HEADER, 0);
        frame.extend_from_slice(packet);
        if !frame_single_in_place(&mut frame, handle, budget) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        return credit.submit(vec![Bytes::from(frame)], tag);
    }
    let frames = encode_datagrams(message_id, handle, packet, budget)
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    credit.submit(frames.into_iter().map(Bytes::from).collect(), tag)
}

fn endpoint_id(key: VerifyingKey) -> Option<EndpointId> {
    EndpointId::from_bytes(key.as_bytes()).ok()
}

fn vip_matches(vip: &PeerVirtualIpAssignment, ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => vip.ipv4 == Some(ip),
        IpAddr::V6(ip) => vip.ipv6 == Some(ip),
    }
}

fn tun_exclusion(
    identity: &TunIdentity,
    pool: VirtualNetworkPool,
    routes: &[TunRouteIntent],
) -> VirtualNetworkExclusionSpec {
    let mut spec = VirtualNetworkExclusionSpec {
        interface_names: (!identity.name.is_empty())
            .then(|| identity.name.clone())
            .into_iter()
            .collect(),
        interface_indices: (identity.index != 0)
            .then_some(identity.index)
            .into_iter()
            .collect(),
        ipv4_cidrs: vec![(pool.ipv4.addr(), pool.ipv4.prefix_len())],
        ipv6_cidrs: vec![(pool.ipv6_ula.addr(), pool.ipv6_ula.prefix_len())],
    };
    for route in routes {
        match route {
            TunRouteIntent::L1PeerHost(TunRoute::V4(cidr)) | TunRouteIntent::L3BareSubnet(cidr) => {
                spec.ipv4_cidrs.push((cidr.addr(), cidr.prefix_len()))
            }
            TunRouteIntent::L1PeerHost(TunRoute::V6(cidr)) | TunRouteIntent::L3Via6Subnet(cidr) => {
                spec.ipv6_cidrs.push((cidr.addr(), cidr.prefix_len()))
            }
        }
    }
    spec
}

fn tun_routes(state: &State) -> Vec<TunRouteIntent> {
    let local = state.local_addresses();
    if local == TunAddressConfig::default() {
        return Vec::new();
    }
    let mut routes = Vec::new();
    for (&key, vip) in &state.policy.assignments {
        if key == state.policy.access.local {
            continue;
        }
        if let Some(ip) = vip
            .ipv4
            .filter(|ip| local.ipv4.is_some() && !state.table.overlaps_vip((*ip).into()))
        {
            routes.push(TunRouteIntent::L1PeerHost(TunRoute::V4(
                Ipv4Cidr::new(ip, 32).expect("IPv4 host prefix"),
            )));
        }
        if let Some(ip) = vip
            .ipv6
            .filter(|ip| local.ipv6.is_some() && !state.table.overlaps_vip((*ip).into()))
        {
            routes.push(TunRouteIntent::L1PeerHost(TunRoute::V6(
                miocube_core::virtual_network::ip_pool::Ipv6Cidr::new(ip, 128)
                    .expect("IPv6 host prefix"),
            )));
        }
    }
    for route in state
        .table
        .routes()
        .filter(|route| route.is_install_candidate())
    {
        if local.ipv4.is_none() || (route.mode == RouteMode::Via6 && local.ipv6.is_none()) {
            continue;
        }
        routes.push(match route.mode {
            RouteMode::BareIpv4 => TunRouteIntent::L3BareSubnet(route.prefix),
            RouteMode::Via6 => {
                TunRouteIntent::L3Via6Subnet(route.via6_prefix.expect("installed 4via6 route"))
            }
        });
    }
    routes
}

impl NativeVirtualNetwork {
    async fn handle_outbound(self: &Arc<Self>, raw: Vec<u8>) {
        let parsed = match parse_unicast_l3_packet(&raw) {
            Ok(parsed) => parsed,
            Err(PacketDropReason::TooLarge) => {
                let Ok(parsed) =
                    miocube_core::virtual_network::packet::parse_unicast_l3_packet_with_max_len(
                        &raw,
                        usize::MAX,
                    )
                else {
                    return;
                };
                let (driver, epoch) = {
                    let state = self.state.lock().unwrap();
                    if !self.valid_outbound_source(&state, parsed.src) {
                        return;
                    }
                    (
                        state.running.as_ref().unwrap().driver.clone(),
                        self.policy_epoch.load(Ordering::Acquire),
                    )
                };
                if let Some(icmp) = build_icmp_packet_too_big(&raw, parsed.dst, VN_MTU) {
                    self.write_tun(driver, epoch, None, &icmp).await;
                }
                return;
            }
            Err(_) => return,
        };
        let mut state = self.state.lock().unwrap();
        if let Some(peer) = self.submit_outbound(&mut state, &parsed, &raw, None)
            && !self.peer_is_connected(peer)
        {
            self.dial_missing(&mut state, peer);
        }
        self.arm_expiry(&mut state);
    }

    // At most one unsent initiator per peer, sixteen MTU-sized packets in
    // total. Never stage a transport refusal, a return or an established flow.
    fn wait_for_contact(
        &self,
        state: &mut State,
        peer: EndpointId,
        offer: Option<Hash>,
        raw: &[u8],
    ) -> Option<EndpointId> {
        let now = Instant::now();
        state.first_sends.retain(|_, p| p.until > now);
        if state.first_sends.len() < 16 && raw.len() <= usize::from(VN_MTU) {
            state.first_sends.entry(peer).or_insert_with(|| FirstSend {
                until: now + DIAL_INTERVAL,
                offer,
                packet: raw.to_vec(),
            });
        }
        Some(peer)
    }

    fn submit_outbound(
        &self,
        state: &mut State,
        parsed: &ParsedPacket,
        raw: &[u8],
        retry: Option<(EndpointId, Option<Hash>)>,
    ) -> Option<EndpointId> {
        if !self.valid_outbound_source(state, parsed.src) {
            return None;
        }
        let epoch = self.policy_epoch.load(Ordering::Acquire);
        let now = Instant::now();
        if let Some(key) = state.policy.index.peer(parsed.dst) {
            if !state.installed_host(parsed.dst)
                || key == state.policy.access.local
                || !state.policy.member(key)
            {
                return None;
            }
            let peer = state
                .policy
                .index
                .endpoint(key)
                .filter(|peer| self.gate.member_contact_allowed(*peer))?;
            if retry.is_some_and(|identity| identity != (peer, None)) {
                return None;
            }
            let mut missing = false;
            let sent = state.send_l1(key, parsed, now, |id| {
                if self.peers.read().unwrap().get(&peer).is_none_or(|session| {
                    session.remote_l1.is_none() && session.remote_sequence == 0
                }) {
                    missing = true;
                    return false;
                }
                self.enqueue(peer, raw, epoch, None, Some(id)).is_ok()
            });
            if !missing || sent != L1Send::QueueRefused || retry.is_some() || !can_initiate(parsed)
            {
                return None;
            }
            let pending = state.l1.preflight_outbound(key, parsed, now);
            if pending.decision() == OutboundDecision::InitiateFlow
                && let Some((direction, tuple)) = pending.flow_id()
                && state.l1.flow_lifetime(key, direction, tuple, now).is_none()
            {
                return self.wait_for_contact(state, peer, None, raw);
            }
            return None;
        }

        let now = state.l3_now();
        let key = outbound_tuple(parsed)?;
        state.expire_flows(now);
        let route = lookup_route(&state.table, parsed.dst)?;
        if !state.installed_subnet(route) {
            return None;
        }
        let target = state
            .policy
            .subnet_target(parsed.dst, parsed.proto, parsed.dst_port)?;
        let previous = state.flow_bindings.get(&key);
        let mut new_binding = None;
        let binding: &ProviderBinding = if let Some(flow) = previous {
            if retry.is_some() {
                return None;
            }
            match self.grant_for(state, flow, route) {
                FlowGrant::Retire => {
                    if !state.flow_bindings.get_mut(&key).unwrap().retire(key.proto) {
                        state.remove_flow(key);
                        state.recovery.invalidate(key);
                    }
                    return None;
                }
                FlowGrant::Suspended => return None,
                FlowGrant::Usable => &flow.binding,
            }
        } else {
            if !can_initiate(parsed) || state.flow_bindings.len() >= MAX_CONNTRACK_FLOWS {
                return None;
            }
            let ready = {
                let peers = self.peers.read().unwrap();
                route
                    .providers
                    .iter()
                    .filter_map(|provider| {
                        let peer = state.policy.index.endpoint(provider.provider)?;
                        let session = peers.get(&peer)?;
                        (session.is_open()
                            && self.gate.member_contact_allowed(peer)
                            && state.policy.member(provider.provider)
                            && session.ready_offers.contains(&provider.offer_id)
                            && session.remote_handle(provider.offer_id).is_some())
                        .then_some(provider.offer_id)
                    })
                    .collect()
            };
            let Some(selected) = select_provider(state, &route.route_id, &ready) else {
                if retry.is_some() {
                    return None;
                }
                let preferred = preferred_provider(state, route);
                let provider = route
                    .providers
                    .iter()
                    .find(|p| Some(p.provider) == preferred)
                    .or_else(|| {
                        route
                            .providers
                            .iter()
                            .find(|p| p.provider != state.policy.access.local)
                    })?;
                let peer = state.policy.index.endpoint(provider.provider)?;
                if provider.provider == state.policy.access.local
                    || !state.policy.member(provider.provider)
                    || !self.gate.member_contact_allowed(peer)
                    || !state.policy.acl.allows_subnet(
                        provider.provider,
                        state.policy.access.local,
                        &route.route_id,
                        target,
                    )
                    || self.peers.read().unwrap().get(&peer).is_some_and(|s| {
                        s.remote_sequence != 0 && s.remote_handle(provider.offer_id).is_none()
                    })
                {
                    return None;
                }
                let offer = provider.offer_id;
                return self.wait_for_contact(state, peer, Some(offer), raw);
            };
            new_binding.insert(selected)
        };
        let peer = state.policy.index.endpoint(binding.provider)?;
        if retry.is_some_and(|identity| identity != (peer, Some(binding.offer_id)))
            || !state.policy.acl.allows_subnet(
                binding.provider,
                state.policy.access.local,
                &route.route_id,
                target,
            )
        {
            return None;
        }
        let prior = previous.map(|flow| flow.conntrack);
        let next = match prior {
            Some(flow) => flow.observe(parsed, raw, false, now),
            None => L3Flow::start(parsed, raw, now),
        };
        let Some(conntrack) = next else {
            if parsed.tcp_flags.is_some_and(|flags| flags & TCP_RST != 0)
                && let Some(flow) = prior
                && let Some(grant) = self.recovery_grant(state, binding.provider, binding.offer_id)
            {
                state.recovery.defer_abort(&flow, grant, raw, now);
            }
            return None;
        };
        if self
            .enqueue(
                peer,
                raw,
                epoch,
                Some((&state.policy, binding.offer_id, target)),
                None,
            )
            .is_err()
        {
            return None;
        }
        if !conntrack.alive(now) {
            state.recovery.invalidate(key);
            if let Some(flow) = prior
                && parsed.tcp_flags == Some(TCP_ACK)
                && let Some(grant) = self.recovery_grant(state, binding.provider, binding.offer_id)
            {
                state.recovery.remember_final_ack(&flow, grant, raw, now);
            }
            state.remove_flow(key);
        } else if let Some(binding) = new_binding {
            state.recovery.invalidate(key);
            state.flow_deadlines.insert((conntrack.deadline(), key));
            state.flow_bindings.insert(
                key,
                BoundFlow {
                    topology: state.table.topology_revision(),
                    binding,
                    conntrack,
                    retired: false,
                },
            );
        } else {
            state.update_flow(key, conntrack);
        }
        None
    }

    fn valid_outbound_source(&self, state: &State, src: IpAddr) -> bool {
        self.data_plane_running(state)
            && !state.table.overlaps_vip(src)
            && state
                .policy
                .vip(state.policy.access.local)
                .is_some_and(|vip| vip_matches(vip, src))
    }

    fn peer_is_connected(&self, peer: EndpointId) -> bool {
        self.peers
            .read()
            .unwrap()
            .get(&peer)
            .is_some_and(|session| session.is_open())
    }

    fn classify_inbound(
        &self,
        frame: &InboundFrame,
    ) -> Option<(Arc<dyn TunDriver>, Bytes, (IpAddr, IpAddr))> {
        let mut state = self.state.lock().unwrap();
        if !self.network_enabled(&state)
            || frame.epoch != self.policy_epoch.load(Ordering::Acquire)
            || frame.generation.is_cancelled()
            || !self.gate.member_contact_allowed(frame.peer)
        {
            return None;
        }
        let (sender, wire, connection) = {
            let peers = self.peers.read().unwrap();
            let session = peers.get(&frame.peer).filter(|session| {
                session.connection_stable_id == frame.stable_id && session.is_open()
            })?;
            let (wire, _) = session.receive_binding(&state, frame.handle)?;
            (session.peer_verifying_key, wire, session.connection.clone())
        };
        if !state.policy.member(sender) {
            return None;
        }

        let now = Instant::now();
        let assembled = state.reassembly.ingest_scoped_view(
            sender,
            wire.map(|b| b.offer_id),
            &frame.bytes,
            now,
        );
        self.arm_expiry(&mut state);
        let packet = match assembled.ok()?? {
            std::borrow::Cow::Borrowed(bytes) => frame.bytes.slice_ref(bytes),
            std::borrow::Cow::Owned(bytes) => Bytes::from(bytes),
        };
        // Checksum validation can run outside the policy/flow fence. A
        // concurrent withdrawal cancels this exact handle, including on reuse.
        drop(state);
        // The wire codec can carry more than the TUN MTU. Only inspect such
        // packets to generate a 4via6 translation error; never deliver them.
        let view = ValidatedPacket::parse(&packet, MAX_INNER_PACKET_BYTES).ok()?;
        let parsed = view.parsed();
        let addresses = (parsed.src, parsed.dst);
        let oversized = packet.len() > usize::from(VN_MTU);
        let mut state = self.state.lock().unwrap();
        if frame.generation.is_cancelled()
            || !self.network_enabled(&state)
            || !state.policy.member(sender)
            || !self.gate.member_contact_allowed(frame.peer)
            || !self
                .peers
                .read()
                .unwrap()
                .get(&frame.peer)
                .is_some_and(|session| {
                    session.connection_stable_id == frame.stable_id
                        && session.is_open()
                        && session.receive_binding(&state, frame.handle).is_some()
                })
        {
            self.stale_frames.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let local = state.policy.vip(state.policy.access.local)?;
        let sender_vip = state.policy.vip(sender)?;
        let source_is_vip =
            vip_matches(sender_vip, parsed.src) && !state.table.overlaps_vip(parsed.src);
        if vip_matches(local, parsed.dst) {
            if !state.ready || state.table.overlaps_vip(parsed.dst) {
                return None;
            }
            if oversized {
                return None;
            }
            // A LAN reply is the sole exception to exact peer-VIP sourcing.
            // Verify the live provider and exact outbound flow before delivery.
            if let Some(wire) = wire {
                if !self.accept_lan_return(&mut state, sender, wire, parsed, &packet) {
                    return None;
                }
                self.arm_expiry(&mut state);
                connection.record_vn_activity();
                return Some((state.running.as_ref()?.driver.clone(), packet, addresses));
            }
            if !source_is_vip || !state.installed_host(parsed.src) {
                self.spoofed_packets.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let State { policy, l1, .. } = &mut *state;
            let decision = l1.evaluate_inbound_directional(
                sender,
                parsed,
                |dir, proto, port| policy.acl.allows_l1(dir, sender, proto, port),
                frame.epoch,
                now,
            );
            if decision == FlowDecision::Deny {
                self.policy_drops.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            self.arm_expiry(&mut state);
            connection.record_vn_activity();
            return Some((state.running.as_ref()?.driver.clone(), packet, addresses));
        }
        if !source_is_vip {
            self.spoofed_packets.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if state.policy.index.peer(parsed.dst).is_some() {
            return None;
        }
        let wire = wire?;
        let (offer, dst_ipv4) = state.policy.provider_offer(wire.offer_id, parsed.dst)?;
        let approval = offer.approval.as_ref()?;
        if (wire.offer_id, wire.site_id) != (offer.offer_id, approval.site_id) {
            return None;
        }
        let target = (dst_ipv4, parsed.proto, parsed.dst_port);
        if !state.policy.acl.allows_subnet(
            state.policy.access.local,
            sender,
            &approval.route_id,
            target,
        ) {
            self.policy_drops.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let offer_id = offer.offer_id;
        if state.local_addresses().ipv4.is_none() {
            return None;
        }
        if !oversized && matches!(parsed.proto, VnProto::Tcp | VnProto::Udp) {
            let member_v4 = sender_vip.ipv4?;
            if state
                .exits
                .forward_validated(offer_id, sender, target, member_v4, &view)
                .is_ok()
            {
                connection.record_vn_activity();
            }
            return None;
        }
        if !state.exits.permits_target(offer_id, target) {
            return None;
        }
        let mut packet = packet.to_vec();
        let via6_peer_src = match parsed.src {
            IpAddr::V4(_) => None,
            IpAddr::V6(src) => {
                if oversized {
                    if let Some(icmp) = build_icmp_packet_too_big(&packet, parsed.dst, VN_MTU) {
                        let _ = self.enqueue(
                            frame.peer,
                            &icmp,
                            frame.epoch,
                            Some((&state.policy, offer_id, target)),
                            None,
                        );
                    }
                    return None;
                }
                match translate_via6_to_ipv4(&packet, &state.policy.pool, sender_vip.ipv4?) {
                    Ok((_, translated)) => packet = translated,
                    Err(PacketDropReason::PacketTooBig { mtu }) => {
                        if let Some(icmp) = build_icmp_packet_too_big(&packet, parsed.dst, mtu) {
                            let _ = self.enqueue(
                                frame.peer,
                                &icmp,
                                frame.epoch,
                                Some((&state.policy, offer_id, target)),
                                None,
                            );
                        }
                        return None;
                    }
                    Err(_) => return None,
                }
                Some(src)
            }
        };
        if oversized {
            return None;
        }
        decrement_ttl_or_hop_limit(&mut packet).ok()?;
        if state
            .exits
            .forward(offer_id, sender, target, via6_peer_src, &packet)
            .is_ok()
        {
            connection.record_vn_activity();
        }
        None
    }

    fn accept_lan_return(
        &self,
        state: &mut State,
        sender: VerifyingKey,
        wire: VnFlowBinding,
        packet: &ParsedPacket,
        raw: &[u8],
    ) -> bool {
        let now = state.l3_now();
        let Some(key) = return_tuple(packet) else {
            return false;
        };
        let Some(route) =
            lookup_route(&state.table, key.remote_ip).filter(|route| state.installed_subnet(route))
        else {
            return false;
        };
        if !state.flow_bindings.contains_key(&key) {
            // A duplicate FIN is control-only. Recheck the current route, ACL,
            // source, return handle and live peer before resending the saved ACK.
            if packet.tcp_flags == Some(TCP_FIN | TCP_ACK)
                && self.valid_outbound_source(state, key.local_ip)
                && route.site_id == wire.site_id
                && route
                    .providers
                    .iter()
                    .any(|p| p.provider == sender && p.offer_id == wire.offer_id)
                && let Some(grant) = self.recovery_grant(state, sender, wire.offer_id)
                && grant.local == wire.auth_epoch
                && let Some(ack) = state.recovery.duplicate_fin_ack(&grant, raw, now)
                && let Some(target) =
                    state
                        .policy
                        .subnet_target(key.remote_ip, key.proto, key.remote_port)
                && state.policy.acl.allows_subnet(
                    sender,
                    state.policy.access.local,
                    &route.route_id,
                    target,
                )
                && let Some(peer) = state.policy.index.endpoint(sender)
            {
                let _ = self.enqueue(
                    peer,
                    ack,
                    grant.epoch,
                    Some((&state.policy, wire.offer_id, target)),
                    None,
                );
            }
            return false;
        }
        let Some(flow) = state.flow_bindings.get(&key).filter(|flow| {
            flow.binding.provider == sender
                && match packet.src {
                    IpAddr::V4(ip) => {
                        flow.binding.mode == RouteMode::BareIpv4
                            && flow.binding.prefix.contains_unicast_host(ip)
                    }
                    IpAddr::V6(ip) => {
                        flow.binding.mode == RouteMode::Via6
                            && decode_via6(&state.policy.pool, ip).is_some_and(|(site, addr)| {
                                site == flow.binding.site_id
                                    && flow.binding.prefix.contains_unicast_host(addr)
                            })
                    }
                }
                && (flow.binding.offer_id, flow.binding.site_id) == (wire.offer_id, wire.site_id)
                && flow.conntrack.alive(now)
                && self.grant_for(state, flow, route) == FlowGrant::Usable
        }) else {
            return false;
        };
        let Some(next) = flow.conntrack.observe(packet, raw, true, now) else {
            return false;
        };
        if next.alive(now) {
            state.update_flow(key, next);
            if state.recovery.next_deadline().is_some()
                && packet.tcp_flags.is_some_and(|flags| flags & TCP_ACK != 0)
                && let Some(grant) = self.recovery_grant(state, sender, wire.offer_id)
                && let Some(abort) = state.recovery.take_abort(key, &grant, &next, now)
                && let Ok(reset) = parse_unicast_l3_packet(&abort)
            {
                self.submit_outbound(state, &reset, &abort, None);
                if !state.flow_bindings.contains_key(&key) {
                    return false;
                }
            }
        } else {
            state.remove_flow(key);
            state.recovery.invalidate(key);
        }
        true
    }

    fn handle_lan_reply(&self, reply: &LanReplyPacket) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        let meta = &reply.meta;
        if !self.network_enabled(&state)
            || state.local_addresses().ipv4.is_none()
            || !state.exits.accepts_reply(meta)
            || !state.matches_host_offer(meta)
            || !state.policy.member(meta.peer)
            || !state.policy.acl.allows_subnet(
                state.policy.access.local,
                meta.peer,
                &meta.route_id,
                (meta.dst_ipv4, meta.proto, meta.dst_port),
            )
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let Some(peer) = state
            .policy
            .index
            .endpoint(meta.peer)
            .filter(|id| self.gate.member_contact_allowed(*id))
        else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        self.enqueue(
            peer,
            &reply.inner_ip_packet,
            self.policy_epoch.load(Ordering::Acquire),
            Some((
                &state.policy,
                meta.offer_id,
                (meta.dst_ipv4, meta.proto, meta.dst_port),
            )),
            None,
        )
    }
}

struct TcpSink(Weak<NativeVirtualNetwork>);

impl lan_forward::TcpDownstream for TcpSink {
    fn datagram_budget(&self, meta: &SnatFlowMeta) -> usize {
        let Some(vn) = self.0.upgrade() else { return 0 };
        let state = vn.state.lock().unwrap();
        let Some(peer) = state.policy.index.endpoint(meta.peer) else {
            return 0;
        };
        vn.peers
            .read()
            .unwrap()
            .get(&peer)
            .and_then(|session| session.scheduler.max_datagram_size())
            .unwrap_or(0)
    }

    fn try_enqueue(&self, reply: &LanReplyPacket) -> io::Result<()> {
        self.0
            .upgrade()
            .ok_or(io::ErrorKind::NotConnected)?
            .handle_lan_reply(reply)
    }
}

fn lookup_route(table: &SubnetRoutingTable, ip: IpAddr) -> Option<&LogicalSubnetRoute> {
    match ip {
        IpAddr::V4(ip) => table.lookup_ipv4_destination(ip),
        IpAddr::V6(ip) => table.lookup_via6_destination(ip).map(|(route, _)| route),
    }
}

fn preferred_provider(state: &State, route: &LogicalSubnetRoute) -> Option<VerifyingKey> {
    state
        .settings
        .accepted_routes
        .get(&route.route_id)?
        .preferred_provider
        .filter(|key| {
            route
                .providers
                .iter()
                .any(|provider| provider.provider == *key)
        })
}

fn select_provider(
    state: &State,
    route_id: &str,
    ready_offers: &BTreeSet<Hash>,
) -> Option<ProviderBinding> {
    let route = state.table.route(route_id)?;
    if let Some(peer) = preferred_provider(state, route) {
        let preferred = route
            .providers
            .iter()
            .filter(|p| p.provider == peer && ready_offers.contains(&p.offer_id))
            .map(|p| p.offer_id)
            .collect();
        if let Some(binding) = state
            .table
            .select_provider_for_new_flow(route_id, &preferred)
        {
            return Some(binding);
        }
    }
    state
        .table
        .select_provider_for_new_flow(route_id, ready_offers)
}

fn outbound_tuple(packet: &ParsedPacket) -> Option<FlowTuple> {
    if packet.icmp_is_error || (packet.proto == VnProto::Icmp && !packet.is_echo_request()) {
        return None;
    }
    Some(FlowTuple {
        local_ip: packet.src,
        local_port: packet.src_port,
        remote_ip: packet.dst,
        remote_port: packet.dst_port,
        proto: packet.proto,
        icmp_id: packet.icmp_id,
    })
}

fn return_tuple(packet: &ParsedPacket) -> Option<FlowTuple> {
    if packet.icmp_is_error {
        let quote = packet.icmp_embedded_5tuple?;
        return Some(FlowTuple {
            local_ip: quote.src,
            local_port: quote.src_port,
            remote_ip: quote.dst,
            remote_port: quote.dst_port,
            proto: quote.proto,
            icmp_id: quote.icmp_id,
        });
    }
    Some(FlowTuple {
        local_ip: packet.dst,
        local_port: packet.dst_port,
        remote_ip: packet.src,
        remote_port: packet.src_port,
        proto: packet.proto,
        icmp_id: packet.icmp_id,
    })
}

fn can_initiate(packet: &ParsedPacket) -> bool {
    match packet.proto {
        VnProto::Tcp => packet
            .tcp_flags
            .is_some_and(|flags| flags & (TCP_SYN | TCP_ACK | TCP_FIN | TCP_RST) == TCP_SYN),
        VnProto::Udp => true,
        VnProto::Icmp => packet.is_echo_request(),
    }
}

impl NativeVirtualNetwork {
    pub(crate) fn reject_guest(&self) -> Result<(), VirtualNetworkError> {
        if self.state.lock().unwrap().policy.guest {
            return Err(VirtualNetworkError::Guest);
        }
        Ok(())
    }

    fn require_member(&self, state: &State) -> Result<(), ClientError> {
        if state.policy.guest {
            return Err(VirtualNetworkError::Guest.into());
        }
        if self.stop.is_cancelled()
            || !state.policy.active
            || !state
                .policy
                .local_endpoint
                .is_some_and(|id| self.gate.member_contact_allowed(id))
        {
            return Err(VirtualNetworkError::MembershipRequired.into());
        }
        Ok(())
    }

    fn policy_commits(&self) -> Result<Arc<PolicyCommits>, ClientError> {
        self.control
            .get()
            .ok_or("virtual network control is not ready")?
            .policy
            .upgrade()
            .ok_or_else(|| "native client closed".into())
    }

    async fn set_settings(
        &self,
        edit: impl FnOnce(&State, &mut LocalSettings) -> Result<bool, ClientError>,
    ) -> Result<bool, ClientError> {
        let mut changed = false;
        self.policy_commits()?
            .commit_virtual_network_settings(|| {
                let state = self.state.lock().unwrap();
                let mut settings = state.settings.clone();
                changed = edit(&state, &mut settings)?;
                if !changed {
                    return Ok(None);
                }
                // The policy writer serializes durable settings. Do not capture
                // the packet lock or restore transient pins revoked during I/O.
                let revision = state.config_revision;
                let durable = settings.durable();
                drop(state);
                Ok(Some(LocalPolicyEdit::virtual_network(durable, move || {
                    let mut state = self.state.lock().unwrap();
                    if revision != state.config_revision {
                        settings.offer_interfaces = state.settings.offer_interfaces.clone();
                    }
                    self.apply_settings(&mut state, settings);
                })))
            })
            .await?;
        Ok(changed)
    }

    fn apply_settings(&self, state: &mut State, settings: LocalSettings) {
        let old_routes = tun_routes(state);
        let installed = consumer_bindings(state);
        if state.settings.accepted_routes != settings.accepted_routes {
            state
                .first_sends
                .retain(|_, pending| pending.offer.is_none());
        }
        let enabling_changed = settings.enabled != state.settings.enabled;
        state.settings = settings;
        if enabling_changed {
            self.advance_epoch(state);
        }
        if !self.network_enabled(state) {
            state.stop_data_plane();
        }
        let online = self.ready_offers(state);
        state.rebuild_routes(&online);
        let retired = retired_offers(&installed, &consumer_bindings(state));
        if !enabling_changed {
            self.revoke_sessions(state, |_| {
                RevocationScope::withdrawn(retired.iter().copied())
            });
        }
        if enabling_changed || old_routes != tun_routes(state) {
            state.ready &= !enabling_changed;
            state.keep_installed_paths_ready();
            state.advance_config();
            state.last_error = None;
        }
        self.purge_dead_bindings(state);
        self.reconcile_wake.notify_one();
    }

    fn data_plane_running(&self, state: &State) -> bool {
        state.ready
            && self.network_enabled(state)
            && state
                .running
                .as_ref()
                .is_some_and(|tun| !tun.cancel.is_cancelled() && tun.driver.is_active())
    }

    pub(crate) fn is_running(&self) -> bool {
        self.data_plane_running(&self.state.lock().unwrap())
    }

    pub fn status(&self) -> VirtualNetworkStatusDto {
        let mut state = self.state.lock().unwrap();
        let grants = self.consumer_grants(&state);
        let support = self.platform_support(&mut state);
        let local = state.policy.access.local;
        let addresses = state.local_addresses();
        let running = self.data_plane_running(&state);
        let (overlay_probe_state, overlays) = self.overlay_snapshot(&mut state, running);
        let vip = state
            .policy
            .assignments
            .get(&local)
            .filter(|_| state.policy.active);
        let peers = state
            .policy
            .assignments
            .values()
            .filter(|vip| state.policy.active && vip.peer != local)
            .map(|vip| PeerVirtualIpDto {
                peer: key_id(vip.peer),
                alias: state
                    .policy
                    .names
                    .name(vip.peer)
                    .map_or_else(|| vip.peer.to_string(), str::to_owned),
                ipv4: vip
                    .ipv4
                    .filter(|ip| running && state.installed_host((*ip).into()))
                    .map(|ip| ip.to_string()),
                ipv6: vip
                    .ipv6
                    .filter(|ip| running && state.installed_host((*ip).into()))
                    .map(|ip| ip.to_string()),
                conflict_unresolved: vip.conflict_unresolved
                    || vip
                        .ipv4
                        .is_some_and(|ip| state.table.overlaps_vip(ip.into()))
                    || vip
                        .ipv6
                        .is_some_and(|ip| state.table.overlaps_vip(ip.into())),
                online: state
                    .policy
                    .index
                    .endpoint(vip.peer)
                    .is_some_and(|id| self.peer_is_connected(id)),
            })
            .collect();
        let local_conflict_unresolved = vip.is_some_and(|vip| {
            vip.conflict_unresolved || vip.ipv4 != addresses.ipv4 || vip.ipv6 != addresses.ipv6
        });
        let pool = state.policy.pool;
        let l1_flows = state.l1.active_count(Instant::now());
        let now = state.l3_now();
        state.expire_flows(now);
        let bound_flows = state
            .flow_bindings
            .iter()
            .filter(|(key, flow)| grants.classify(&state.table, key, flow) != FlowGrant::Retire)
            .count();
        let can_manage_local = self.require_member(&state).is_ok();
        VirtualNetworkStatusDto {
            supported: support.supported,
            unsupported_reason: support.reason.or_else(|| state.last_error.clone()),
            enabled: state.settings.enabled,
            running,
            interface_name: state
                .running
                .as_ref()
                .filter(|_| running)
                .map(|tun| tun.driver.identity().name)
                .filter(|name| !name.is_empty()),
            mtu: VN_MTU,
            pool: VirtualNetworkPoolDto {
                ipv4_cidr: pool.ipv4.to_string(),
                ipv6_ula_cidr: pool.ipv6_ula.to_string(),
                is_custom: pool != VirtualNetworkPool::for_anchor(&self.anchor),
            },
            local_ipv4: addresses
                .ipv4
                .filter(|_| state.policy.active)
                .map(|ip| ip.to_string()),
            local_ipv6: addresses
                .ipv6
                .filter(|_| state.policy.active)
                .map(|ip| ip.to_string()),
            local_conflict_unresolved,
            peers,
            routes: self.route_views(&state, &grants.ready, support.supported),
            local_physical_subnets: state
                .exits
                .advertisable_prefixes(pool)
                .into_iter()
                .collect(),
            active_conntrack_flows: l1_flows + bound_flows,
            active_snat_flows: state.exits.active_flow_count(),
            can_edit_pool: can_manage_local && state.policy.can_edit_pool,
            can_manage_routes: can_manage_local,
            guarantees_physical_precedence: state.guarantees_physical_precedence,
            overlay_probe_state,
            pool_overlay_warnings: pool_overlay_warnings(&pool, &overlays),
            can_manage_local,
            can_manage_pool: can_manage_local && state.policy.can_edit_pool,
            can_approve_routes: can_manage_local && state.policy.can_manage_remote,
            can_edit_remote_acl: can_manage_local && state.policy.can_manage_remote,
        }
    }

    #[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
    pub(crate) fn android_runtime_status(&self) -> VirtualNetworkRuntimeDto {
        let mut state = self.state.lock().unwrap();
        let supported = self.platform_support(&mut state).supported;
        let running = self.data_plane_running(&state);
        let revoked = state.vpn_revoked();
        let usable = state.local_addresses();
        let assigned = state.policy.local_addresses();
        let unresolved_conflict = state
            .policy
            .assignments
            .get(&state.policy.access.local)
            .is_some_and(|assignment| assignment.conflict_unresolved);
        // The runtime needs no offer DTOs, names or provider selection.
        let routes = Self::route_groups(&state)
            .into_keys()
            .map(|id| {
                let route = state.table.route(&id);
                let accepted = state.settings.accepted_routes.get(&id).filter(|choice| {
                    route.is_some_and(|route| {
                        choice.routing_choice().accepts(route.prefix, route.site_id)
                    })
                });
                let via6 = accepted.is_some_and(|choice| choice.mode == SubnetAcceptMode::Via6);
                let reason = match route.map(|r| r.status) {
                    _ if !supported => Some(SubnetRouteBlockReason::UnsupportedPlatform),
                    Some(RouteStatus::Blocked(reason)) => Some(reason),
                    _ => None,
                };
                let availability = project_subnet_installability(
                    accepted.is_some(),
                    state.settings.enabled,
                    revoked,
                    reason,
                    via6,
                    unresolved_conflict,
                    &assigned,
                    &usable,
                    running && route.is_some_and(|r| state.installed_subnet(r)),
                );
                (id, availability)
            })
            .collect();
        VirtualNetworkRuntimeDto {
            running,
            authorization_state: if revoked {
                VpnAuthorizationState::Revoked
            } else {
                VpnAuthorizationState::NoRevocation
            },
            routes,
        }
    }

    fn platform_support(&self, state: &mut State) -> tun::PlatformTunSupport {
        if let Err(error) = state.require_host() {
            return tun::PlatformTunSupport {
                supported: false,
                reason: Some(error.to_string()),
            };
        }
        #[cfg(any(test, feature = "miocube-test-hooks"))]
        if state.test_tun.is_some() || state.running.as_ref().is_some_and(|tun| tun.injected) {
            return tun::PlatformTunSupport {
                supported: true,
                reason: None,
            };
        }
        if state
            .running
            .as_ref()
            .is_some_and(|tun| !tun.cancel.is_cancelled())
        {
            return tun::PlatformTunSupport {
                supported: true,
                reason: None,
            };
        }
        let mode = state.service_mode;
        let cached = state.support.as_ref().filter(|(old, _, _)| *old == mode);
        if !state.support_pending
            && !self.stop.is_cancelled()
            && cached.is_none_or(|(_, at, _)| at.elapsed() >= Duration::from_secs(60))
        {
            state.support_pending = true;
            let shared = self.state.clone();
            self.tasks.spawn_blocking(move || {
                let support = tun::platform_tun_support(mode);
                let mut state = shared.lock().unwrap();
                state.support_pending = false;
                if state.service_mode == mode {
                    state.support = Some((mode, Instant::now(), support));
                }
            });
        }
        cached
            .map(|(_, _, support)| support.clone())
            .unwrap_or_else(|| tun::PlatformTunSupport {
                supported: false,
                reason: Some("TUN support check pending".into()),
            })
    }

    /// Serialize notification acceptance and the durable edit with apply_config.
    /// A revoke or host stop can invalidate the packet lease independently.
    #[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
    pub async fn disable_if_android_lease_matches(
        self: &Arc<Self>,
        generation: u64,
    ) -> Result<(), ClientError> {
        let changed = {
            let _setup = self.reconcile_lock.lock().await;
            self.set_settings(|state, settings| {
                if !self.network_enabled(state)
                    || state.vpn_revoked()
                    || !state.running.as_ref().is_some_and(|tun| {
                        tun.applied.active
                            && tun.applied.lease_generation == Some(generation)
                            && !tun.cancel.is_cancelled()
                            && tun.driver.is_active()
                    })
                {
                    return Ok(false);
                }
                settings.enabled = false;
                Ok(true)
            })
            .await?
        };
        if changed {
            self.finish_disable().await?;
        }
        Ok(())
    }

    pub async fn set_enabled(
        self: &Arc<Self>,
        enabled: bool,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.set_settings(|state, settings| {
            if enabled {
                self.require_member(state)?;
                state.require_host()?;
            }
            let changed = settings.enabled != enabled;
            settings.enabled = enabled;
            Ok(changed)
        })
        .await?;
        // An explicit enable also retries a previous OS open error.
        if enabled {
            {
                let mut state = self.state.lock().unwrap();
                if state.last_error.take().is_some() {
                    state.advance_config();
                }
            }
            self.finish_policy_edit(None).await?;
        } else {
            self.finish_disable().await?;
        }
        Ok(self.status())
    }

    async fn finish_disable(self: &Arc<Self>) -> Result<(), ClientError> {
        let result = self.finish_policy_edit(None).await;
        #[cfg(any(target_os = "android", feature = "miocube-test-hooks"))]
        {
            // A revoke can race retirement. Never clear a later enable's revocation.
            let mut state = self.state.lock().unwrap();
            if !state.settings.enabled {
                state.set_vpn_revoked(false);
            }
        }
        result
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub fn observe_test_vn_send(
        &self,
        peer: EndpointId,
        budget: usize,
    ) -> Option<impl Fn() -> u64 + use<>> {
        let peers = self.peers.read().unwrap();
        let scheduler = &peers.get(&peer)?.scheduler;
        Some(scheduler.observe_test_send::<VnSendTag>(budget))
    }

    /// Make the next open possible without clearing the failure or triggering a retry.
    #[cfg(test)]
    pub(crate) fn stage_test_tun_for_retry(&self, driver: Arc<tun::InMemoryTun>) {
        let mut state = self.state.lock().unwrap();
        assert!(state.running.is_none() && state.last_error.is_some());
        state.exits.use_memory(driver.interfaces(), false);
        state.test_tun = Some(driver);
    }

    #[cfg(any(test, feature = "miocube-test-hooks"))]
    pub async fn install_test_tun(
        self: &Arc<Self>,
        tun: Arc<dyn tun::TestTun>,
        allow_loopback_lan: bool,
    ) {
        {
            let mut state = self.state.lock().unwrap();
            if self.stop.is_cancelled() {
                return;
            }
            self.retire_consumer(&mut state);
            state
                .exits
                .use_memory(tun.simulated_host().interfaces(), allow_loopback_lan);
            state.test_tun = Some(tun);
            state.advance_config();
            state.last_error = None;
        }
        if let Err(error) = self.reconcile_after_update().await {
            tracing::warn!(%error, "could not configure test TUN");
        }
    }

    async fn mutate_access<T>(
        self: &Arc<Self>,
        edit: impl FnOnce(
            &NativeNetwork,
            &ServiceAccess,
        ) -> Result<(Vec<ServiceAction>, T), ClientError>,
    ) -> Result<(T, Option<Hash>), ClientError> {
        ACCESS_EDIT.scope((), self.mutate_ledger(edit)).await
    }

    async fn mutate_ledger<T>(
        self: &Arc<Self>,
        edit: impl FnOnce(
            &NativeNetwork,
            &ServiceAccess,
        ) -> Result<(Vec<ServiceAction>, T), ClientError>,
    ) -> Result<(T, Option<Hash>), ClientError> {
        self.mutate_ledger_with_settings(edit, |_, _| Ok(None))
            .await
    }

    async fn mutate_ledger_with_settings<'a, T>(
        self: &Arc<Self>,
        edit: impl FnOnce(
            &NativeNetwork,
            &ServiceAccess,
        ) -> Result<(Vec<ServiceAction>, T), ClientError>,
        prepare_local: impl FnOnce(&T, Option<Hash>) -> Result<Option<LocalPolicyEdit<'a>>, ClientError>,
    ) -> Result<(T, Option<Hash>), ClientError> {
        self.policy_commits()?
            .commit_virtual_network(self, edit, prepare_local)
            .await
    }

    pub(crate) fn require_policy_editor(
        &self,
        node: &NativeNetwork,
        access: &ServiceAccess,
        guest: bool,
    ) -> Result<(), ClientError> {
        if guest {
            return Err(VirtualNetworkError::Guest.into());
        }
        if self.stop.is_cancelled() || node.membership_ended() || !access.member(access.local) {
            return Err(VirtualNetworkError::MembershipRequired.into());
        }
        Ok(())
    }

    pub(crate) async fn finish_policy_edit(
        self: &Arc<Self>,
        revision: Option<Hash>,
    ) -> Result<(), ClientError> {
        // notify_policy_changed has already retired the affected sessions,
        // grants and flows. The lifecycle worker removes obsolete OS routes.
        if ACCESS_EDIT.try_with(|_| ()).is_ok() {
            return Ok(());
        }
        match (self.reconcile_after_update().await, revision) {
            (Err(source), Some(revision)) => {
                Err(CommittedPolicyApplyError { revision, source }.into())
            }
            (Err(source), None) => Err(ApplyPending {
                context: "virtual network settings saved; local TUN setup failed",
                source,
            }
            .into()),
            (Ok(()), _) => Ok(()),
        }
    }

    pub async fn set_pool(
        self: &Arc<Self>,
        ipv4_cidr: String,
        ipv6_ula: Option<String>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        let ipv4 = ipv4_cidr.parse()?;
        let ipv6_ula = ipv6_ula.map(|prefix| prefix.parse()).transpose()?;
        self.mutate_ledger(|node, access| {
            require_route_admin(access)?;
            // Possession of a verified genesis credential is required even for a no-op.
            let _ = node.saved_genesis_credential().map_err(|error| {
                use crate::native_network::NodeError;
                match error {
                    NodeError::InvalidCredential | NodeError::InvalidData => {
                        VirtualNetworkError::GenesisCustodyRequired.into()
                    }
                    NodeError::Io(ref io) if io.kind() == io::ErrorKind::NotFound => {
                        VirtualNetworkError::GenesisCustodyRequired.into()
                    }
                    other => ClientError::from(other),
                }
            })?;
            let pool = access.ledger.virtual_network_pool();
            let ipv6_ula = ipv6_ula.unwrap_or(pool.ipv6_ula);
            VirtualNetworkPool { ipv4, ipv6_ula }.validate()?;
            let actions = if (ipv4, ipv6_ula) == (pool.ipv4, pool.ipv6_ula) {
                Vec::new()
            } else {
                vec![ServiceAction::SetVirtualNetworkPool { ipv4, ipv6_ula }]
            };
            Ok((actions, ()))
        })
        .await?;
        Ok(self.status())
    }

    pub async fn claim_conflict_ip(
        self: &Arc<Self>,
        ipv4: Option<Ipv4Addr>,
        ipv6: Option<Ipv6Addr>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        self.mutate_ledger(|node, access| {
            let members: Vec<_> = access.auth.nodes().into_iter().map(|(key, _)| key).collect();
            let pool = access.ledger.virtual_network_pool();
            let claims = access.ledger.virtual_ip_conflict_claims();
            let assignments = resolve_network_vips(&node.anchor, &pool, &members, &claims);
            if !assignments.get(&access.local).is_some_and(|vip| vip.conflict_unresolved) {
                return Err("there is no unresolved local virtual IP conflict".into());
            }
            let mut claim = suggest_conflict_claim(&node.anchor, &pool, &members, &claims, access.local)
                .ok_or("no available virtual IP assignment")?;
            if ipv4.is_some() || ipv6.is_some() {
                // A claim signs a derivation salt, never an arbitrary address.
                // Bound the search for caller-specified, non-derived addresses.
                claim.salt = (0..=u16::MAX as u32).find(|salt| {
                    let (v4, v6) = derive_raw_vips(&node.anchor, &pool, access.local, *salt);
                    if !ipv4.is_none_or(|ip| ip == v4) || !ipv6.is_none_or(|ip| ip == v6) {
                        return false;
                    }
                    !members.iter().copied().filter(|key| *key != access.local).any(|key| {
                        let other_salt = claims.get(&key).map_or(0, |claim| claim.salt);
                        let (other_v4, other_v6) = derive_raw_vips(&node.anchor, &pool, key, other_salt);
                        v4 == other_v4 || v6 == other_v6
                    })
                }).ok_or("requested virtual IPs do not match an available derivation; omit them to assign automatically")?;
            }
            Ok((vec![ServiceAction::ClaimVirtualIpConflict { peer: access.local, salt: claim.salt }], ()))
        }).await?;
        Ok(self.status())
    }

    pub(crate) async fn claim_ip_salt(
        self: &Arc<Self>,
        ipv4_salt: Option<u32>,
        ipv6_salt: Option<u32>,
    ) -> Result<VirtualNetworkStatusDto, ClientError> {
        let salt = match (ipv4_salt, ipv6_salt) {
            (Some(a), Some(b)) if a != b => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the signed claim has one salt; IPv4 and IPv6 salts must match",
                )
                .into());
            }
            (Some(salt), _) | (_, Some(salt)) => salt,
            (None, None) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "specify an IPv4 or IPv6 salt",
                )
                .into());
            }
        };
        self.mutate_ledger(|_, access| {
            Ok((
                vec![ServiceAction::ClaimVirtualIpConflict {
                    peer: access.local,
                    salt,
                }],
                (),
            ))
        })
        .await?;
        Ok(self.status())
    }

    pub fn list_routes(&self) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        let mut state = self.state.lock().unwrap();
        let supported = self.platform_support(&mut state).supported;
        let online = self.ready_offers(&state);
        Ok(self.route_views(&state, &online, supported))
    }

    pub async fn advertise_route(
        self: &Arc<Self>,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        Ok(self
            .advertise_route_ex(cidr, label, route_id, None)
            .await?
            .1)
    }

    pub(crate) async fn advertise_route_ex(
        self: &Arc<Self>,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
        backup_for_route_id: Option<String>,
    ) -> Result<([u8; 32], SubnetRouteViewDto), ClientError> {
        let offer_id = self
            .advertise_offer(cidr, label, route_id, backup_for_route_id)
            .await?;
        let view = self
            .list_routes()?
            .into_iter()
            .find(|route| route.offers.iter().any(|offer| offer.offer_id == offer_id))
            .ok_or("advertised subnet offer not found")?;
        Ok((*offer_id.as_bytes(), view))
    }

    pub(crate) async fn advertise_offer(
        self: &Arc<Self>,
        cidr: String,
        label: Option<String>,
        route_id: Option<String>,
        backup_for_route_id: Option<String>,
    ) -> Result<DigestId, ClientError> {
        self.state.lock().unwrap().exits.ensure_supported()?;
        let prefix: Ipv4Cidr = cidr
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if !validate_subnet_offer_fields(
            prefix,
            route_id.as_deref(),
            backup_for_route_id.as_deref(),
            label.as_deref(),
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid subnet offer prefix, site label, backup target or label",
            )
            .into());
        }
        let matching_offer = |local, offers: &[SubnetOfferRecord]| {
            offers
                .iter()
                .find(|offer| {
                    !offer.withdrawn
                        && offer.provider == local
                        && offer.prefix == prefix
                        && offer.site_label == route_id
                        && offer.backup_for_route_id == backup_for_route_id
                        && offer.label == label
                })
                .map(|offer| offer.offer_id)
        };
        // Do the live physical check before taking the policy writer/node.
        // Desktop pins survive restarts. On Android this explicit local
        // operation is also the only way to confirm a replacement Network.
        let (probe, expected, binding) = loop {
            let (probe, provider, expected, pin) = {
                let state = self.state.lock().unwrap();
                self.require_member(&state)?;
                if !self.network_enabled(&state) {
                    return Err(
                        "enable virtual networking before advertising a local subnet".into(),
                    );
                }
                let expected = matching_offer(state.policy.access.local, &state.policy.offers);
                #[cfg(target_os = "android")]
                let pin = {
                    if !self.data_plane_running(&state) || state.local_addresses().ipv4.is_none() {
                        return Err("请先启用 VPN 并取得本机 IPv4 虚拟地址".into());
                    }
                    // Capture the selection before leaving the caller. A retry
                    // must never turn this click into consent for a new Network.
                    Some(state.exits.confirmation(prefix, state.policy.pool)?)
                };
                #[cfg(not(target_os = "android"))]
                let pin = expected
                    .and_then(|id| state.settings.offer_interfaces.get(&id.to_hex()))
                    .filter(|pin| pin.android.is_none())
                    .cloned();
                (state.probe(), state.exits.provider(), expected, pin)
            };
            #[cfg(target_os = "android")]
            let selection = pin.clone();
            let result = probe
                .run(move || provider.publication_pin(prefix, pin.as_ref()))
                .await;
            let state = self.state.lock().unwrap();
            if !probe.same_config(&state) || (cfg!(target_os = "android") && !probe.current(&state))
            {
                return Err(
                    VirtualNetworkError::Conflict("network changed during subnet probe").into(),
                );
            }
            // Desktop roaming can overtake a read even on an unchanged
            // configuration. Resample before entering the writer.
            if let Some(binding) = result
                && probe.current(&state)
            {
                #[cfg(target_os = "android")]
                if let (Some(pin), Err(error)) = (selection, &binding) {
                    let mut state = state;
                    let delta = state.exits.retire_matching(|binding| binding == &pin);
                    if delta.requires_revocation() {
                        let offers = state.policy.host_offers();
                        self.revoke_sessions(&mut state, |_| delta.session_changes(&offers));
                    }
                    state.exits.failure = Some(error.to_string());
                    state.advance_config();
                    self.schedule_exit_probe(&mut state);
                }
                break (probe, expected, binding?);
            }
        };
        let (existing, published) = self
            .mutate_ledger_with_settings(
                |_, access| {
                    let current = matching_offer(access.local, &access.ledger.subnet_offers());
                    if current != expected {
                        return Err(VirtualNetworkError::Conflict(
                            "subnet offer changed during probe",
                        )
                        .into());
                    }
                    if current.is_some() {
                        return Ok((Vec::new(), current));
                    }
                    Ok((
                        vec![ServiceAction::AdvertiseSubnetOffer {
                            provider: access.local,
                            prefix,
                            site_label: route_id.clone(),
                            backup_for_route_id: backup_for_route_id.clone(),
                            priority: 100,
                            label: label.clone(),
                        }],
                        None,
                    ))
                },
                |existing, published| {
                    let offer_id = (*existing)
                        .or(published)
                        .ok_or("advertised subnet offer not found")?;
                    self.prepare_offer_pin(offer_id, &probe, binding)
                },
            )
            .await?;
        Ok(digest_id(
            existing
                .or(published)
                .ok_or("advertised subnet offer not found")?,
        ))
    }

    fn prepare_offer_pin(
        &self,
        offer_id: Hash,
        probe: &host_inventory::Probe,
        binding: LanInterfaceBinding,
    ) -> Result<Option<LocalPolicyEdit<'_>>, ClientError> {
        let state = self.state.lock().unwrap();
        if !probe.current(&state) {
            return Err(
                VirtualNetworkError::Conflict("network changed during subnet probe").into(),
            );
        }
        if !self.network_enabled(&state) {
            return Err("enable virtual networking before advertising a local subnet".into());
        }
        let key = offer_id.to_hex();
        #[cfg(target_os = "android")]
        if !tun::android::current_binding(&binding, None) {
            return Err(VirtualNetworkError::Conflict("Wi-Fi 已变更，请重新确认网段").into());
        }
        if let Some(existing) = state.settings.offer_interfaces.get(&key) {
            if existing == &binding {
                return Ok(None);
            }
            if binding.android.is_none() {
                return Err(
                    VirtualNetworkError::Conflict("subnet pin changed during probe").into(),
                );
            }
        }
        let mut settings = state.settings.clone();
        settings
            .offer_interfaces
            .insert(key.clone(), binding.clone());
        let revision = state.config_revision;
        drop(state);
        Ok(Some(LocalPolicyEdit::virtual_network(
            settings.durable(),
            move || {
                let mut state = self.state.lock().unwrap();
                // Desktop pins describe durable intent, not availability.
                // Only the next fresh probe may create a lease. Android pins
                // are volatile and cannot survive invalidation during staging.
                #[cfg(target_os = "android")]
                if revision != state.config_revision
                    || !self.network_enabled(&state)
                    || !tun::android::current_binding(&binding, None)
                {
                    return;
                }
                #[cfg(not(target_os = "android"))]
                let _ = revision;
                state.settings.offer_interfaces.insert(key, binding);
                #[cfg(target_os = "android")]
                {
                    state.exits.failure = None;
                }
                state.advance_config();
                self.reconcile_wake.notify_one();
            },
        )))
    }

    pub async fn withdraw_route(
        self: &Arc<Self>,
        route_id: String,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        let provider = self.state.lock().unwrap().policy.access.local;
        self.withdraw_offer(SubnetOfferTarget::Route {
            id: &route_id,
            provider,
        })
        .await?;
        self.list_routes()
    }

    pub(crate) async fn withdraw_offer(
        self: &Arc<Self>,
        target: SubnetOfferTarget<'_>,
    ) -> Result<(), ClientError> {
        self.mutate_access(|_, access| {
            let offers = access.ledger.subnet_offers();
            let offer = target.find(&offers)?;
            if offer.provider != access.local && require_route_admin(access).is_err() {
                return Err(VirtualNetworkError::NotOfferProvider.into());
            }
            let actions = if offer.withdrawn {
                Vec::new()
            } else {
                vec![ServiceAction::WithdrawSubnetOffer {
                    provider: offer.provider,
                    offer_id: offer.offer_id,
                }]
            };
            Ok((actions, ()))
        })
        .await?;
        Ok(())
    }

    pub async fn approve_route(
        self: &Arc<Self>,
        route_id: String,
        provider: VerifyingKey,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        let (logical_id, _) = self
            .approve_offer(
                SubnetOfferTarget::Route {
                    id: &route_id,
                    provider,
                },
                None,
                None,
            )
            .await?;
        self.route_view(&logical_id)
    }

    pub(crate) async fn approve_offer(
        self: &Arc<Self>,
        target: SubnetOfferTarget<'_>,
        approve_as_backup_for: Option<&str>,
        priority: Option<u16>,
    ) -> Result<(String, u32), ClientError> {
        let (approved, _) = self
            .mutate_ledger(|node, access| {
                let offers = access.ledger.subnet_offers();
                let offer = target.find(&offers)?;
                require_route_admin(access)?;
                let route_id = approve_as_backup_for;
                if route_id.is_some_and(|id| !valid_route_id(id))
                    || route_id != offer.backup_for_route_id.as_deref()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "approval backup target must match the advertised request",
                    )
                    .into());
                }
                if offer.withdrawn {
                    return Err(VirtualNetworkError::Conflict(
                        "cannot approve a withdrawn subnet offer",
                    )
                    .into());
                }
                if let Some(approval) = &offer.approval
                    && route_id.is_none_or(|id| id == approval.route_id)
                    && priority.is_none_or(|priority| priority == approval.priority)
                {
                    return Ok((Vec::new(), (approval.route_id.clone(), approval.site_id)));
                }
                let logical_id = route_id.map_or_else(|| offer_route_id(offer), str::to_owned);
                let existing = offers
                    .iter()
                    .filter_map(|offer| Some((offer.prefix, offer.approval.as_ref()?)))
                    .filter(|(_, approval)| approval.route_id == logical_id)
                    .max_by_key(|(_, approval)| approval.priority);
                let site_id = match existing {
                    Some(_) if route_id.is_none() && offer.approval.is_none() => return Err(VirtualNetworkError::Conflict("site name already has a primary; an explicit backup request is required").into()),
                    Some((prefix, approval)) if prefix == offer.prefix => approval.site_id,
                    Some(_) => {
                        return Err(VirtualNetworkError::Conflict(
                            "subnet offer prefix does not match the route",
                        )
                        .into());
                    }
                    None if route_id.is_some() => {
                        return Err(VirtualNetworkError::NotFound(
                            "subnet route to attach to is not approved",
                        )
                        .into());
                    }
                    None => derive_site_id(&node.anchor, &logical_id),
                };
                let priority =
                    match (priority, existing) {
                        (Some(priority), _) => priority,
                        (None, Some((_, approval))) => approval.priority.checked_add(1).ok_or(
                            VirtualNetworkError::Conflict("subnet provider priority exhausted"),
                        )?,
                        (None, None) => offer.priority,
                    };
                Ok((
                    vec![ServiceAction::ApproveSubnetOffer {
                        offer_id: offer.offer_id,
                        route_id: logical_id.clone(),
                        backup_for_route_id: route_id.map(str::to_owned),
                        site_id,
                        priority,
                    }],
                    (logical_id, site_id),
                ))
            })
            .await?;
        Ok(approved)
    }

    pub async fn revoke_route_approval(
        self: &Arc<Self>,
        route_id: String,
        provider: VerifyingKey,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.revoke_offer(SubnetOfferTarget::Route {
            id: &route_id,
            provider,
        })
        .await?;
        self.list_routes()
    }

    pub(crate) async fn revoke_offer(
        self: &Arc<Self>,
        target: SubnetOfferTarget<'_>,
    ) -> Result<(), ClientError> {
        self.mutate_access(|_, access| {
            require_route_admin(access)?;
            let offers = access.ledger.subnet_offers();
            let offer = target.find(&offers)?;
            let ledger = &access.ledger;
            let actions = (ledger.has_active_raw_approval(offer.offer_id)
                && !ledger.raw_approval_frontier(offer.offer_id).is_empty())
            .then_some(ServiceAction::RevokeSubnetOffer {
                offer_id: offer.offer_id,
            })
            .into_iter()
            .collect();
            Ok((actions, ()))
        })
        .await?;
        Ok(())
    }

    pub async fn accept_route(
        self: &Arc<Self>,
        route_id: String,
        mode: SubnetAcceptMode,
        preferred_provider: Option<VerifyingKey>,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        #[cfg(target_os = "android")]
        if mode == SubnetAcceptMode::BareIpv4 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Android clients can only accept 4via6 subnet routes",
            )
            .into());
        }
        self.set_settings(|state, settings| {
            self.require_member(state)?;
            let route = state
                .table
                .route(&route_id)
                .ok_or(VirtualNetworkError::NotFound("route is not approved"))?;
            if preferred_provider.is_some_and(|peer| {
                !route
                    .providers
                    .iter()
                    .any(|provider| provider.provider == peer)
            }) {
                return Err("preferred provider is not approved for this route".into());
            }
            let choice = LocalRouteAcceptance {
                mode,
                preferred_provider,
                accepted_prefix: Some(route.prefix),
                accepted_site_id: Some(route.site_id),
            };
            Ok(settings.accepted_routes.insert(route_id.clone(), choice) != Some(choice))
        })
        .await?;
        self.finish_policy_edit(None).await?;
        self.route_view(&route_id)
    }

    pub async fn unaccept_route(
        self: &Arc<Self>,
        route_id: String,
    ) -> Result<Vec<SubnetRouteViewDto>, ClientError> {
        self.set_settings(|_, settings| Ok(settings.accepted_routes.remove(&route_id).is_some()))
            .await?;
        self.finish_policy_edit(None).await?;
        self.list_routes()
    }

    pub(crate) async fn unaccept_route_view(
        self: &Arc<Self>,
        route_id: String,
    ) -> Result<SubnetRouteViewDto, ClientError> {
        self.unaccept_route(route_id.clone())
            .await?
            .into_iter()
            .find(|r| r.route_id == route_id)
            .ok_or_else(|| VirtualNetworkError::NotFound("subnet route not found").into())
    }

    pub(crate) fn is_local_offer_owner(
        &self,
        target: SubnetOfferTarget<'_>,
    ) -> Result<bool, ClientError> {
        let state = self.state.lock().unwrap();
        Ok(target.find(&state.policy.offers)?.provider == state.policy.access.local)
    }

    pub(crate) fn local_verifying_key(&self) -> VerifyingKey {
        self.state.lock().unwrap().policy.access.local
    }

    pub fn get_acl(
        &self,
        provider: Option<VerifyingKey>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        let state = self.state.lock().unwrap();
        self.require_member(&state)?;
        let provider = provider.unwrap_or(state.policy.access.local);
        let access = state.policy.access.clone();
        drop(state);
        let ledger = &access.ledger;
        Ok(VirtualNetworkAclSnapshotDto {
            provider: key_id(provider),
            virtual_ip_rules: ledger
                .virtual_ip_rules_for_provider(provider)
                .into_iter()
                .map(|rule| VirtualIpRuleDto {
                    provider: key_id(rule.provider),
                    peer: key_id(rule.peer),
                    selector: selector_dto(rule.selector),
                    effect: effect_dto(rule.effect),
                })
                .collect(),
            subnet_rules: ledger
                .subnet_rules_for_provider(provider)
                .into_iter()
                .map(|rule| SubnetRuleDto {
                    provider: key_id(rule.provider),
                    route_id: rule.route_id,
                    peer: key_id(rule.peer),
                    sub_prefix: rule.sub_prefix.map(|prefix| prefix.to_string()),
                    selector: selector_dto(rule.selector),
                    effect: effect_dto(rule.effect),
                })
                .collect(),
        })
    }

    pub(crate) async fn set_rule(
        self: &Arc<Self>,
        provider: Option<VerifyingKey>,
        peer: VerifyingKey,
        target: VirtualNetworkRuleTarget<'_>,
        selector: VirtualNetworkSelectorDto,
        effect: Option<VirtualNetworkRuleEffect>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        let selector = selector_from_dto(selector)?;
        let effect = effect.map(effect_from_dto);
        let (provider, _) = self
            .mutate_access(|_, access| {
                let provider = provider.unwrap_or(access.local);
                if provider != access.local {
                    require_route_admin(access)?;
                }
                if !access.member(provider) || !access.member(peer) {
                    return Err(VirtualNetworkError::NotFound(
                        "rule provider and peer must be active members",
                    )
                    .into());
                }
                let ledger = &access.ledger;
                let (current, action) = match target {
                    VirtualNetworkRuleTarget::VirtualIp => {
                        let current = ledger
                            .virtual_ip_rules_for_provider(provider)
                            .into_iter()
                            .find(|rule| rule.peer == peer && rule.selector == selector);
                        (
                            current.map(|rule| rule.effect),
                            ServiceAction::SetVirtualIpRule {
                                provider,
                                peer,
                                selector,
                                effect,
                            },
                        )
                    }
                    VirtualNetworkRuleTarget::Subnet {
                        route_id,
                        sub_prefix,
                    } => {
                        let (site_id, approved_prefix) =
                            approved_identity(ledger, provider, route_id)?;
                        let sub_prefix = sub_prefix.map(str::parse).transpose()?;
                        let current =
                            ledger
                                .subnet_rules_for_provider(provider)
                                .into_iter()
                                .find(|rule| {
                                    rule.peer == peer
                                        && rule.route_id == route_id
                                        && rule.sub_prefix == sub_prefix
                                        && rule.selector == selector
                                });
                        (
                            current.map(|rule| rule.effect),
                            ServiceAction::SetSubnetRule {
                                site_id: Some(site_id),
                                approved_prefix: Some(approved_prefix),
                                provider,
                                peer,
                                route_id: route_id.to_owned(),
                                sub_prefix,
                                selector,
                                effect,
                            },
                        )
                    }
                };
                Ok((
                    (current != effect).then_some(action).into_iter().collect(),
                    provider,
                ))
            })
            .await?;
        self.get_acl(Some(provider))
    }

    pub async fn set_virtual_ip_acl(
        self: &Arc<Self>,
        provider: VerifyingKey,
        rules: Vec<VirtualIpRuleDto>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.mutate_access(|_, access| {
            if provider != access.local {
                require_route_admin(access)?;
            }
            let mut requested = BTreeMap::new();
            for rule in rules {
                let key = (
                    parse_rule_peer(provider, rule.provider, rule.peer)?,
                    selector_from_dto(rule.selector)?,
                );
                if requested
                    .insert(key, effect_from_dto(rule.effect))
                    .is_some()
                {
                    return Err("duplicate virtual IP selector".into());
                }
            }
            let current = access
                .ledger
                .virtual_ip_rules_for_provider(provider)
                .into_iter()
                .map(|rule| ((rule.peer, rule.selector), rule.effect))
                .collect();
            let actions = acl_edits(current, requested)
                .into_iter()
                .map(
                    |((peer, selector), effect)| ServiceAction::SetVirtualIpRule {
                        provider,
                        peer,
                        selector,
                        effect,
                    },
                )
                .collect();
            Ok((actions, ()))
        })
        .await?;
        self.get_acl(Some(provider))
    }

    pub async fn set_subnet_acl(
        self: &Arc<Self>,
        provider: VerifyingKey,
        rules: Vec<SubnetRuleDto>,
    ) -> Result<VirtualNetworkAclSnapshotDto, ClientError> {
        self.mutate_access(|_, access| {
            if provider != access.local {
                require_route_admin(access)?;
            }
            let mut requested = BTreeMap::new();
            for rule in rules {
                approved_identity(&access.ledger, provider, &rule.route_id)?;
                let key = (
                    rule.route_id,
                    parse_rule_peer(provider, rule.provider, rule.peer)?,
                    rule.sub_prefix.map(|prefix| prefix.parse()).transpose()?,
                    selector_from_dto(rule.selector)?,
                );
                if requested
                    .insert(key, effect_from_dto(rule.effect))
                    .is_some()
                {
                    return Err("duplicate subnet selector".into());
                }
            }
            let current = access
                .ledger
                .subnet_rules_for_provider(provider)
                .into_iter()
                .map(|rule| {
                    (
                        (rule.route_id, rule.peer, rule.sub_prefix, rule.selector),
                        rule.effect,
                    )
                })
                .collect();
            let actions = acl_edits(current, requested)
                .into_iter()
                .map(|((route_id, peer, sub_prefix, selector), effect)| {
                    let (site_id, prefix) = approved_identity(&access.ledger, provider, &route_id)?;
                    Ok(ServiceAction::SetSubnetRule {
                        site_id: Some(site_id),
                        approved_prefix: Some(prefix),
                        provider,
                        route_id,
                        peer,
                        sub_prefix,
                        selector,
                        effect,
                    })
                })
                .collect::<Result<Vec<_>, ClientError>>()?;
            Ok((actions, ()))
        })
        .await?;
        self.get_acl(Some(provider))
    }
}

impl NativeVirtualNetwork {
    fn route_view(&self, route_id: &str) -> Result<SubnetRouteViewDto, ClientError> {
        self.list_routes()?
            .into_iter()
            .find(|route| route.route_id == route_id)
            .ok_or_else(|| "virtual network route not found".into())
    }

    fn route_groups(state: &State) -> BTreeMap<String, Vec<&SubnetOfferRecord>> {
        if !state.policy.active {
            return BTreeMap::new();
        }
        let mut groups: BTreeMap<String, Vec<&SubnetOfferRecord>> = BTreeMap::new();
        for offer in &state.policy.offers {
            let id = offer_route_id(offer);
            // An incompatible pending offer cannot change the approved route's
            // prefix or masquerade as an approved backup.
            let id = if state
                .table
                .route(&id)
                .is_some_and(|route| route.prefix != offer.prefix)
            {
                offer.offer_id.to_hex()
            } else {
                id
            };
            groups.entry(id).or_default().push(offer);
        }
        groups
    }

    fn conflict_revision(table: &SubnetRoutingTable) -> DigestId {
        digest_id(Hash::digest(table.topology_revision().to_be_bytes()))
    }

    fn overview(
        table: &SubnetRoutingTable,
        id: &str,
        revision: DigestId,
        source: &SubnetRoutePreflightDto,
    ) -> SubnetRoutePreflightDto {
        let mut view = SubnetRoutePreflightDto::Available;
        for blocker in source.blockers() {
            let count = table
                .conflict_count(id, blocker.reason)
                .unwrap_or(blocker.conflicts.len());
            if count > 8 {
                view.block_summary(blocker.reason, revision, count);
            } else {
                view.block(blocker.reason, blocker.conflicts.clone());
            }
        }
        view
    }

    pub(crate) fn subnet_conflicts(
        &self,
        query: &SubnetConflictQuery,
    ) -> Result<SubnetConflictPage, LocalApiErrorCode> {
        use LocalApiErrorCode::{Conflict, InvalidArgument, NotFound, PermissionDenied};
        let state = self.state.lock().unwrap();
        self.require_member(&state).map_err(|_| PermissionDenied)?;
        let table = &state.table;
        let revision = Self::conflict_revision(table);
        if query.revision != revision {
            return Err(Conflict);
        }
        let route = table.route(&query.route_id).ok_or(NotFound)?;
        let view = match query.mode {
            SubnetAcceptMode::Via6 => &route.via6_preflight,
            SubnetAcceptMode::BareIpv4 => &route.bare_ipv4_preflight,
        };
        let blocker = view
            .blockers()
            .iter()
            .find(|blocker| blocker.reason == query.reason)
            .ok_or(NotFound)?;
        let Some(count) = table.conflict_count(&query.route_id, query.reason) else {
            return query.page(revision, blocker.conflicts.iter().map(String::as_str));
        };
        if query.offset > count {
            return Err(InvalidArgument);
        }
        // The native member view includes all logical routes. Walk the core
        // keyset cursor to the requested offset, holding only one page at a time.
        let mut after: Option<String> = None;
        let mut skipped = 0;
        loop {
            let page = table
                .conflict_page(
                    table.topology_revision(),
                    &query.route_id,
                    query.reason,
                    after.as_deref(),
                    SUBNET_CONFLICT_PAGE_BYTES,
                    |_| true,
                )
                .ok_or(InvalidArgument)?;
            let end = skipped + page.ids.len();
            if query.offset < end || !page.more {
                let relative = SubnetConflictQuery {
                    offset: query.offset - skipped,
                    ..query.clone()
                };
                let mut result = relative.page(revision, page.ids.iter().map(String::as_str))?;
                result.next_offset = result
                    .next_offset
                    .map(|offset| skipped + offset)
                    .or_else(|| page.more.then_some(end));
                return Ok(result);
            }
            skipped = end;
            after = page.ids.last().cloned();
        }
    }

    pub(crate) fn resolve_peer(
        &self,
        selector: &LocalApiPeerSelector,
    ) -> Result<VerifyingKeyId, LocalApiErrorCode> {
        let state = self.state.lock().unwrap();
        self.require_member(&state)
            .map_err(|_| LocalApiErrorCode::PermissionDenied)?;
        let policy = &state.policy;
        let peers = policy
            .assignments
            .keys()
            .copied()
            .filter(|peer| *peer != policy.access.local);
        selector.resolve(peers.filter_map(|peer| {
            if let Some(alias) = policy.names.name(peer) {
                Some((key_id(peer), alias))
            } else if let LocalApiPeerSelector::Alias(alias) = selector
                && alias == &peer.to_string()
            {
                Some((key_id(peer), alias.as_str()))
            } else {
                None
            }
        }))
    }

    pub(crate) fn resolve_offer(
        &self,
        selector: &LocalApiOfferSelector,
        provider: Option<VerifyingKeyId>,
    ) -> Result<DigestId, LocalApiErrorCode> {
        let state = self.state.lock().unwrap();
        self.require_member(&state)
            .map_err(|_| LocalApiErrorCode::PermissionDenied)?;
        let policy = &state.policy;
        let groups = Self::route_groups(&state);
        selector.resolve(
            provider,
            groups.iter().flat_map(|(route, offers)| {
                offers.iter().map(move |offer| {
                    (
                        digest_id(offer.offer_id),
                        route.as_str(),
                        key_id(offer.provider),
                        Self::approval(policy, offer),
                    )
                })
            }),
        )
    }

    fn approval(policy: &Policy, offer: &SubnetOfferRecord) -> SubnetOfferApproval {
        if offer.withdrawn {
            SubnetOfferApproval::Withdrawn
        } else if offer.approval.is_some() {
            SubnetOfferApproval::Approved
        } else if policy
            .access
            .ledger
            .previously_approved_subnet_offers()
            .contains(&offer.offer_id)
        {
            SubnetOfferApproval::Revoked
        } else {
            SubnetOfferApproval::Pending
        }
    }

    fn route_views(
        &self,
        state: &State,
        online: &BTreeSet<Hash>,
        supported: bool,
    ) -> Vec<SubnetRouteViewDto> {
        let revision = Self::conflict_revision(&state.table);
        Self::route_groups(state)
            .into_iter()
            .map(|(id, offers)| {
                let route = state.table.route(&id);
                let accepted = state.settings.accepted_routes.get(&id).filter(|choice| {
                    route.is_some_and(|route| {
                        choice.routing_choice().accepts(route.prefix, route.site_id)
                    })
                });
                let primary = route.and_then(|route| route.providers.first());
                let exemplar = primary
                    .and_then(|provider| {
                        offers
                            .iter()
                            .find(|offer| offer.offer_id == provider.offer_id)
                    })
                    .copied()
                    .unwrap_or(offers[0]);
                let (prefix, site_id) = route.map_or_else(
                    || (exemplar.prefix, derive_site_id(&self.anchor, &id)),
                    |route| (route.prefix, route.site_id),
                );
                let installed = self.data_plane_running(state)
                    && route.is_some_and(|route| state.installed_subnet(route));
                let blocked_reason = match route.map(|route| route.status) {
                    None => Some(SubnetRouteBlockReason::NotApproved),
                    _ if accepted.is_none() || !state.settings.enabled => {
                        Some(SubnetRouteBlockReason::Disabled)
                    }
                    _ if !supported => Some(SubnetRouteBlockReason::UnsupportedPlatform),
                    Some(RouteStatus::Blocked(reason)) => Some(reason),
                    _ if !installed && !cfg!(target_os = "android") => {
                        Some(SubnetRouteBlockReason::Disabled)
                    }
                    _ => None,
                };
                let (mut bare_ipv4_preflight, mut via6_preflight) = match route {
                    Some(route) => (
                        Self::overview(&state.table, &id, revision, &route.bare_ipv4_preflight),
                        Self::overview(&state.table, &id, revision, &route.via6_preflight),
                    ),
                    None => {
                        let mut pending = SubnetRoutePreflightDto::Available;
                        pending.block(SubnetRouteBlockReason::NotApproved, Vec::new());
                        (pending.clone(), pending)
                    }
                };
                if !supported {
                    for candidate in [&mut bare_ipv4_preflight, &mut via6_preflight] {
                        candidate.block(SubnetRouteBlockReason::UnsupportedPlatform, Vec::new());
                    }
                }
                let overlapping_local_subnets = accepted
                    .and_then(|choice| {
                        let current = match choice.mode {
                            SubnetAcceptMode::BareIpv4 => &bare_ipv4_preflight,
                            SubnetAcceptMode::Via6 => &via6_preflight,
                        };
                        current
                            .blockers()
                            .iter()
                            .find(|blocker| blocker.reason == SubnetRouteBlockReason::LocalOverlap)
                    })
                    .map(|blocker| blocker.conflicts.clone())
                    .unwrap_or_default();
                SubnetRouteViewDto {
                    site_id,
                    prefix: prefix.to_string(),
                    via6_prefix: route
                        .and_then(|r| r.candidate_via6_prefix)
                        .map(|p| p.to_string())
                        .unwrap_or_default(),
                    label: exemplar.label.clone(),
                    primary_provider: primary.map(|provider| key_id(provider.provider)),
                    active_provider: installed
                        .then(|| select_provider(state, &id, online))
                        .flatten()
                        .map(|binding| key_id(binding.provider)),
                    offers: offers
                        .iter()
                        .map(|offer| SubnetOfferDto {
                            offer_id: digest_id(offer.offer_id),
                            provider: key_id(offer.provider),
                            prefix: offer.prefix.to_string(),
                            route_id: offer
                                .approval
                                .as_ref()
                                .map(|approval| approval.route_id.clone())
                                .or_else(|| offer.site_label.clone()),
                            backup_for_route_id: offer.backup_for_route_id.clone(),
                            site_id: offer.approval.as_ref().map(|approval| approval.site_id),
                            priority: offer
                                .approval
                                .as_ref()
                                .map_or(offer.priority, |approval| approval.priority),
                            label: offer.label.clone(),
                            approval: Self::approval(&state.policy, offer),
                            provider_online: if offer.provider == state.policy.access.local {
                                self.network_enabled(state)
                                    && state.local_addresses().ipv4.is_some()
                                    && state.exits.ready(offer.offer_id)
                            } else {
                                state
                                    .policy
                                    .index
                                    .endpoint(offer.provider)
                                    .is_some_and(|id| self.peer_is_connected(id))
                            },
                        })
                        .collect(),
                    local_accepted: accepted.is_some(),
                    accept_mode: accepted.map(|choice| choice.mode),
                    installed,
                    blocked_reason,
                    overlapping_local_subnets,
                    bare_ipv4_preflight,
                    via6_preflight,
                    route_id: id,
                }
            })
            .collect()
    }
}

#[cfg(any(test, target_os = "android", feature = "miocube-test-hooks"))]
fn project_subnet_installability(
    accepted: bool,
    enabled: bool,
    revoked: bool,
    policy_blocker: Option<SubnetRouteBlockReason>,
    via6: bool,
    unresolved_conflict: bool,
    assigned: &TunAddressConfig,
    usable: &TunAddressConfig,
    installed: bool,
) -> SubnetRouteInstallability {
    use SubnetRouteInstallability::*;
    match () {
        _ if !accepted => NotAccepted,
        _ if !enabled => Disabled,
        _ if revoked => Revoked,
        _ if policy_blocker == Some(SubnetRouteBlockReason::PoolOverlap) => PoolConflict,
        _ if policy_blocker.is_some() => PolicyBlocked(policy_blocker.unwrap()),
        _ if unresolved_conflict
            || assigned.ipv4 != usable.ipv4
            || (via6 && assigned.ipv6 != usable.ipv6) =>
        {
            PoolConflict
        }
        _ if usable.ipv4.is_none() => MissingLocalIpv4,
        _ if via6 && usable.ipv6.is_none() => MissingLocalIpv6,
        _ if installed => Installed,
        _ => TunNotReady,
    }
}

fn offer_route_id(offer: &SubnetOfferRecord) -> String {
    offer
        .approval
        .as_ref()
        .map(|approval| approval.route_id.clone())
        .or_else(|| offer.site_label.clone())
        .unwrap_or_else(|| offer.offer_id.to_hex())
}

impl SubnetOfferTarget<'_> {
    fn find<'a>(
        &self,
        offers: &'a [SubnetOfferRecord],
    ) -> Result<&'a SubnetOfferRecord, VirtualNetworkError> {
        let not_found = VirtualNetworkError::NotFound("subnet offer not found");
        match *self {
            Self::Id(id) => offers
                .iter()
                .find(|offer| offer.offer_id.as_bytes() == id.as_bytes())
                .ok_or(not_found),
            Self::Route { id, provider } => {
                let candidates = offers.iter().filter(|offer| offer.provider == provider);
                if let Ok(hash) = id.parse::<Hash>()
                    && let Some(offer) = candidates.clone().find(|offer| offer.offer_id == hash)
                {
                    return Ok(offer);
                }
                let mut matching =
                    candidates.filter(|offer| !offer.withdrawn && offer_route_id(offer) == id);
                let offer = matching.next().ok_or(not_found)?;
                if matching.next().is_some() {
                    return Err(VirtualNetworkError::AmbiguousOffer);
                }
                Ok(offer)
            }
        }
    }
}

fn approved_identity(
    ledger: &crate::service_policy::ServiceLedger,
    provider: VerifyingKey,
    route_id: &str,
) -> Result<(u32, Ipv4Cidr), ClientError> {
    if !valid_route_id(route_id) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid subnet route ID").into());
    }
    ledger
        .approved_subnet_identity(provider, route_id)
        .ok_or_else(|| {
            VirtualNetworkError::NotFound("provider has no approved offer for this route").into()
        })
}

fn require_route_admin(access: &ServiceAccess) -> Result<(), VirtualNetworkError> {
    if !access
        .auth
        .nodes()
        .contains(&(access.local, p2panda_auth::Access::manage()))
    {
        return Err(VirtualNetworkError::NetworkManageRequired);
    }
    Ok(())
}

fn key_id(key: VerifyingKey) -> VerifyingKeyId {
    VerifyingKeyId::from_bytes(*key.as_bytes())
}

fn digest_id(hash: Hash) -> DigestId {
    DigestId::from_bytes(*hash.as_bytes())
}

fn parse_rule_peer(
    provider: VerifyingKey,
    dto_provider: VerifyingKeyId,
    peer: VerifyingKeyId,
) -> Result<VerifyingKey, ClientError> {
    if dto_provider != key_id(provider) {
        return Err("rule provider does not match the edited provider".into());
    }
    Ok(VerifyingKey::from_bytes(peer.as_bytes())?)
}

fn selector_dto(selector: VirtualIpSelector) -> VirtualNetworkSelectorDto {
    VirtualNetworkSelectorDto {
        proto: selector.proto.map(|proto| match proto {
            VnProto::Tcp => VirtualNetworkProto::Tcp,
            VnProto::Udp => VirtualNetworkProto::Udp,
            VnProto::Icmp => VirtualNetworkProto::Icmp,
        }),
        port_start: selector.port_start,
        port_end: selector.port_end,
    }
}

fn selector_from_dto(dto: VirtualNetworkSelectorDto) -> Result<VirtualIpSelector, ClientError> {
    let selector = VirtualIpSelector {
        proto: dto.proto.map(|proto| match proto {
            VirtualNetworkProto::Tcp => VnProto::Tcp,
            VirtualNetworkProto::Udp => VnProto::Udp,
            VirtualNetworkProto::Icmp => VnProto::Icmp,
        }),
        port_start: dto.port_start,
        port_end: dto.port_end,
    };
    selector.validate()?;
    Ok(selector)
}

fn effect_dto(effect: VnRuleEffect) -> VirtualNetworkRuleEffect {
    match effect {
        VnRuleEffect::Allow => VirtualNetworkRuleEffect::Allow,
        VnRuleEffect::Deny => VirtualNetworkRuleEffect::Deny,
    }
}

fn effect_from_dto(effect: VirtualNetworkRuleEffect) -> VnRuleEffect {
    match effect {
        VirtualNetworkRuleEffect::Allow => VnRuleEffect::Allow,
        VirtualNetworkRuleEffect::Deny => VnRuleEffect::Deny,
    }
}

fn acl_edits<K: Ord>(
    current: BTreeMap<K, VnRuleEffect>,
    mut requested: BTreeMap<K, VnRuleEffect>,
) -> Vec<(K, Option<VnRuleEffect>)> {
    let mut edits: Vec<_> = current
        .into_iter()
        .filter_map(|(key, effect)| {
            let next = requested.remove(&key);
            (next != Some(effect)).then_some((key, next))
        })
        .collect();
    edits.extend(
        requested
            .into_iter()
            .map(|(key, effect)| (key, Some(effect))),
    );
    edits
}

fn pool_overlay_warnings(
    pool: &VirtualNetworkPool,
    overlays: &[(String, IpAddr, u8)],
) -> Vec<String> {
    overlays
        .iter()
        .filter_map(|(name, ip, len)| match ip {
            IpAddr::V4(ip) => {
                let prefix = Ipv4Cidr::new(*ip, *len).ok()?;
                pool.ipv4
                    .overlaps(&prefix)
                    .then(|| format!("MioCube pool {} overlaps {name} ({prefix}); excluding the whole pool may affect outer connections. Change pools with miocube set --vnet-pool <IPV4_CIDR>", pool.ipv4))
            }
            IpAddr::V6(ip) => {
                let prefix = Ipv6Cidr::new(*ip, *len).ok()?;
                pool.ipv6_ula
                    .overlaps(&prefix)
                    .then(|| format!("MioCube pool {} overlaps {name} ({prefix}); excluding the whole pool may affect outer connections. Change pools with miocube set --vnet-pool <IPV4_CIDR> --vnet-ula <IPV6_ULA>", pool.ipv6_ula))
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_member_services::datagram_scheduler::{
        DatagramSink, MAX_NORMAL_QUEUE_PACKETS,
    };
    use crate::{
        management_auth::{ManagementAuth, ManagementExtension},
        service_policy::{Service, ServiceLedger, ServiceRule},
    };
    use miocube_core::virtual_network::{
        fragment::{MAX_TUNNEL_FRAGMENTS, MIN_DATAGRAM_BUDGET},
        packet::{ipv4_header_checksum, transport_checksum_v4},
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey};

    #[test]
    fn accepted_via6_reports_installability_without_changing_acceptability() {
        use SubnetRouteInstallability::*;
        let dual = TunAddressConfig {
            ipv4: Some("100.64.0.2".parse().unwrap()),
            ipv6: Some("fd00::2".parse().unwrap()),
        };
        let v4 = TunAddressConfig {
            ipv6: None,
            ..dual.clone()
        };
        let v6 = TunAddressConfig {
            ipv4: None,
            ..dual.clone()
        };
        let project = |assigned: &TunAddressConfig, usable, revoked, installed| {
            project_subnet_installability(
                true, true, revoked, None, true, false, assigned, usable, installed,
            )
        };
        assert_eq!(project(&v4, &v4, false, false), MissingLocalIpv6);
        assert_eq!(project(&v6, &v6, false, false), MissingLocalIpv4);
        assert_eq!(project(&dual, &v4, false, false), PoolConflict);
        assert_eq!(project(&dual, &dual, true, false), Revoked);
        assert_eq!(project(&dual, &dual, false, false), TunNotReady);
        assert_eq!(project(&dual, &dual, false, true), Installed);
    }

    async fn network_with_memory_tun(
        node: &NativeNetwork,
    ) -> (
        Arc<NativeVirtualNetwork>,
        Arc<tun::InMemoryTun>,
        tun::InMemoryTunController,
    ) {
        let services = crate::native_services::NativeServices::load(node)
            .await
            .unwrap();
        let access = services.access(node).await.unwrap();
        let vn = NativeVirtualNetwork::open(node, &access, false, true).unwrap();
        let (driver, host) = tun::InMemoryTun::new(TunConfig::default());
        let driver = Arc::new(driver);
        {
            let mut state = vn.state.lock().unwrap();
            state.exits.use_memory(driver.interfaces(), false);
            state.test_tun = Some(driver.clone());
            state.settings.enabled = true;
        }
        (vn, driver, host)
    }

    #[tokio::test]
    async fn runtime_status_requires_an_active_driver_even_before_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let (vn, driver, _) = network_with_memory_tun(&node).await;
        vn.reconcile_state().await.unwrap();
        assert!(vn.status().running);
        // Keep the reconciliation/reader cleanup behind the lock; the DTO must
        // stop reporting a running interface the moment its data plane closes.
        let _setup = vn.reconcile_lock.lock().await;
        driver.close().await.unwrap();
        assert!(!vn.status().running);
    }

    #[tokio::test]
    async fn superseded_submission_records_the_interface_without_publishing_ready() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let (vn, driver, host) = network_with_memory_tun(&node).await;
        let weak = Arc::downgrade(&vn);
        *driver.before_routes.lock().unwrap() = Some(Box::new(move || {
            let vn = weak.upgrade().unwrap();
            vn.state.try_lock().unwrap().advance_config();
            Ok(())
        }));

        // Hold the normal reconciliation lock so the queued retry cannot race this check.
        let setup = vn.reconcile_lock.lock().await;
        assert!(matches!(
            vn.configure_tun().await.unwrap(),
            TunUpdate::Superseded
        ));
        {
            let state = vn.state.lock().unwrap();
            let running = state.running.as_ref().unwrap();
            assert_eq!(running.addresses, Some(host.configured_addresses()));
            assert!(running.installing.is_none());
            assert!(running.reader.is_none());
            assert!(!state.ready);
        }
        assert!(matches!(
            vn.configure_tun().await.unwrap(),
            TunUpdate::Applied
        ));
        assert!(vn.status().running);
        drop(setup);
        vn.close().await;
    }

    #[tokio::test]
    async fn failed_submission_keeps_both_pools_excluded_until_close_retry() {
        use crate::address_scope::is_excluded_virtual_ip;

        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let (vn, driver, host) = network_with_memory_tun(&node).await;
        let old = "fd91:32a0:81bc::1".parse::<Ipv6Addr>().unwrap();
        let new = "fd91:32a0:81bd::1".parse::<Ipv6Addr>().unwrap();
        let set_pool = |ip| {
            let mut state = vn.state.lock().unwrap();
            state.policy.pool.ipv6_ula = Ipv6Cidr::new(ip, 48).unwrap();
            let local = state.policy.access.local;
            state.policy.assignments.get_mut(&local).unwrap().ipv6 = Some(ip);
            state.advance_config();
        };
        set_pool(old);
        vn.reconcile_state().await.unwrap();
        assert_eq!(host.configured_addresses().ipv6, Some(old));
        assert!(is_excluded_virtual_ip(old.into()));
        assert!(!is_excluded_virtual_ip(new.into()));

        set_pool(new);
        *driver.before_routes.lock().unwrap() = Some(Box::new(move || {
            assert!(is_excluded_virtual_ip(old.into()));
            assert!(is_excluded_virtual_ip(new.into()));
            Err(io::Error::other("route installation failed"))
        }));
        driver.fail_next_close.store(true, Ordering::Relaxed);
        assert!(vn.reconcile_state().await.is_err());
        assert_eq!(host.configured_addresses().ipv6, Some(new));
        {
            let state = vn.state.lock().unwrap();
            assert!(!state.ready);
            let running = state.running.as_ref().unwrap();
            assert!(running.cancel.is_cancelled());
            assert!(running.installing.is_some());
        }
        assert!(is_excluded_virtual_ip(old.into()));
        assert!(is_excluded_virtual_ip(new.into()));

        vn.state.lock().unwrap().settings.enabled = false;
        vn.reconcile_state().await.unwrap();
        assert!(host.is_closed());
        assert!(!is_excluded_virtual_ip(old.into()));
        assert!(!is_excluded_virtual_ip(new.into()));
        vn.close().await;
    }

    #[test]
    fn one_way_l1_acl_change_recalls_only_that_flow_direction() {
        let peer = SigningKey::generate().verifying_key();
        let tuple = FlowTuple {
            local_ip: Ipv4Addr::LOCALHOST.into(),
            remote_ip: Ipv4Addr::new(192, 0, 2, 1).into(),
            local_port: Some(53),
            remote_port: Some(53001),
            proto: VnProto::Udp,
            icmp_id: None,
        };
        let mut scope = RevocationScope::withdrawn([]);
        scope.include(
            VnBinding::L1,
            BindingChange::L1Acl {
                inbound: true,
                outbound: false,
                epoch: 2,
            },
        );
        let acl = VnPolicySnapshot::default();
        let tag = |dir| VnSendTag {
            policy_epoch: 1,
            offer_id: None,
            route_id: None,
            lan_target: None,
            l1_flow: Some((dir, tuple)),
        };
        assert!(scope.recalls(peer, &acl, &tag(FlowDirection::InboundInitiated)));
        assert!(!scope.recalls(peer, &acl, &tag(FlowDirection::OutboundInitiated)));
    }

    #[test]
    fn pool_overlay_warnings_show_valid_pool_change_commands() {
        let pool = VirtualNetworkPool {
            ipv4: "100.64.0.0/10".parse().unwrap(),
            ipv6_ula: "fd12:3456:789a::/48".parse().unwrap(),
        };
        let warnings = pool_overlay_warnings(
            &pool,
            &[
                ("Tailscale".into(), "100.64.0.2".parse().unwrap(), 10),
                ("VPN".into(), "fd12:3456:789a::2".parse().unwrap(), 64),
                ("Other VPN".into(), "10.0.0.2".parse().unwrap(), 24),
            ],
        );
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("Tailscale"));
        assert!(warnings[0].ends_with("miocube set --vnet-pool <IPV4_CIDR>"));
        assert!(warnings[1].ends_with("miocube set --vnet-pool <IPV4_CIDR> --vnet-ula <IPV6_ULA>"));
    }

    struct NarrowDatagrams(mpsc::Sender<Bytes>);

    impl DatagramSink for NarrowDatagrams {
        fn max_datagram_size(&self) -> Option<usize> {
            Some(MIN_DATAGRAM_BUDGET)
        }

        fn send_datagram_wait(
            &self,
            data: Bytes,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            Box::pin(async move { self.0.try_send(data).map_err(|error| error.to_string()) })
        }
        fn send_normal(
            &self,
            data: Bytes,
            _: u64,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            self.send_datagram_wait(data)
        }
        fn purge_normal(&self, _: u64) {}
    }

    fn mtu_udp_packet(source_port: u16) -> Vec<u8> {
        let src = Ipv4Addr::new(100, 64, 0, 1);
        let dst = Ipv4Addr::new(100, 64, 0, 2);
        let mut packet = vec![0; usize::from(VN_MTU)];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&VN_MTU.to_be_bytes());
        packet[8] = 64;
        packet[9] = 17;
        packet[12..16].copy_from_slice(&src.octets());
        packet[16..20].copy_from_slice(&dst.octets());
        packet[20..22].copy_from_slice(&source_port.to_be_bytes());
        packet[22..24].copy_from_slice(&4321u16.to_be_bytes());
        packet[24..26].copy_from_slice(&(VN_MTU - 20).to_be_bytes());
        packet[28..].fill(42);
        let ip_sum = ipv4_header_checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&ip_sum.to_be_bytes());
        let udp_sum = transport_checksum_v4(src, dst, 17, &packet[20..]);
        packet[26..28]
            .copy_from_slice(&if udp_sum == 0 { u16::MAX } else { udp_sum }.to_be_bytes());
        packet
    }

    #[tokio::test]
    async fn signed_edit_is_durable_and_live_before_local_tun_failure_returns() {
        use crate::{native_file_transfer::NativeFiles, native_services::NativeServices};

        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let access = services.access(&node).await.unwrap();
        let vn = NativeVirtualNetwork::open(&node, &access, false, true).unwrap();
        services.attach_virtual_network(Arc::downgrade(&vn));
        let files = Arc::new(
            NativeFiles::open(
                node.admission_gate().clone(),
                crate::business_channel::ChannelContext::new(Default::default()).unwrap(),
                &node.directory,
                None,
            )
            .unwrap(),
        );
        let node = Arc::new(AsyncMutex::new(node));
        let services = Arc::new(AsyncMutex::new(services));
        let policy = PolicyCommits::new(&node, &services, &files);
        let rejected = policy
            .commit_virtual_network(
                &vn,
                |_, access| {
                    Ok((
                        vec![ServiceAction::ClaimVirtualIpConflict {
                            peer: access.local,
                            salt: 7,
                        }],
                        (),
                    ))
                },
                |_, _| Err(io::Error::other("cannot prepare local settings").into()),
            )
            .await
            .unwrap_err();
        assert!(rejected.is::<io::Error>());
        assert!(!rejected.is::<CommittedPolicyApplyError>());
        assert!(
            vn.state
                .lock()
                .unwrap()
                .policy
                .access
                .ledger
                .records()
                .is_empty()
        );
        // Observe the published edit while setup is blocked, then let the
        // closed driver report a configuration failure for that revision.
        let setup = vn.reconcile_lock.lock().await;
        let (driver, _host) = tun::InMemoryTun::new(TunConfig::default());
        driver.close().await.unwrap();
        {
            let mut state = vn.state.lock().unwrap();
            state.exits.use_memory(driver.interfaces(), false);
            state.test_tun = Some(Arc::new(driver));
            state.settings.enabled = true;
        }
        {
            let edit = policy.commit_virtual_network(
                &vn,
                |_, access| {
                    Ok((
                        vec![ServiceAction::ClaimVirtualIpConflict {
                            peer: access.local,
                            salt: 7,
                        }],
                        (),
                    ))
                },
                |_, _| Ok(None),
            );
            tokio::pin!(edit);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut edit => panic!("TUN reconciliation was not awaited: {result:?}"),
                    _ = vn.signed_edit() => {}
                }
            })
            .await
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                policy.commit_virtual_network_settings(|| Ok(None)),
            )
            .await
            .expect("TUN reconciliation must not hold the policy writer")
            .unwrap();
            let original = {
                let node = node
                    .try_lock()
                    .expect("reconciliation must release the node");
                let saved = NativeServices::load(&node).await.unwrap();
                let records = saved.snapshot(&node).await.unwrap().services;
                assert_eq!(records.len(), 1);
                Hash::digest(&records[0])
            };
            assert_eq!(
                vn.state
                    .lock()
                    .unwrap()
                    .policy
                    .access
                    .ledger
                    .virtual_ip_conflict_claims()[&access.local]
                    .salt,
                7
            );
            drop(setup);
            let error = edit.await.unwrap_err();
            let saved = error.downcast_ref::<CommittedPolicyApplyError>().unwrap();
            assert_eq!(saved.revision, original);
            assert!(saved.source.to_string().contains("closed"));
        }
        vn.close().await;
        drop(policy);
        Arc::into_inner(node).unwrap().into_inner().close().await;
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn first_udp_waits_for_the_exact_session_and_survives_busy_packet_locks() {
        use crate::native_member_services::tests::member_pair;
        use miocube_core::virtual_network::packet::build_transport_reply;

        let (client, server, _tx, rx) = member_pair().await;
        let peer = rx.remote_id();
        let other = crate::genesis_recovery::endpoint_key(peer).unwrap();
        let (anchor, mut access, signer) = policy_fixture(other);
        let local = access.local;
        apply_rule(
            anchor,
            &mut access,
            &signer,
            ServiceAction::SetVirtualIpRule {
                provider: other,
                peer: local,
                selector: VirtualIpSelector::default(),
                effect: Some(VnRuleEffect::Allow),
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let vn = NativeVirtualNetwork::open(&node, &access, false, true).unwrap();
        // The admission gate and policy_fixture have distinct local identities.
        vn.gate.update_authorization(
            [
                *node.status().node_id.as_bytes(),
                *local.as_bytes(),
                *peer.as_bytes(),
            ],
            [],
        );
        let (driver, host) = tun::InMemoryTun::new(TunConfig::default());
        vn.state.lock().unwrap().settings.enabled = true;
        vn.install_test_tun(Arc::new(driver), false).await;
        assert!(vn.is_running());
        let (src, dst) = {
            let state = vn.state.lock().unwrap();
            let vip = |key| IpAddr::V6(state.policy.vip(key).unwrap().ipv6.unwrap());
            (vip(local), vip(other))
        };
        let request = build_transport_reply(
            src,
            dst,
            VnProto::Udp,
            &[0, 10, 0, 20, 0, 0, 0, 0],
            b"one shot",
        )
        .unwrap();
        vn.handle_outbound(request.clone()).await;
        assert!(vn.state.lock().unwrap().first_sends.contains_key(&peer));
        assert_eq!(vn.status().active_conntrack_flows, 0);
        let (send, mut receive) = mpsc::channel(2);
        let scheduler = DatagramScheduler::spawn(NarrowDatagrams(send), CancellationToken::new());
        vn.register_peer_connection(peer, &rx, scheduler);
        let stable = rx.stable_id();
        let handle = vn
            .control_snapshot(peer, stable)
            .unwrap()
            .l1_handle
            .unwrap();
        let grant = VnControlSnapshot {
            sequence: 1,
            l1_handle: Some(23),
            bindings: Default::default(),
            ready_offers: Default::default(),
            confirmed_return_handles: Default::default(),
        };
        vn.receive_control(peer, stable, grant.clone());
        vn.receive_control(
            peer,
            stable,
            VnControlSnapshot {
                sequence: 2,
                ..grant
            },
        );
        let frame = tokio::time::timeout(Duration::from_secs(2), receive.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding_handle(&frame).unwrap(), 23);
        assert_eq!(
            &frame[miocube_core::virtual_network::fragment::SINGLE_HEADER..],
            request.as_slice()
        );
        assert_eq!(vn.status().active_conntrack_flows, 1);
        assert!(receive.try_recv().is_err());

        let reply = build_transport_reply(
            dst,
            src,
            VnProto::Udp,
            &[0, 20, 0, 10, 0, 0, 0, 0],
            b"return",
        )
        .unwrap();
        let frame = Bytes::from(
            encode_datagrams(1, handle, &reply, 1200)
                .unwrap()
                .pop()
                .unwrap(),
        );
        {
            let _state = vn.state.lock().unwrap();
            let _peers = vn.peers.write().unwrap();
            vn.try_receive_datagram(peer, stable.wrapping_add(1), frame.clone());
            vn.try_receive_datagram(peer, stable, frame);
        }
        assert_eq!(vn.stale_frames.load(Ordering::Relaxed), 1);
        assert_eq!(vn.inbound_congestion_drops.load(Ordering::Relaxed), 0);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), host.recv_inbound())
                .await
                .unwrap()
                .unwrap(),
            reply
        );
        vn.unregister_peer_connection(peer, stable);
        vn.handle_outbound(request).await;
        {
            let mut state = vn.state.lock().unwrap();
            assert!(state.first_sends.contains_key(&peer));
            vn.advance_epoch(&mut state);
            assert!(state.first_sends.is_empty());
        }
        vn.close().await;
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn host_l1_enforces_queue_and_table_admission_without_displacing_live_flows() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let services = crate::native_services::NativeServices::load(&node)
            .await
            .unwrap();
        let access = services.access(&node).await.unwrap();
        let vn = NativeVirtualNetwork::open(&node, &access, false, true).unwrap();
        let local = access.local;
        let (anchor, mut policy, signer) = policy_fixture(local);
        let peer = policy.local;
        apply_rule(
            anchor,
            &mut policy,
            &signer,
            ServiceAction::SetVirtualIpRule {
                provider: peer,
                peer: local,
                selector: VirtualIpSelector::default(),
                effect: Some(VnRuleEffect::Allow),
            },
        );
        let raw = mtu_udp_packet(1234);
        let mut request = parse_unicast_l3_packet(&raw).unwrap();
        let now = Instant::now();
        {
            let mut state = vn.state.lock().unwrap();
            state.policy.acl = policy.ledger.virtual_network_acl(local);
            // No await on this current-thread runtime: the writer cannot drain the queue.
            let (send, _receive) = mpsc::channel(1);
            let scheduler =
                DatagramScheduler::spawn(NarrowDatagrams(send), CancellationToken::new());
            let enqueue = |id, bytes: &[u8]| {
                enqueue_inner_packet(
                    &scheduler,
                    0,
                    1,
                    bytes,
                    VnSendTag {
                        policy_epoch: 1,
                        l1_flow: Some(id),
                        route_id: None,
                        offer_id: None,
                        lan_target: None,
                    },
                )
                .is_ok()
            };
            for _ in 0..MAX_NORMAL_QUEUE_PACKETS {
                assert_eq!(
                    state.send_l1(peer, &request, now, |id| enqueue(id, &raw)),
                    L1Send::Queued
                );
            }
            let later = now + Duration::from_secs(59);
            assert_eq!(
                state.send_l1(peer, &request, later, |id| enqueue(id, &raw)),
                L1Send::QueueRefused
            );
            let other = mtu_udp_packet(1);
            let new_request = parse_unicast_l3_packet(&other).unwrap();
            assert_eq!(
                state.send_l1(peer, &new_request, later, |id| enqueue(id, &other)),
                L1Send::QueueRefused
            );
            assert_eq!(state.l1.active_count(later), 1);
            assert_eq!(state.l1.active_count(now + Duration::from_secs(60)), 0);

            state.clear_flows();
            for port in 1..=MAX_CONNTRACK_FLOWS as u16 {
                request.src_port = Some(port);
                assert_eq!(
                    state.l1.evaluate_outbound(peer, &request, now),
                    OutboundDecision::InitiateFlow
                );
            }
            request.src_port = Some(MAX_CONNTRACK_FLOWS as u16 + 1);
            assert_eq!(
                state.send_l1(peer, &request, now, |_| panic!("full table reached queue")),
                L1Send::Denied
            );
            let reply = ParsedPacket {
                src: request.dst,
                dst: request.src,
                src_port: request.dst_port,
                dst_port: Some(1),
                ..request
            };
            assert_eq!(
                state.l1.evaluate_inbound_directional(
                    peer,
                    &reply,
                    |dir, _, _| dir == FlowDirection::OutboundInitiated,
                    1,
                    now
                ),
                FlowDecision::AllowReturn
            );
        }
        assert_eq!(vn.status().active_conntrack_flows, MAX_CONNTRACK_FLOWS);
        vn.close().await;
        assert_eq!(vn.status().active_conntrack_flows, 0);
    }

    #[tokio::test]
    async fn runtime_round_trips_mtu_packet_through_four_datagrams() {
        let (send, mut receive) = mpsc::channel(usize::from(MAX_TUNNEL_FRAGMENTS));
        let scheduler = DatagramScheduler::spawn(NarrowDatagrams(send), CancellationToken::new());
        let packet = mtu_udp_packet(1234);

        assert!(
            enqueue_inner_packet(
                &scheduler,
                7,
                0,
                &packet,
                VnSendTag {
                    policy_epoch: 1,
                    l1_flow: None,
                    route_id: None,
                    offer_id: None,
                    lan_target: None,
                }
            )
            .is_ok()
        );
        let peer = SigningKey::generate().verifying_key();
        let now = Instant::now();
        let mut fragments = Vec::new();
        for _ in 0..4 {
            let frame = tokio::time::timeout(Duration::from_secs(2), receive.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(frame.len() <= MIN_DATAGRAM_BUDGET);
            assert_eq!(frame[17], 4);
            fragments.push(frame);
        }
        let mut reassembly = ReassemblyTable::default();
        for frame in fragments[1..].iter().rev() {
            assert!(reassembly.ingest(peer, frame, now).unwrap().is_none());
        }
        let rebuilt = reassembly
            .ingest(peer, &fragments[0], now)
            .unwrap()
            .unwrap();
        assert_eq!(rebuilt, packet);
        assert_eq!(
            parse_unicast_l3_packet(&rebuilt).unwrap().dst,
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2))
        );
    }

    pub(super) fn policy_fixture(
        consumer: VerifyingKey,
    ) -> (NetworkAnchor, ServiceAccess, SigningKey) {
        let root = SigningKey::generate();
        let root_id = root.verifying_key();
        let provider = SigningKey::generate();
        let local = provider.verifying_key();
        let genesis = Header::<ManagementExtension>::builder()
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [1; 16],
                    group: GroupsExtensionArgs {
                        group_id: root_id,
                        action: GroupAction::Create {
                            initial_members: vec![
                                (GroupMember::Individual(root_id), Access::manage()),
                                (GroupMember::Individual(local), Access::manage()),
                            ],
                        },
                        dependencies: Vec::new(),
                    },
                },
            )
            .encode();
        let anchor = NetworkAnchor {
            root: root_id,
            genesis: Hash::digest(&genesis),
        };
        let mut auth = ManagementAuth::new(anchor);
        auth.accept(&genesis).unwrap();
        let admit_consumer = Header::<ManagementExtension>::builder()
            .build(
                &provider,
                ManagementExtension {
                    version: 1,
                    log_id: [2; 16],
                    group: GroupsExtensionArgs {
                        group_id: root_id,
                        action: GroupAction::Add {
                            member: GroupMember::Individual(consumer),
                            access: Access::read(),
                        },
                        dependencies: auth.tips(),
                    },
                },
            )
            .encode();
        auth.accept(&admit_consumer).unwrap();
        let access = ServiceAccess {
            local,
            auth,
            ledger: ServiceLedger::for_network(anchor),
        };
        (anchor, access, provider)
    }

    fn apply_rule(
        anchor: NetworkAnchor,
        access: &mut ServiceAccess,
        signer: &SigningKey,
        action: ServiceAction,
    ) {
        let record = access
            .ledger
            .author(anchor, &access.auth, signer, action)
            .unwrap();
        access.ledger = access
            .ledger
            .merge(anchor, &access.auth, &[record])
            .unwrap();
    }

    pub(super) fn approve_test_route(
        anchor: NetworkAnchor,
        access: &mut ServiceAccess,
        provider: &SigningKey,
        name: &str,
    ) -> Hash {
        let signed = access
            .sign_subnet_offer(
                provider,
                access.local,
                "192.168.1.0/24".parse().unwrap(),
                Some(name.into()),
                None,
                100,
                None,
            )
            .unwrap();
        let id = Hash::digest(&signed);
        access.ledger = access
            .ledger
            .merge(anchor, &access.auth, &[signed])
            .unwrap();
        let signed = access
            .sign_subnet_approval(
                provider,
                id,
                name.into(),
                derive_site_id(&anchor, name),
                100,
                None,
            )
            .unwrap();
        access.ledger = access
            .ledger
            .merge(anchor, &access.auth, &[signed])
            .unwrap();
        id
    }

    #[test]
    fn ledger_queries_match_provider_and_consumer_forwarding_acls() {
        let consumer = SigningKey::generate().verifying_key();
        let (anchor, mut access, signer) = policy_fixture(consumer);
        let provider = access.local;
        let route = "office";
        let offer = approve_test_route(anchor, &mut access, &signer, route);
        let dns = VirtualIpSelector {
            proto: Some(VnProto::Udp),
            port_start: Some(53),
            port_end: Some(53),
        };
        let prefix: Ipv4Cidr = "192.168.1.0/24".parse().unwrap();
        for (selector, effect, sub_prefix) in [
            (VirtualIpSelector::default(), VnRuleEffect::Allow, None),
            (
                dns,
                VnRuleEffect::Deny,
                Some("192.168.1.0/25".parse().unwrap()),
            ),
        ] {
            apply_rule(
                anchor,
                &mut access,
                &signer,
                ServiceAction::SetVirtualIpRule {
                    provider,
                    peer: consumer,
                    selector,
                    effect: Some(effect),
                },
            );
            apply_rule(
                anchor,
                &mut access,
                &signer,
                ServiceAction::SetSubnetRule {
                    provider,
                    peer: consumer,
                    route_id: route.into(),
                    site_id: Some(derive_site_id(&anchor, route)),
                    approved_prefix: Some(prefix),
                    sub_prefix,
                    selector,
                    effect: Some(effect),
                },
            );
        }
        let inbound = access.ledger.virtual_network_acl(provider);
        let outbound = access.ledger.virtual_network_acl(consumer);
        for (proto, port, expected) in [
            (VnProto::Udp, 53, false),
            (VnProto::Tcp, 53, true),
            (VnProto::Udp, 54, true),
        ] {
            let query = access.permits_virtual_ip(consumer, proto, Some(port));
            assert_eq!(query, expected);
            assert_eq!(
                inbound.allows_l1(FlowDirection::InboundInitiated, consumer, proto, Some(port)),
                query
            );
            assert_eq!(
                outbound.allows_l1(
                    FlowDirection::OutboundInitiated,
                    provider,
                    proto,
                    Some(port)
                ),
                query
            );
            assert!(!inbound.allows_l1(
                FlowDirection::OutboundInitiated,
                consumer,
                proto,
                Some(port)
            ));
        }
        for (route_id, host, port, expected) in [
            (route, 10, 53, false),
            (route, 10, 54, true),
            (route, 150, 53, true),
            (route, 255, 54, false),
            ("other", 150, 53, false),
        ] {
            let target = (Ipv4Addr::new(192, 168, 1, host), VnProto::Udp, Some(port));
            let query = access.permits_subnet(consumer, route_id, target.0, target.1, target.2);
            assert_eq!(query, expected);
            for acl in [&inbound, &outbound] {
                assert_eq!(
                    acl.allows_subnet(provider, consumer, route_id, target),
                    query
                );
            }
        }

        apply_rule(
            anchor,
            &mut access,
            &signer,
            ServiceAction::RevokeSubnetOffer { offer_id: offer },
        );
        let target = (Ipv4Addr::new(192, 168, 1, 150), VnProto::Udp, Some(53));
        let query = access.permits_subnet(consumer, route, target.0, target.1, target.2);
        assert!(!query);
        for local in [provider, consumer] {
            let updated = access.ledger.virtual_network_acl(local);
            assert_eq!(
                updated.allows_subnet(provider, consumer, route, target),
                query
            );
        }
    }

    #[test]
    fn effective_policy_diff_ignores_file_acl_and_scopes_subnet_edits() {
        let consumer = SigningKey::generate().verifying_key();
        let (anchor, mut access, provider) = policy_fixture(consumer);
        let local = access.local;
        let apply =
            |access: &mut ServiceAccess, action| apply_rule(anchor, access, &provider, action);
        for name in ["office", "lab"] {
            approve_test_route(anchor, &mut access, &provider, name);
        }
        let edit_subnet = |route_id: &str, effect| ServiceAction::SetSubnetRule {
            site_id: Some(derive_site_id(&anchor, route_id)),
            approved_prefix: Some("192.168.1.0/24".parse().unwrap()),
            provider: local,
            peer: consumer,
            route_id: route_id.into(),
            sub_prefix: None,
            selector: VirtualIpSelector {
                proto: Some(VnProto::Udp),
                port_start: None,
                port_end: None,
            },
            effect,
        };
        apply(
            &mut access,
            edit_subnet("office", Some(VnRuleEffect::Allow)),
        );
        apply(&mut access, edit_subnet("lab", Some(VnRuleEffect::Allow)));
        let before = access.ledger.virtual_network_acl(local);
        assert_eq!(
            VnPolicySnapshot::default().changed_subnets(&before).len(),
            2
        );

        let signed_count = access.ledger.signed_record_count();
        apply(
            &mut access,
            ServiceAction::SetRule {
                provider: local,
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: true,
                    ..Default::default()
                },
            },
        );
        assert_eq!(access.ledger.signed_record_count(), signed_count + 1);
        assert_eq!(before, access.ledger.virtual_network_acl(local));

        apply(&mut access, edit_subnet("office", None));
        let after = access.ledger.virtual_network_acl(local);
        assert_eq!(
            before.changed_subnets(&after),
            BTreeSet::from([(local, consumer, "office".into())])
        );
        let target = (Ipv4Addr::new(192, 168, 1, 25), VnProto::Udp, Some(53));
        assert!(before.allows_subnet(local, consumer, "office", target));
        assert!(!after.allows_subnet(local, consumer, "office", target));
        assert!(after.allows_subnet(local, consumer, "lab", target));
        assert!(before.changed_l1(&after).is_empty());
    }
}

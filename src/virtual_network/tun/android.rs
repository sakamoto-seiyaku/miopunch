//! Android owns VPN consent and interface construction; Rust owns detached packet fds.

#[path = "unix_packet.rs"]
mod unix_packet;

use std::{
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr},
    os::fd::{BorrowedFd, OwnedFd},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Poll, ready},
};

use miocube_core::virtual_network::ip_pool::{VirtualNetworkPool, decode_via6};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use tokio::{
    io::{Interest, unix::AsyncFd},
    runtime::Handle,
    sync::{Mutex as AsyncMutex, watch},
    task::spawn_blocking,
};

use super::super::lan_forward::{LanInterfaceBinding, SnatFlowMeta};
use super::{
    AndroidExitBinding, BoxFuture, ExitCandidate, HostNetworkInventory, MIOCUBE_TUN_MTU,
    TunAddressConfig, TunApplied, TunConfig, TunDesired, TunDriver, TunError, TunIdentity,
    TunRoute, TunRouteIntent, bump_roaming, closed, register_fd,
};
use crate::native_client::AndroidLinkSnapshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidTunSpec {
    pub mtu: u16,
    pub addresses: TunAddressConfig,
    pub lease_generation: u64,
    pub routes: Vec<TunRouteIntent>,
    pub pool: Option<VirtualNetworkPool>,
    pub session_name: String,
}

/// The bridge adopts the result of `detachFd()` with `OwnedFd::from_raw_fd`.
/// It must neither close that descriptor itself nor retain another owning copy.
pub struct AndroidTunLease {
    pub fd: OwnedFd,
}

/// The capture stamp also dates explicit invalidations (snapshot = None).
pub struct AndroidObservation {
    pub wifi_epoch: u64,
    pub sequence: u64,
    pub snapshot: Option<AndroidNetworkInventory>,
}

impl AndroidObservation {
    /// The bridge captures both numbers before enumeration, independently of
    /// the JSON body. Missing bodies and decode failures retire the old sample;
    /// a successful empty inventory is authoritative. Never stamp at delivery.
    pub fn from_sample<E>(
        wifi_epoch: u64,
        sequence: u64,
        sample: Option<Result<AndroidNetworkInventory, E>>,
    ) -> Self {
        Self {
            wifi_epoch,
            sequence,
            snapshot: sample.and_then(Result::ok),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AndroidNetworkInventory {
    pub interfaces: Vec<AndroidLinkSnapshot>,
    pub identity: Option<(u64, String, u32)>,
    pub physical_subnets: Vec<ExitCandidate>,
    pub physical_prefixes: Vec<TunRoute>,
    pub overlay_prefixes: Vec<(String, IpAddr, u8)>,
    pub local_ips: Vec<IpAddr>,
}

impl AndroidNetworkInventory {
    fn validated(mut self, wifi_epoch: u64) -> Self {
        use super::Ipv4Cidr;
        let private = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]
            .map(|range| range.parse::<Ipv4Cidr>().unwrap());
        self.physical_subnets.retain(|candidate| {
            let nic = &candidate.physical;
            let prefix = nic.cidr;
            let overlay_conflict = self.overlay_prefixes.iter().any(|(_, ip, len)| {
                let IpAddr::V4(ip) = ip else { return false };
                Ipv4Cidr::new(*ip, *len).is_ok_and(|overlay| overlay.overlaps(&prefix))
            });
            private.iter().any(|range| prefix.is_subnet_of(range))
                && !overlay_conflict
                && nic.on_link
                && !nic.interface_name.is_empty()
                && nic.interface_index > 0
                && prefix.contains_unicast_host(nic.local_ip)
                && self.local_ips.contains(&IpAddr::V4(nic.local_ip))
                && candidate.android.is_some_and(|id| {
                    id.network_handle != 0 && (1..=wifi_epoch).contains(&id.network_generation)
                })
        });
        self.local_ips.sort_unstable();
        self.local_ips.dedup();
        self.physical_prefixes.sort_unstable();
        self.physical_prefixes.dedup();
        self.overlay_prefixes.sort_unstable();
        self.overlay_prefixes.dedup();
        self.physical_subnets.sort_by(|a, b| {
            candidate_key(a)
                .cmp(&candidate_key(b))
                .then_with(|| a.physical.metric.cmp(&b.physical.metric))
        });
        self.physical_subnets.dedup();
        for link in &mut self.interfaces {
            link.addresses.sort_unstable();
            link.addresses.dedup();
        }
        self.interfaces
            .sort_by(|a, b| link_key(a).cmp(&link_key(b)));
        self
    }
}

fn candidate_key(entry: &ExitCandidate) -> (u64, u64, u32, &str, Ipv4Addr, super::Ipv4Cidr) {
    let network = entry.android.expect("validated Wi-Fi candidate");
    let nic = &entry.physical;
    (
        network.network_handle,
        network.network_generation,
        nic.interface_index,
        &nic.interface_name,
        nic.local_ip,
        nic.cidr,
    )
}

fn link_key(link: &AndroidLinkSnapshot) -> (&str, Option<u32>, bool, bool, &[(IpAddr, u8)]) {
    (
        &link.name,
        link.index,
        link.is_default,
        link.overlay,
        &link.addresses,
    )
}

pub trait AndroidVpnHost: Send + Sync {
    /// Probe prerequisites without prompting for consent or creating an interface.
    fn check_support(&self) -> io::Result<()>;
    /// Hosts with a staged startup override this and wake reconciliation on commit.
    /// Membership and consent still belong to reconfigure_tun.
    fn activation_ready(&self) -> bool {
        true
    }
    /// Establish a replacement with this package disallowed. Transfer the detached fd once.
    fn reconfigure_tun(&self, spec: &AndroidTunSpec) -> io::Result<AndroidTunLease>;
    /// Release service-side state. Safe before establishment and after onRevoke.
    fn close_tun(&self, lease_generation: u64) -> io::Result<()>;
    /// Return Ok(from_sample(...)) even on a dated failure. Err means no
    /// trustworthy capture stamp; it must not overwrite a newer push.
    fn network_inventory(&self) -> io::Result<AndroidObservation>;
    /// Synchronous netwatch store only. Must not reenter the registry.
    fn publish_interfaces(&self, links: Option<Vec<AndroidLinkSnapshot>>);
    fn schedule_refresh(&self);
    /// Synchronously select the exact Network, protect the socket and recheck
    /// both lifetimes. The descriptor must not escape this call.
    fn bind_lan_socket(
        &self,
        fd: BorrowedFd<'_>,
        network: AndroidExitBinding,
        vpn_lease_generation: u64,
    ) -> io::Result<()>;
}

#[derive(Default)]
struct Registry {
    host: Option<Arc<dyn AndroidVpnHost>>,
    active: Weak<Shared>,
    inventory: Option<AndroidNetworkInventory>,
    verified: Vec<(u64, LanInterfaceBinding)>,
    binding_revision: u64,
    sampled_epoch: u64,
    sequence: u64,
    wifi_epoch: u64,
    exits: Weak<super::super::NativeVirtualNetwork>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
static ROAMING: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

pub fn register_android_vpn_host(host: Arc<dyn AndroidVpnHost>) {
    let mut registry = REGISTRY.lock().unwrap();
    host.publish_interfaces(None);
    registry.host = Some(host);
    registry.inventory = None;
    registry.invalidate_probes();
    bump_roaming(&ROAMING);
}

pub fn unregister_android_vpn_host() {
    let mut registry = REGISTRY.lock().unwrap();
    if let Some(host) = registry.host.take() {
        host.publish_interfaces(None);
    }
    registry.inventory = None;
    registry.invalidate_probes();
    drop(registry);
    fence_exits();
    bump_roaming(&ROAMING);
}

static NEXT_LEASE: AtomicU64 = AtomicU64::new(1);
// Consent belongs to the Android application, not the current driver or host lease.
static REVOKED: AtomicBool = AtomicBool::new(false);

pub fn reauthorization_required() -> bool {
    REVOKED.load(Ordering::Acquire)
}

pub(in crate::virtual_network) fn set_revoked(revoked: bool) {
    REVOKED.store(revoked, Ordering::Release);
}

pub fn clear_revocation() {
    set_revoked(false);
}

fn active_owner() -> Option<Arc<Shared>> {
    REGISTRY.lock().unwrap().active.upgrade()
}

pub(in crate::virtual_network) fn watch_exits(owner: Weak<super::super::NativeVirtualNetwork>) {
    REGISTRY.lock().unwrap().exits = owner;
}

fn exit_owner() -> Option<Arc<super::super::NativeVirtualNetwork>> {
    REGISTRY.lock().unwrap().exits.upgrade()
}

fn fence_exits() {
    if let Some(owner) = exit_owner() {
        owner.fence_android_exits();
    }
}

/// Fence a local offer command while it waits for the Android worker.
pub fn wifi_epoch() -> u64 {
    REGISTRY.lock().unwrap().wifi_epoch
}

/// HostService batches snapshots. Fence loss separately, before a replacement
/// with the same handle can be included in the next inventory.
pub fn on_wifi_changed(handle: u64, epoch: u64) {
    {
        let mut registry = REGISTRY.lock().unwrap();
        if epoch < registry.wifi_epoch {
            return;
        }
        if epoch > registry.wifi_epoch
            && let Some(host) = &registry.host
        {
            host.publish_interfaces(None);
        }
        registry.wifi_epoch = epoch;
        registry.invalidate_probes();
        if let Some(snapshot) = &mut registry.inventory {
            snapshot.physical_subnets.retain(|entry| {
                entry
                    .android
                    .is_some_and(|id| id.network_handle != handle || id.network_generation >= epoch)
            });
        }
    }
    fence_exits();
    bump_roaming(&ROAMING);
}

pub(in crate::virtual_network) fn binding_failed(
    pin: &LanInterfaceBinding,
    flow: &SnatFlowMeta,
    reason: &io::Error,
) {
    REGISTRY.lock().unwrap().invalidate_probes();
    if let Some(owner) = exit_owner() {
        owner.android_binding_failed(pin, flow, reason);
    }
}

fn active_lease() -> Option<(Arc<Shared>, u64)> {
    let owner = active_owner()?;
    let generation = {
        let state = owner.io.lock().unwrap();
        if state.rebuilding || state.packet.is_none() {
            return None;
        }
        state.generation?
    };
    Some((owner, generation))
}

// Lock order matches identity publication. The callback must be a single
// nonblocking socket poll; no platform/JNI call or owner re-entry is allowed.
pub(in crate::virtual_network) fn with_binding<T>(
    pin: &LanInterfaceBinding,
    dst: Option<Ipv4Addr>,
    submit: impl FnOnce(u64) -> T,
) -> Option<T> {
    let registry = REGISTRY.lock().unwrap();
    let owner = registry.active.upgrade()?;
    if !Arc::ptr_eq(registry.host.as_ref()?, &owner.host) {
        return None;
    }
    let network = pin.android?;
    let key = (
        network.network_handle,
        network.network_generation,
        pin.interface_index,
        pin.interface_name.as_str(),
        pin.local_ip,
        pin.subnet,
    );
    let snapshot = registry.inventory.as_ref()?;
    if dst.is_some_and(|ip| snapshot.local_ips.binary_search(&IpAddr::V4(ip)).is_ok())
        || snapshot
            .physical_subnets
            .binary_search_by(|e| candidate_key(e).cmp(&key))
            .is_err()
    {
        return None;
    }
    let state = owner.io.lock().unwrap();
    if state.rebuilding || state.packet.is_none() {
        return None;
    }
    Some(submit(state.generation?))
}

pub(in crate::virtual_network) fn current_binding(
    pin: &LanInterfaceBinding,
    dst: Option<Ipv4Addr>,
) -> bool {
    with_binding(pin, dst, |_| ()).is_some()
}

/// Reuse only successful capability probes, never a socket or a failed
/// observation. Real flow creation still binds and protects every descriptor.
pub(in crate::virtual_network) fn probe_once(
    pin: &LanInterfaceBinding,
    probe: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let lease = || {
        with_binding(pin, None, |id| id).ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    };
    let generation = lease()?;
    let revision = {
        let registry = REGISTRY.lock().unwrap();
        if registry
            .verified
            .iter()
            .any(|(id, p)| *id == generation && p == pin)
        {
            return Ok(());
        }
        registry.binding_revision
    };
    probe()?;
    if lease()? != generation {
        return Err(io::ErrorKind::NotConnected.into());
    }
    let mut registry = REGISTRY.lock().unwrap();
    if revision != registry.binding_revision {
        return Err(io::ErrorKind::Interrupted.into());
    }
    registry
        .verified
        .retain(|(id, p)| *id == generation && p != pin);
    registry.verified.push((generation, pin.clone()));
    Ok(())
}

pub(in crate::virtual_network) fn bind_socket(
    fd: BorrowedFd<'_>,
    pin: &LanInterfaceBinding,
) -> io::Result<()> {
    let unavailable = || io::Error::new(io::ErrorKind::NotConnected, "Android VPN 尚未就绪");
    let (owner, generation) = active_lease().ok_or_else(unavailable)?;
    let network = pin
        .android
        .filter(|_| current_binding(pin, None))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "Wi-Fi 已变更，请重新确认网段",
            )
        })?;
    owner.host.bind_lan_socket(fd, network, generation)?;
    if active_lease().is_none_or(|(_, live)| live != generation) {
        return Err(unavailable());
    }
    if !current_binding(pin, None) {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "Wi-Fi 已变更，请重新确认网段",
        ));
    }
    Ok(())
}

pub fn on_vpn_revoked(generation: u64) {
    if let Some(shared) = active_owner()
        && shared.stop(Some(generation), true)
    {
        fence_exits();
    }
}

pub fn on_vpn_destroyed(generation: u64) {
    if let Some(shared) = active_owner()
        && shared.stop(Some(generation), false)
    {
        fence_exits();
    }
}

pub fn suspend_data_plane() {
    if let Some(shared) = active_owner()
        && shared.stop(None, false)
    {
        fence_exits();
    }
}

fn update_interface_identity(shared: &Shared, generation: u64, name: String, index: u32) {
    if name.is_empty() || index == 0 {
        return;
    }
    let mut state = shared.io.lock().unwrap();
    if state.generation != Some(generation) || *shared.shutdown.borrow() {
        return;
    }
    let identity = TunIdentity {
        name,
        index,
        mtu: MIOCUBE_TUN_MTU,
    };
    state.identity = Some(identity);
}

/// Push and pull observations share the same commit point with Wi-Fi loss.
/// No platform enumeration, exit fencing or endpoint work under the registry lock.
pub fn publish_android_observation(observation: AndroidObservation) {
    commit_observation(observation, None);
}

fn commit_observation(
    observation: AndroidObservation,
    query: Option<&Arc<dyn AndroidVpnHost>>,
) -> bool {
    let AndroidObservation {
        wifi_epoch,
        sequence,
        snapshot,
    } = observation;
    let next = snapshot.map(|snapshot| snapshot.validated(wifi_epoch));
    let mut registry = REGISTRY.lock().unwrap();
    let Some(host) = registry.host.clone() else {
        return false;
    };
    if wifi_epoch < registry.wifi_epoch
        || sequence <= registry.sequence
        || query.is_some_and(|source| !Arc::ptr_eq(source, &host))
    {
        return false;
    }
    let epoch_changed = registry.sampled_epoch != wifi_epoch;
    let had_inventory = registry.inventory.is_some();
    let (links_changed, routes_changed) = match (&registry.inventory, &next) {
        (Some(old), Some(new)) if !epoch_changed => (
            !old.interfaces
                .iter()
                .map(link_key)
                .eq(new.interfaces.iter().map(link_key)),
            old.identity != new.identity
                || old.local_ips != new.local_ips
                || old.physical_subnets != new.physical_subnets
                || old.physical_prefixes != new.physical_prefixes
                || old.overlay_prefixes != new.overlay_prefixes,
        ),
        (None, None) if !epoch_changed => (false, false),
        _ => (true, true),
    };
    registry.wifi_epoch = wifi_epoch;
    registry.sampled_epoch = wifi_epoch;
    registry.sequence = sequence;
    if !links_changed && !routes_changed {
        return true;
    }
    if let Some((generation, name, index)) = next.as_ref().and_then(|s| s.identity.as_ref())
        && let Some(shared) = registry.active.upgrade()
    {
        update_interface_identity(&shared, *generation, name.clone(), *index);
    }
    if links_changed {
        host.publish_interfaces(next.as_ref().map(|s| s.interfaces.clone()));
    }
    registry.invalidate_probes();
    registry.inventory = next;
    drop(registry);
    // A cache fill must not cancel the very VN probe that requested it.
    if routes_changed && (query.is_none() || had_inventory) {
        fence_exits();
        bump_roaming(&ROAMING);
    }
    if links_changed {
        host.schedule_refresh();
    }
    true
}

impl Registry {
    fn invalidate_probes(&mut self) {
        self.verified.clear();
        self.binding_revision = self.binding_revision.wrapping_add(1);
    }

    fn current_inventory(&self) -> Option<&AndroidNetworkInventory> {
        self.inventory
            .as_ref()
            .filter(|_| self.sampled_epoch == self.wifi_epoch)
    }

    fn host(&self) -> io::Result<Arc<dyn AndroidVpnHost>> {
        self.host.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "Android VPN host is not registered",
            )
        })
    }
}

pub(super) fn check_support() -> io::Result<()> {
    let host = REGISTRY.lock().unwrap().host()?;
    host.check_support()
}

fn network_inventory() -> io::Result<AndroidNetworkInventory> {
    // Only blocking cache misses serialize. Pushes and loss fences never
    // wait for an enumeration, and a waiting pull consumes their result.
    static PULL: Mutex<()> = Mutex::new(());
    if let Some(snapshot) = REGISTRY.lock().unwrap().current_inventory() {
        return Ok(snapshot.clone());
    }
    let _pull = PULL.lock().unwrap();
    let host = {
        let registry = REGISTRY.lock().unwrap();
        if let Some(snapshot) = registry.current_inventory() {
            return Ok(snapshot.clone());
        }
        registry.host()?
    };
    let observation = match host.network_inventory() {
        Ok(observation) => observation,
        Err(error) => {
            return REGISTRY
                .lock()
                .unwrap()
                .current_inventory()
                .cloned()
                .ok_or(error);
        }
    };
    let accepted = commit_observation(observation, Some(&host));
    let registry = REGISTRY.lock().unwrap();
    registry.current_inventory().cloned().ok_or_else(|| {
        if accepted {
            io::Error::other("Android network inventory unavailable")
        } else {
            io::Error::new(io::ErrorKind::WouldBlock, "Wi-Fi inventory superseded")
        }
    })
}

pub(in crate::virtual_network) fn cached_inventory() -> io::Result<Vec<(String, IpAddr, u8)>> {
    REGISTRY
        .lock()
        .unwrap()
        .current_inventory()
        .map(|snapshot| snapshot.overlay_prefixes.clone())
        .ok_or_else(|| io::Error::other("Android network inventory unavailable"))
}

pub(in crate::virtual_network) fn inventory() -> io::Result<HostNetworkInventory> {
    let snapshot = network_inventory()?;
    Ok(HostNetworkInventory {
        physical_subnets: snapshot.physical_subnets,
        physical_prefixes: snapshot.physical_prefixes,
        overlay_prefixes: snapshot.overlay_prefixes,
        local_ips: snapshot.local_ips,
    })
}

fn validate_android_routes(
    routes: &[TunRouteIntent],
    pool: Option<VirtualNetworkPool>,
) -> io::Result<()> {
    super::validated_routes(routes, true)?;
    for route in routes {
        let valid = match route {
            TunRouteIntent::L1PeerHost(TunRoute::V4(cidr)) => {
                let ip = cidr.addr();
                !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_broadcast()
            }
            TunRouteIntent::L1PeerHost(TunRoute::V6(cidr)) => {
                let ip = cidr.addr();
                !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && ip.to_ipv4_mapped().is_none()
            }
            TunRouteIntent::L3Via6Subnet(cidr) => {
                cidr.prefix_len() == 96
                    && pool.is_some_and(|pool| {
                        pool.validate().is_ok() && decode_via6(&pool, cidr.addr()).is_some()
                    })
            }
            TunRouteIntent::L3BareSubnet(_) => false,
        };
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid Android route: {route:?}"),
            ));
        }
    }
    Ok(())
}

pub(super) struct AndroidTun {
    shared: Arc<Shared>,
    read: AsyncMutex<()>,
    write: AsyncMutex<()>,
    runtime: Handle,
}

struct Shared {
    host: Arc<dyn AndroidVpnHost>,
    session_name: String,
    control: Mutex<Control>,
    io: Mutex<PacketState>,
    fd_gen: watch::Sender<u64>,
    shutdown: watch::Sender<bool>,
    revoked: AtomicBool,
}

#[derive(Default)]
struct Control {
    applied_spec: Option<AndroidTunSpec>,
    retiring_generation: Option<u64>,
}

#[derive(Default)]
struct PacketState {
    packet: Option<PacketIo>,
    generation: Option<u64>,
    identity: Option<TunIdentity>,
    // establish() can deactivate the old kernel interface before the host returns.
    // Park packet operations for this interval instead of reporting a spurious EOF.
    rebuilding: bool,
}

impl PacketState {
    fn identity(&self) -> TunIdentity {
        self.identity.clone().unwrap_or(TunIdentity {
            name: String::new(),
            index: 0,
            mtu: MIOCUBE_TUN_MTU,
        })
    }

    fn applied(&self) -> TunApplied {
        TunApplied {
            identity: self.identity(),
            active: self.packet.is_some(),
            lease_generation: self.packet.as_ref().and(self.generation),
        }
    }
}

struct PacketIo {
    fd: AsyncFd<OwnedFd>,
    read_buf: Vec<u8>,
}

impl PacketIo {
    fn new(lease: AndroidTunLease) -> io::Result<Self> {
        let flags = fcntl_getfl(&lease.fd)?;
        fcntl_setfl(&lease.fd, flags | OFlags::NONBLOCK)?;
        Ok(Self {
            fd: register_fd(lease.fd)?,
            read_buf: vec![0; usize::from(u16::MAX) + 40],
        })
    }
}

impl Shared {
    fn check_open(&self) -> io::Result<()> {
        if !*self.shutdown.borrow() {
            Ok(())
        } else if self.revoked.load(Ordering::Acquire) {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Android VPN revoked",
            ))
        } else {
            Err(closed())
        }
    }

    fn stop(&self, generation: Option<u64>, revoked: bool) -> bool {
        // Do not wait for establish/Java while holding the packet lock.
        let mut state = self.io.lock().unwrap();
        if *self.shutdown.borrow() || (generation.is_some() && state.generation != generation) {
            return false;
        }
        if revoked {
            self.revoked.store(true, Ordering::Release);
            set_revoked(true);
        }
        state.packet.take();
        self.shutdown.send_replace(true);
        bump_roaming(&ROAMING);
        true
    }

    fn retire_slot(&self, control: &mut Control) -> io::Result<()> {
        {
            let mut state = self.io.lock().unwrap();
            state.packet.take();
            state.identity = None;
            if let Some(generation) = state.generation.take() {
                control.retiring_generation = Some(generation);
            }
        }
        control.applied_spec = None;
        if let Some(generation) = control.retiring_generation {
            fence_exits();
            self.host.close_tun(generation)?;
            control.retiring_generation = None;
        }
        Ok(())
    }

    fn apply_config(&self, desired: TunDesired) -> io::Result<TunApplied> {
        let TunDesired {
            addresses,
            routes,
            pool,
        } = desired;
        if addresses.ipv4.is_some_and(|ip| {
            ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast()
        }) || addresses
            .ipv6
            .is_some_and(|ip| ip.is_unspecified() || ip.is_loopback() || ip.is_multicast())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected unicast VPN addresses",
            ));
        }
        validate_android_routes(&routes, Some(pool))?;
        let activation_ready = self.host.activation_ready();
        let mut control = self.control.lock().unwrap();
        let mut spec = AndroidTunSpec {
            mtu: MIOCUBE_TUN_MTU,
            addresses,
            routes,
            pool: Some(pool),
            session_name: self.session_name.clone(),
            lease_generation: 0,
        };
        {
            let mut state = self.io.lock().unwrap();
            self.check_open()?;
            if let Some(applied) = &control.applied_spec {
                spec.lease_generation = applied.lease_generation;
                if applied == &spec && state.packet.is_some() {
                    return Ok(state.applied());
                }
            } else if spec.addresses == TunAddressConfig::default()
                && control.retiring_generation.is_none()
            {
                return Ok(state.applied());
            }
            if spec.addresses != TunAddressConfig::default()
                && state.packet.is_none()
                && !activation_ready
            {
                return Ok(state.applied());
            }
            state.rebuilding = true;
        }

        let result = (|| {
            self.retire_slot(&mut control)?;
            if spec.addresses == TunAddressConfig::default() {
                return Ok(());
            }
            {
                let mut state = self.io.lock().unwrap();
                self.check_open()?;
                if reauthorization_required() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Android VPN revoked",
                    ));
                }
                spec.lease_generation = NEXT_LEASE
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        (n <= i64::MAX as u64).then(|| n + 1)
                    })
                    .map_err(|_| io::Error::other("Android VPN lease generations exhausted"))?;
                state.generation = Some(spec.lease_generation);
            }
            let lease = self.host.reconfigure_tun(&spec);
            let mut state = self.io.lock().unwrap();
            self.check_open()?; // Drops a returned fd after a revoke during establish.
            state.packet = Some(PacketIo::new(lease?)?);
            control.applied_spec = Some(spec);
            Ok(())
        })();
        if result.is_err() {
            if let Err(error) = self.retire_slot(&mut control) {
                tracing::warn!(%error, "could not retire failed Android VPN slot");
            }
        }
        let mut state = self.io.lock().unwrap();
        state.rebuilding = false;
        bump_roaming(&self.fd_gen);
        result?;
        self.check_open()?;
        Ok(state.applied())
    }

    fn finish_close(self: &Arc<Self>) -> io::Result<()> {
        let mut control = self.control.lock().unwrap();
        let owner = Arc::downgrade(self);
        if REGISTRY.lock().unwrap().active.ptr_eq(&owner) {
            self.retire_slot(&mut control)?;
            REGISTRY.lock().unwrap().active = Weak::new();
        }
        Ok(())
    }
}

impl AndroidTun {
    pub(super) fn open(config: TunConfig) -> io::Result<Self> {
        if config.mtu != MIOCUBE_TUN_MTU {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Android VPN requires MTU 1280",
            ));
        }
        let runtime = Handle::try_current().map_err(io::Error::other)?;
        let shared = {
            let mut registry = REGISTRY.lock().unwrap();
            if registry.active.strong_count() != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "Android VPN already owned",
                ));
            }
            let shared = Arc::new(Shared {
                host: registry.host()?,
                session_name: config.interface_name,
                control: Mutex::default(),
                io: Mutex::default(),
                fd_gen: watch::channel(0).0,
                shutdown: watch::channel(false).0,
                revoked: AtomicBool::new(false),
            });
            registry.active = Arc::downgrade(&shared);
            shared
        };
        shared.host.check_support()?;
        shared.check_open()?;
        Ok(Self {
            shared,
            read: AsyncMutex::new(()),
            write: AsyncMutex::new(()),
            runtime,
        })
    }

    async fn packet_io<T>(
        &self,
        interest: Interest,
        mut operation: impl FnMut(&OwnedFd, &mut [u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        // AsyncFd retains one waker per direction. Borrow the current fd only for a poll.
        let _direction = if interest.is_readable() {
            self.read.lock().await
        } else {
            self.write.lock().await
        };
        let mut shutdown = self.shared.shutdown.subscribe();
        let mut fd_gen = self.shared.fd_gen.subscribe();
        loop {
            self.shared.check_open()?;
            tokio::select! {
                biased;
                _ = shutdown.changed() => continue,
                _ = fd_gen.changed() => continue,
                result = poll_fn(|cx| {
                    let mut state = self.shared.io.lock().unwrap();
                    self.shared.check_open()?;
                    if state.rebuilding {
                        return Poll::Pending;
                    }
                    let Some(PacketIo { fd, read_buf, .. }) = &mut state.packet else {
                        return Poll::Pending;
                    };
                    loop {
                        let mut guard = if interest.is_readable() {
                            ready!(fd.poll_read_ready(cx))?
                        } else {
                            ready!(fd.poll_write_ready(cx))?
                        };
                        match guard.try_io(|inner| operation(inner.get_ref(), read_buf)) {
                            Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Ok(result) => return Poll::Ready(result),
                            Err(_) => continue,
                        }
                    }
                }) => return result,
            }
        }
    }
}

impl TunDriver for AndroidTun {
    fn identity(&self) -> TunIdentity {
        self.shared.io.lock().unwrap().identity()
    }

    fn is_active(&self) -> bool {
        self.shared.io.lock().unwrap().packet.is_some()
    }

    fn read_packet<'a>(&'a self) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        Box::pin(self.packet_io(Interest::READABLE, unix_packet::read))
    }

    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(self.packet_io(Interest::WRITABLE, move |fd, _| {
            if rustix::io::write(fd, packet)? != packet.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short Android TUN packet write",
                ));
            }
            Ok(())
        }))
    }

    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
        Box::pin(async move {
            let shared = self.shared.clone();
            spawn_blocking(move || shared.apply_config(desired))
                .await
                .map_err(io::Error::other)?
        })
    }

    fn guarantees_physical_precedence(&self) -> bool {
        false
    }

    fn host_network_inventory(&self) -> Result<HostNetworkInventory, TunError> {
        Ok(inventory()?)
    }

    fn subscribe_roaming(&self) -> Option<watch::Receiver<u64>> {
        Some(ROAMING.subscribe())
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            self.shared.stop(None, false);
            let shared = self.shared.clone();
            spawn_blocking(move || shared.finish_close())
                .await
                .map_err(io::Error::other)?
        })
    }
}

impl Drop for AndroidTun {
    fn drop(&mut self) {
        self.shared.stop(None, false);
        if REGISTRY
            .lock()
            .unwrap()
            .active
            .ptr_eq(&Arc::downgrade(&self.shared))
        {
            let shared = self.shared.clone();
            self.runtime.spawn_blocking(move || {
                if let Err(error) = shared.finish_close() {
                    tracing::warn!(%error, "could not close Android VPN");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::atomic::AtomicU32,
        time::Duration,
    };
    use tokio::{sync::oneshot, time::timeout};

    // Lifecycle tests share the process-wide VpnService registry.
    static HOST_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

    fn active_generation() -> u64 {
        let owner = active_owner().unwrap();
        owner.io.lock().unwrap().applied().lease_generation.unwrap()
    }

    #[test]
    fn rejects_non_host_routes_and_via6_outside_the_active_encoding() {
        let pool = VirtualNetworkPool {
            ipv4: "100.64.0.0/10".parse().unwrap(),
            ipv6_ula: "fd00::/48".parse().unwrap(),
        };
        let v4 = "100.64.0.2/32".parse().unwrap();
        let v6 = "fd00::2/128".parse().unwrap();
        let site = "fd00:0:0:4601:0:1::/96".parse().unwrap();
        let valid = [
            TunRouteIntent::L1PeerHost(TunRoute::V4(v4)),
            TunRouteIntent::L1PeerHost(TunRoute::V6(v6)),
            TunRouteIntent::L3Via6Subnet(site),
        ];
        validate_android_routes(&valid, Some(pool)).unwrap();
        assert!(validate_android_routes(&valid, None).is_err());
        for invalid in [
            TunRouteIntent::L3BareSubnet(v4),
            TunRouteIntent::L3BareSubnet("192.168.1.0/24".parse().unwrap()),
            TunRouteIntent::L3BareSubnet("0.0.0.0/0".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("::/0".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("fd01:0:0:4601:0:1::/96".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("fd00:0:0:4602:0:1::/96".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("fd00:0:0:4601::/96".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("2001:db8:0:4601:0:1::/96".parse().unwrap()),
            TunRouteIntent::L3Via6Subnet("fd00:0:0:4601:0:1::/97".parse().unwrap()),
            TunRouteIntent::L1PeerHost(TunRoute::V4("0.0.0.0/0".parse().unwrap())),
            TunRouteIntent::L1PeerHost(TunRoute::V4("192.168.0.0/16".parse().unwrap())),
            TunRouteIntent::L1PeerHost(TunRoute::V6("::/0".parse().unwrap())),
            TunRouteIntent::L1PeerHost(TunRoute::V6(site)),
        ] {
            assert_eq!(
                validate_android_routes(&[valid[0].clone(), invalid], Some(pool))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[derive(Default)]
    struct MockHost {
        builds: AtomicU32,
        closes: AtomicU32,
        fail_close: AtomicBool,
        preparing: AtomicBool,
        deny_lan: AtomicBool,
        lose_on_bind: AtomicBool,
        last_close: AtomicU64,
        peer: Mutex<Option<UnixStream>>,
        inventory: Mutex<AndroidNetworkInventory>,
        links: Mutex<Vec<Option<Vec<String>>>>,
        refreshes: AtomicU32,
        stale_revoke: AtomicU64,
        revoke_during_establish: AtomicBool,
    }

    impl MockHost {
        fn capture(&self, snapshot: Option<AndroidNetworkInventory>) -> AndroidObservation {
            static SEQUENCE: AtomicU64 = AtomicU64::new(1);
            AndroidObservation {
                sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed),
                wifi_epoch: wifi_epoch(),
                snapshot,
            }
        }

        fn publish(&self, snapshot: Option<AndroidNetworkInventory>) {
            publish_android_observation(self.capture(snapshot));
        }
    }

    impl AndroidVpnHost for MockHost {
        fn activation_ready(&self) -> bool {
            !self.preparing.load(Ordering::Acquire)
        }

        fn check_support(&self) -> io::Result<()> {
            Ok(())
        }

        fn reconfigure_tun(&self, spec: &AndroidTunSpec) -> io::Result<AndroidTunLease> {
            assert_eq!(spec.mtu, 1280);
            assert_ne!(spec.addresses, TunAddressConfig::default());
            let (fd, peer) = UnixStream::pair()?;
            peer.set_nonblocking(true)?;
            *self.peer.lock().unwrap() = Some(peer);
            let index = 1 + self.builds.fetch_add(1, Ordering::Relaxed);
            if let Some(old) =
                std::num::NonZeroU64::new(self.stale_revoke.swap(0, Ordering::Relaxed))
            {
                assert!(old.get() < spec.lease_generation);
                assert_eq!(
                    active_owner().unwrap().io.lock().unwrap().generation,
                    Some(spec.lease_generation)
                );
                on_vpn_revoked(old.get());
                assert!(!reauthorization_required());
            }
            update_interface_identity(
                &active_owner().unwrap(),
                spec.lease_generation,
                format!("android-test-{index}"),
                index,
            );
            if self.revoke_during_establish.load(Ordering::Relaxed) {
                on_vpn_revoked(spec.lease_generation);
            }
            Ok(AndroidTunLease { fd: fd.into() })
        }

        fn close_tun(&self, generation: u64) -> io::Result<()> {
            self.last_close.store(generation, Ordering::Relaxed);
            if self.fail_close.swap(false, Ordering::Relaxed) {
                return Err(io::Error::other("VPN service did not retire"));
            }
            self.closes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn bind_lan_socket(
            &self,
            fd: BorrowedFd<'_>,
            network: AndroidExitBinding,
            vpn_lease_generation: u64,
        ) -> io::Result<()> {
            assert_eq!(vpn_lease_generation, active_generation());
            assert_eq!(network.network_handle, 42);
            let _flags = fcntl_getfl(fd)?;
            if self.lose_on_bind.swap(false, Ordering::Relaxed) {
                on_wifi_changed(network.network_handle, network.network_generation + 1);
            }
            if self.deny_lan.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }

        fn network_inventory(&self) -> io::Result<AndroidObservation> {
            Ok(self.capture(Some(self.inventory.lock().unwrap().clone())))
        }

        fn publish_interfaces(&self, links: Option<Vec<AndroidLinkSnapshot>>) {
            self.links
                .lock()
                .unwrap()
                .push(links.map(|links| links.into_iter().map(|link| link.name).collect()));
        }

        fn schedule_refresh(&self) {
            self.refreshes.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Signal only after the actual future has registered its waker and returned Pending.
    async fn pending_io<T: Send + 'static>(
        operation: impl Future<Output = io::Result<T>> + Send + 'static,
    ) -> tokio::task::JoinHandle<io::Result<T>> {
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut operation = std::pin::pin!(operation);
            let mut tx = Some(tx);
            poll_fn(|cx| {
                let result = operation.as_mut().poll(cx);
                if result.is_pending()
                    && let Some(tx) = tx.take()
                {
                    let _ = tx.send(());
                }
                result
            })
            .await
        });
        rx.await.expect("expected pending packet I/O");
        task
    }

    fn desired(last: u8) -> TunDesired {
        TunDesired {
            addresses: TunAddressConfig {
                ipv4: Some(std::net::Ipv4Addr::new(100, 64, 0, last)),
                ipv6: None,
            },
            pool: VirtualNetworkPool {
                ipv4: "100.64.0.0/10".parse().unwrap(),
                ipv6_ula: "fd00::/48".parse().unwrap(),
            },
            routes: Vec::new(),
        }
    }

    #[tokio::test]
    async fn wifi_candidates_and_borrowed_socket_are_fenced_by_network_and_vpn() {
        use std::os::fd::AsFd;
        let _host = HOST_LOCK.lock().await;
        clear_revocation();
        let host = Arc::new(MockHost::default());
        register_android_vpn_host(host.clone());
        let tun = AndroidTun::open(TunConfig::default()).unwrap();
        let network = AndroidExitBinding {
            network_handle: 42,
            network_generation: 7,
        };
        let physical = super::super::PhysicalSubnetInfo {
            cidr: "192.168.4.156/24".parse().unwrap(),
            interface_name: "wlan0".into(),
            interface_index: 15,
            local_ip: "192.168.4.156".parse().unwrap(),
            on_link: true,
            metric: 0,
        };
        let candidate = ExitCandidate {
            physical: physical.clone(),
            android: Some(network),
        };
        let mut gateway = candidate.clone();
        gateway.physical.on_link = false;
        let mut no_index = candidate.clone();
        no_index.physical.interface_index = 0;
        let mut public = candidate.clone();
        public.physical.cidr = "203.0.113.0/24".parse().unwrap();
        public.physical.local_ip = "203.0.113.1".parse().unwrap();
        let snapshot = AndroidNetworkInventory {
            interfaces: vec![AndroidLinkSnapshot {
                name: "wlan0".into(),
                index: Some(15),
                is_default: true,
                overlay: false,
                addresses: vec![(physical.local_ip.into(), 24)],
            }],
            physical_subnets: vec![candidate.clone(), gateway, no_index, public.clone()],
            physical_prefixes: vec![TunRoute::V4(physical.cidr)],
            local_ips: vec![physical.local_ip.into(), public.physical.local_ip.into()],
            ..Default::default()
        };
        let mut conflict = snapshot.clone();
        conflict
            .overlay_prefixes
            .push(("other".into(), physical.local_ip.into(), 25));
        on_wifi_changed(42, 7);
        assert!(conflict.validated(7).physical_subnets.is_empty());
        host.publish(Some(snapshot.clone()));
        let probed = super::super::probe_host_network_inventory().unwrap();
        assert_eq!(probed.physical_subnets, [candidate]);
        assert_eq!(
            probed.physical_subnets,
            tun.host_network_inventory().unwrap().physical_subnets
        );
        let pin = LanInterfaceBinding {
            local_ip: physical.local_ip,
            interface_name: physical.interface_name,
            interface_index: physical.interface_index,
            subnet: physical.cidr,
            android: Some(network),
        };
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let bind = || bind_socket(socket.as_fd(), &pin);
        assert_eq!(bind().unwrap_err().kind(), io::ErrorKind::NotConnected);
        tun.apply_config(desired(1)).await.unwrap();
        bind().unwrap();
        host.deny_lan.store(true, Ordering::Relaxed);
        assert_eq!(bind().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        host.deny_lan.store(false, Ordering::Relaxed);
        // An identical DHCP observation keeps the existing pin usable.
        let publications = host.links.lock().unwrap().len();
        let refreshes = host.refreshes.load(Ordering::Relaxed);
        let mut duplicate = snapshot.clone();
        duplicate.local_ips.reverse();
        let observation = host.capture(Some(duplicate));
        let sequence = observation.sequence;
        publish_android_observation(observation);
        assert_eq!(REGISTRY.lock().unwrap().sequence, sequence);
        assert_eq!(host.links.lock().unwrap().len(), publications);
        assert_eq!(host.refreshes.load(Ordering::Relaxed), refreshes);
        assert!(current_binding(&pin, None));
        bind().unwrap();
        // Null outer payload and malformed body share ordering with successes.
        for sample in [None, Some(Err("malformed"))] {
            let stamp = host.capture(None);
            let failure = AndroidObservation::from_sample(stamp.wifi_epoch, stamp.sequence, sample);
            publish_android_observation(failure);
            assert!(cached_inventory().is_err());
            assert!(!current_binding(&pin, None));
            assert_eq!(host.links.lock().unwrap().last(), Some(&None));
            let stale = host.capture(None);
            host.publish(Some(snapshot.clone()));
            publish_android_observation(AndroidObservation::from_sample::<()>(
                stale.wifi_epoch,
                stale.sequence,
                None,
            ));
            assert!(current_binding(&pin, None));
            assert_eq!(
                network_inventory().unwrap().physical_prefixes,
                snapshot.physical_prefixes
            );
        }
        let lease = active_generation();
        let mut delayed = snapshot.clone();
        delayed.identity = Some((lease, "stale".into(), 98));
        let query = REGISTRY.lock().unwrap().host().unwrap();
        let paused = host.capture(Some(delayed.clone()));
        let paused_query = host.capture(Some(delayed));
        let invalidation = host.capture(None);
        host.lose_on_bind.store(true, Ordering::Relaxed);
        assert_eq!(bind().unwrap_err().kind(), io::ErrorKind::AddrNotAvailable);
        on_wifi_changed(42, 9);
        let publications = host.links.lock().unwrap().len();
        let refreshes = host.refreshes.load(Ordering::Relaxed);
        publish_android_observation(paused);
        assert!(!commit_observation(paused_query, Some(&query)));
        publish_android_observation(invalidation);
        assert_eq!(host.links.lock().unwrap().len(), publications);
        assert_eq!(host.refreshes.load(Ordering::Relaxed), refreshes);
        assert_eq!(tun.identity().index, 1);
        assert!(!current_binding(&pin, None));
        assert!(cached_inventory().is_err());

        let mut replacement = snapshot;
        replacement.physical_subnets[0]
            .android
            .as_mut()
            .unwrap()
            .network_generation = 9;
        replacement.identity = Some((lease, "fresh".into(), 99));
        *host.inventory.lock().unwrap() = replacement;
        let fresh = network_inventory().unwrap();
        assert_eq!(
            fresh.physical_subnets[0]
                .android
                .unwrap()
                .network_generation,
            9
        );
        assert_eq!(
            host.links.lock().unwrap().last(),
            Some(&Some(vec!["wlan0".to_owned()]))
        );
        assert_eq!(tun.identity().index, 99);
        assert_eq!(host.refreshes.load(Ordering::Relaxed), refreshes + 1);
        assert!(!current_binding(&pin, None));
        let older = host.capture(None);
        host.publish(Some(AndroidNetworkInventory::default()));
        publish_android_observation(older);
        assert!(cached_inventory().unwrap().is_empty());
        assert_eq!(host.links.lock().unwrap().last(), Some(&Some(vec![])));
        host.publish(None);
        assert!(cached_inventory().is_err());
        assert_eq!(host.links.lock().unwrap().last(), Some(&None));
        assert!(socket.local_addr().is_ok());
        tun.close().await.unwrap();
        REGISTRY.lock().unwrap().wifi_epoch = 0;
    }

    #[tokio::test]
    async fn stale_revoke_cannot_close_pending_or_active_generation() {
        let _host = HOST_LOCK.lock().await;
        timeout(Duration::from_secs(5), async {
            clear_revocation();
            let host = Arc::new(MockHost::default());
            register_android_vpn_host(host.clone());
            let tun = Arc::new(AndroidTun::open(TunConfig::default()).unwrap());
            assert!(!tun.guarantees_physical_precedence());
            assert!(
                crate::virtual_network::subnet_exit::SubnetExitProvider::platform()
                    .probe_advertisable_exits()
                    .is_ok()
            );
            assert_eq!(host.builds.load(Ordering::Relaxed), 0);
            let mut roaming = tun.subscribe_roaming().unwrap();
            let snapshot = AndroidNetworkInventory {
                physical_prefixes: vec![TunRoute::V4("192.168.1.0/24".parse().unwrap())],
                overlay_prefixes: vec![("other".into(), "fd01::".parse().unwrap(), 64)],
                local_ips: vec!["192.168.1.2".parse().unwrap()],
                ..Default::default()
            };
            host.publish(Some(snapshot.clone()));
            roaming.changed().await.unwrap();
            let inventory = tun.host_network_inventory().unwrap();
            assert_eq!(inventory.physical_prefixes, snapshot.physical_prefixes);
            assert_eq!(inventory.overlay_prefixes, snapshot.overlay_prefixes);
            assert_eq!(inventory.local_ips, snapshot.local_ips);
            host.publish(None);
            assert!(
                tun.host_network_inventory()
                    .unwrap()
                    .physical_prefixes
                    .is_empty()
            );

            let writer = pending_io({
                let tun = tun.clone();
                async move { tun.write_packet(b"first").await }
            })
            .await;
            host.preparing.store(true, Ordering::Release);
            assert!(!tun.apply_config(desired(1)).await.unwrap().active);
            assert_eq!(host.builds.load(Ordering::Relaxed), 0);
            assert!(tun.shared.io.lock().unwrap().generation.is_none());
            host.preparing.store(false, Ordering::Release);
            let initial = tun.apply_config(desired(1)).await.unwrap();
            assert!(initial.active);
            assert_eq!(initial.identity.index, 1);
            writer.await.unwrap().unwrap();
            let old = initial.lease_generation.unwrap();
            let mut first = host.peer.lock().unwrap().take().unwrap();
            let mut buf = [0; 5];
            first.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"first");

            let reader = pending_io({
                let tun = tun.clone();
                async move { tun.read_packet().await }
            })
            .await;
            let mut next = desired(2);
            next.routes.push(TunRouteIntent::L1PeerHost(TunRoute::V4(
                "100.64.0.9/32".parse().unwrap(),
            )));
            let mut invalid = next.clone();
            invalid.routes.push(TunRouteIntent::L3BareSubnet(
                "192.168.1.0/24".parse().unwrap(),
            ));
            assert!(tun.apply_config(invalid).await.is_err());
            assert_eq!(active_generation(), old);
            assert!(tun.is_active());
            assert_eq!(host.closes.load(Ordering::Relaxed), 0);
            host.stale_revoke.store(old, Ordering::Relaxed);
            let replaced = tun.apply_config(next.clone()).await.unwrap();
            assert_eq!(replaced.identity.index, 2);
            let new = replaced.lease_generation.unwrap();
            assert!(new > old);
            on_vpn_revoked(old);
            assert!(tun.is_active() && !reauthorization_required());
            // A late identity update for the same lease must not rebuild it.
            for (generation, name, index) in [(new, "resolved", 42), (old, "obsolete", 99)] {
                host.publish(Some(AndroidNetworkInventory {
                    identity: Some((generation, name.into(), index)),
                    ..Default::default()
                }));
            }
            let reused = tun.apply_config(next.clone()).await.unwrap();
            assert_eq!(reused.lease_generation, Some(new));
            assert_eq!(reused.identity.index, 42);
            assert_eq!(host.builds.load(Ordering::Relaxed), 2);
            assert_eq!(tun.identity().name, "resolved");
            assert_eq!(first.read(&mut buf).unwrap(), 0);
            let mut second = host.peer.lock().unwrap().take().unwrap();
            second.write_all(b"next").unwrap();
            assert_eq!(reader.await.unwrap().unwrap().as_slice(), b"next");

            let withdrawn = TunDesired {
                addresses: TunAddressConfig::default(),
                routes: Vec::new(),
                pool: next.pool,
            };
            let idle = tun.apply_config(withdrawn.clone()).await.unwrap();
            assert!(!idle.active);
            assert_eq!(idle.lease_generation, None);
            assert_eq!(idle.identity.index, 0);
            assert_eq!(tun.apply_config(withdrawn).await.unwrap(), idle);
            assert_eq!(second.read(&mut buf).unwrap(), 0);
            assert_eq!(host.closes.load(Ordering::Relaxed), 2);
            assert!(!tun.is_active());

            let restored = tun.apply_config(desired(3)).await.unwrap();
            // A route-only change also replaces the lease, once.
            next.addresses = desired(3).addresses;
            let changed = tun.apply_config(next.clone()).await.unwrap();
            assert!(changed.lease_generation.unwrap() > restored.lease_generation.unwrap());
            assert_eq!(tun.apply_config(next).await.unwrap(), changed);
            assert_eq!(host.builds.load(Ordering::Relaxed), 4);
            let mut third = host.peer.lock().unwrap().take().unwrap();
            let reader = pending_io({
                let tun = tun.clone();
                async move { tun.read_packet().await }
            })
            .await;
            let generation = changed.lease_generation.unwrap();
            on_vpn_revoked(generation);
            assert!(reauthorization_required());
            assert!(!tun.is_active());
            assert_eq!(
                reader.await.unwrap().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                tun.write_packet(b"late").await.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(third.read(&mut buf).unwrap(), 0);
            host.fail_close.store(true, Ordering::Relaxed);
            assert!(tun.close().await.is_err());
            assert_eq!(host.last_close.swap(0, Ordering::Relaxed), generation);
            assert!(matches!(
                AndroidTun::open(TunConfig::default()),
                Err(error) if error.kind() == io::ErrorKind::AddrInUse
            ));
            tun.close().await.unwrap();
            assert_eq!(host.last_close.load(Ordering::Relaxed), generation);

            clear_revocation();
            let reopened = AndroidTun::open(TunConfig::default()).unwrap();
            tun.close().await.unwrap(); // Cannot close the next owner's lease.
            assert_eq!(host.closes.load(Ordering::Relaxed), 4);
            // A matching revoke during establish must also drop the fd returned
            // by Kotlin after the revoke callback.
            host.revoke_during_establish.store(true, Ordering::Relaxed);
            assert_eq!(
                reopened.apply_config(desired(4)).await.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(!reopened.is_active());
            assert_eq!(
                host.peer
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .read(&mut buf)
                    .unwrap(),
                0
            );
            reopened.close().await.unwrap();
            clear_revocation();
            assert_eq!(
                reopened.read_packet().await.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        })
        .await
        .expect("VPN swap, close and revocation should wake pending I/O");
    }

    #[tokio::test]
    async fn notification_stop_is_bound_to_the_committed_packet_lease() {
        use crate::{
            native_file_transfer::NativeFiles,
            native_network::NativeNetwork,
            native_services::{NativeServices, PolicyCommits},
            virtual_network::{Control as NetworkControl, NativeVirtualNetwork, TunUpdate},
        };
        use miocube_types::virtual_network::VpnAuthorizationState::{NoRevocation, Revoked};

        let _host = HOST_LOCK.lock().await;
        clear_revocation();
        let host = Arc::new(MockHost::default());
        register_android_vpn_host(host.clone());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let saved_enabled = || {
            NativeServices::virtual_network_settings(&path)
                .unwrap()
                .enabled
        };
        let node = NativeNetwork::create(&path).await.unwrap();
        let mut services = NativeServices::load(&node).await.unwrap();
        let access = services.access(&node).await.unwrap();
        let vn = NativeVirtualNetwork::open(&node, &access, false, false).unwrap();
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
        let policy = Arc::new(PolicyCommits::new(
            &Arc::new(AsyncMutex::new(node)),
            &Arc::new(AsyncMutex::new(services)),
            &files,
        ));
        assert!(
            vn.control
                .set(NetworkControl {
                    policy: Arc::downgrade(&policy),
                    resources: Weak::new(),
                })
                .is_ok()
        );

        timeout(Duration::from_secs(10), async {
            let live = vn.set_enabled(true).await.unwrap();
            assert!(live.running && saved_enabled());
            let old = active_generation();
            // Hold the real stop at the setup fence, then withdraw just the IPv4
            // VIP. The same driver must replace its fd to keep IPv6 running.
            let setup = vn.reconcile_lock.lock().await;
            let stop = vn.disable_if_android_lease_matches(old);
            tokio::pin!(stop);
            assert!(futures_util::poll!(&mut stop).is_pending());
            host.publish(Some(AndroidNetworkInventory {
                physical_prefixes: vec![TunRoute::V4(live.pool.ipv4_cidr.parse().unwrap())],
                ..Default::default()
            }));
            // Roaming can invalidate the first in-flight inventory sample.
            loop {
                match vn.configure_tun().await.unwrap() {
                    TunUpdate::Applied => break,
                    TunUpdate::Superseded => continue,
                    TunUpdate::Deferred(error) => panic!("VPN replacement deferred: {error}"),
                }
            }
            let current = active_generation();
            assert_eq!(current, old + 1);
            drop(setup);
            stop.await.unwrap();
            assert_eq!(active_generation(), current);
            let live = vn.status();
            assert!(live.running && live.enabled && saved_enabled());
            assert!(live.local_ipv4.is_none() && live.local_ipv6.is_some());
            assert_eq!(host.last_close.load(Ordering::Relaxed), old);

            vn.disable_if_android_lease_matches(current).await.unwrap();
            assert_eq!(host.last_close.load(Ordering::Relaxed), current);
            let off = vn.status();
            assert!(!off.running && !off.enabled && !saved_enabled());

            assert!(vn.set_enabled(true).await.unwrap().running);
            let revoked = active_generation();
            on_vpn_revoked(revoked);
            assert_eq!(vn.android_runtime_status().authorization_state, Revoked);
            vn.disable_if_android_lease_matches(revoked).await.unwrap();
            let runtime = vn.android_runtime_status();
            assert_eq!(runtime.authorization_state, Revoked);
            assert!(!runtime.running && vn.status().enabled && saved_enabled());

            vn.set_enabled(false).await.unwrap();
            assert!(vn.set_enabled(true).await.unwrap().running);
            let stopped = active_generation();
            suspend_data_plane();
            vn.disable_if_android_lease_matches(stopped).await.unwrap();
            vn.close().await;
            let runtime = vn.android_runtime_status();
            assert_eq!(runtime.authorization_state, NoRevocation);
            assert!(!runtime.running && vn.status().enabled && saved_enabled());
        })
        .await
        .expect("notification commit and teardown must release the setup lock");
    }
}

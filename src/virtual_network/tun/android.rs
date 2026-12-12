//! Android owns VPN consent and interface construction; Rust owns detached packet fds.

use std::{
    future::poll_fn,
    io,
    net::IpAddr,
    os::fd::OwnedFd,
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

use super::{
    BoxFuture, HostNetworkInventory, MIOCUBE_TUN_MTU, TunAddressConfig, TunApplied, TunConfig,
    TunDesired, TunDriver, TunError, TunIdentity, TunRoute, TunRouteIntent, bump_roaming, closed,
    register_fd,
};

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

/// One NetworkCallback snapshot, excluding MioCube's own VPN.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AndroidNetworkInventory {
    pub physical_prefixes: Vec<TunRoute>,
    pub overlay_prefixes: Vec<(String, IpAddr, u8)>,
    pub local_ips: Vec<IpAddr>,
}

pub trait AndroidVpnHost: Send + Sync {
    /// Probe prerequisites without prompting for consent or creating an interface.
    fn check_support(&self) -> io::Result<()>;
    /// Establish a replacement with this package disallowed. Transfer the detached fd once.
    fn reconfigure_tun(&self, spec: &AndroidTunSpec) -> io::Result<AndroidTunLease>;
    /// Release service-side state. Safe before establishment and after onRevoke.
    fn close_tun(&self, lease_generation: u64) -> io::Result<()>;
    fn network_inventory(&self) -> io::Result<AndroidNetworkInventory>;
}

#[derive(Default)]
struct Registry {
    host: Option<Arc<dyn AndroidVpnHost>>,
    active: Weak<Shared>,
    inventory: Option<AndroidNetworkInventory>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
static ROAMING: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

pub fn register_android_vpn_host(host: Arc<dyn AndroidVpnHost>) {
    let mut registry = REGISTRY.lock().unwrap();
    registry.host = Some(host);
    registry.inventory = None;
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

pub fn on_vpn_revoked(generation: u64) {
    if let Some(shared) = active_owner() {
        shared.stop(Some(generation), true);
    }
}

pub fn on_vpn_destroyed(generation: u64) {
    if let Some(shared) = active_owner() {
        shared.stop(Some(generation), false);
    }
}

pub fn suspend_data_plane() {
    if let Some(shared) = active_owner() {
        shared.stop(None, false);
    }
}

pub fn update_interface_identity(generation: u64, name: String, index: u32) {
    if name.is_empty() || index == 0 {
        return;
    }
    let Some(shared) = active_owner() else { return };
    let mut state = shared.io.lock().unwrap();
    if state.generation != Some(generation) || *shared.shutdown.borrow() {
        return;
    }
    let identity = TunIdentity {
        name,
        index,
        mtu: MIOCUBE_TUN_MTU,
    };
    if state.identity.as_ref() != Some(&identity) {
        state.identity = Some(identity);
        bump_roaming(&ROAMING);
    }
}

/// None invalidates the snapshot: the next inventory read queries the host.
pub fn notify_android_network_changed(inventory: Option<AndroidNetworkInventory>) {
    let mut registry = REGISTRY.lock().unwrap();
    registry.inventory = inventory;
    bump_roaming(&ROAMING);
}

impl Registry {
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
    loop {
        let (host, generation) = {
            let registry = REGISTRY.lock().unwrap();
            if let Some(snapshot) = &registry.inventory {
                return Ok(snapshot.clone());
            }
            (registry.host()?, *ROAMING.borrow())
        };
        // Do not hold the registry lock across a platform call. A callback may
        // supply a newer snapshot (or invalidate this query) before it returns.
        let result = host.network_inventory();
        let mut registry = REGISTRY.lock().unwrap();
        if generation == *ROAMING.borrow() {
            if let Some(snapshot) = &registry.inventory {
                return Ok(snapshot.clone());
            }
            let snapshot = result?;
            registry.inventory = Some(snapshot.clone());
            return Ok(snapshot);
        }
    }
}

pub(in crate::virtual_network) fn cached_inventory() -> io::Result<Vec<(String, IpAddr, u8)>> {
    REGISTRY
        .lock()
        .unwrap()
        .inventory
        .as_ref()
        .map(|snapshot| snapshot.overlay_prefixes.clone())
        .ok_or_else(|| io::Error::other("Android network inventory unavailable"))
}

pub(super) fn inventory() -> io::Result<HostNetworkInventory> {
    let snapshot = network_inventory()?;
    Ok(HostNetworkInventory {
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

    fn stop(&self, generation: Option<u64>, revoked: bool) {
        // Do not wait for establish/Java while holding the packet lock.
        let mut state = self.io.lock().unwrap();
        if generation.is_some() && (state.generation != generation || *self.shutdown.borrow()) {
            return;
        }
        if revoked {
            self.revoked.store(true, Ordering::Release);
            set_revoked(true);
        }
        state.packet.take();
        self.shutdown.send_replace(true);
        bump_roaming(&ROAMING);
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
        Box::pin(self.packet_io(Interest::READABLE, |fd, buf| {
            let n = rustix::io::read(fd, &mut *buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Android TUN returned EOF",
                ));
            }
            Ok(buf[..n].to_vec())
        }))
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

    // Both lifecycle tests install a process-wide VpnService.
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
        last_close: AtomicU64,
        peer: Mutex<Option<UnixStream>>,
        inventory: Mutex<AndroidNetworkInventory>,
        stale_revoke: AtomicU64,
        revoke_during_establish: AtomicBool,
    }

    impl AndroidVpnHost for MockHost {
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

        fn network_inventory(&self) -> io::Result<AndroidNetworkInventory> {
            Ok(self.inventory.lock().unwrap().clone())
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
    async fn stale_revoke_cannot_close_pending_or_active_generation() {
        let _host = HOST_LOCK.lock().await;
        timeout(Duration::from_secs(5), async {
            clear_revocation();
            let host = Arc::new(MockHost::default());
            register_android_vpn_host(host.clone());
            let tun = Arc::new(AndroidTun::open(TunConfig::default()).unwrap());
            assert!(!tun.guarantees_physical_precedence());
            let error = crate::virtual_network::subnet_exit::SubnetExitProvider::platform()
                .probe_advertisable_exits()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(host.builds.load(Ordering::Relaxed), 0);
            let mut roaming = tun.subscribe_roaming().unwrap();
            let snapshot = AndroidNetworkInventory {
                physical_prefixes: vec![TunRoute::V4("192.168.1.0/24".parse().unwrap())],
                overlay_prefixes: vec![("other".into(), "fd01::".parse().unwrap(), 64)],
                local_ips: vec!["192.168.1.2".parse().unwrap()],
            };
            notify_android_network_changed(Some(snapshot.clone()));
            roaming.changed().await.unwrap();
            let inventory = tun.host_network_inventory().unwrap();
            assert_eq!(inventory.physical_prefixes, snapshot.physical_prefixes);
            assert_eq!(inventory.overlay_prefixes, snapshot.overlay_prefixes);
            assert_eq!(inventory.local_ips, snapshot.local_ips);
            notify_android_network_changed(None);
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
            update_interface_identity(new, "resolved".into(), 42);
            update_interface_identity(old, "obsolete".into(), 99);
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
            notify_android_network_changed(Some(AndroidNetworkInventory {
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

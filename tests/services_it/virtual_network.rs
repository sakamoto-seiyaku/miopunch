//! Live virtual networking through the shared member QUIC connection. Only the
//! host TUN is simulated; the client, relay, and LAN sockets are real.

use crate::common::spawn_local_relay_config;
use futures_util::FutureExt;
use miocube_core::virtual_network::{
    fragment::{ReassemblyError, ReassemblyTable, encode_datagrams},
    ip_pool::{Ipv4Cidr, Ipv6Cidr, VirtualNetworkPool, encode_via6},
    packet::{
        IpVersion, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, VN_MTU, VnProto, ipv4_header_checksum,
        parse_unicast_l3_packet, transport_checksum_v4, transport_checksum_v6,
    },
};
use miocube_native::{
    local_api::{LocalApiConnectionContext, LocalApiServer, connect_and_call},
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    service_policy::{self, Service, ServiceRule},
    virtual_network::tun::{
        BoxFuture, HostNetworkInventory, InMemoryTun, InMemoryTunController, PhysicalSubnetInfo,
        TunAddressConfig, TunApplied, TunConfig, TunDesired, TunDriver, TunError, TunIdentity,
        TunRoute,
    },
    windows_service::LeaseRegistry,
};
use miocube_types::{
    DigestId, VerifyingKeyId,
    host_ipc::{
        LocalApiAccessTier, LocalApiErrorCode, LocalApiHostMode, LocalApiRequest, LocalApiResponse,
    },
    virtual_network::{
        LocalVipConflict, OverlayProbeState, SubnetAcceptMode, SubnetApprovalAction,
        SubnetOfferApproval, SubnetRouteBlockReason, SubnetRouteViewDto, SubnetRuleDto,
        VirtualIpRuleDto, VirtualNetworkProto, VirtualNetworkRuleEffect, VirtualNetworkSelectorDto,
        VirtualNetworkStatusDto,
    },
};
use p2panda_core::VerifyingKey;
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4},
    panic::{AssertUnwindSafe, resume_unwind},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Notify,
    time::{sleep, timeout},
};

const READY: Duration = Duration::from_secs(12);
const PACKET: Duration = Duration::from_secs(5);
const TEARDOWN: Duration = Duration::from_secs(2);
const QUIET: Duration = Duration::from_secs(1);
const CASE: Duration = Duration::from_secs(75);
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const LAN: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 10);
const LAN_PREFIX: &str = "198.18.0.0/24";
const ROUTE: &str = "lab-lan";
const TCP_PSH: u8 = 0x08;
const UDP: u8 = 17;

#[derive(Clone, Copy)]
enum Admission {
    Member,
    Guest,
}

async fn within<T>(budget: Duration, what: &str, work: impl Future<Output = T>) -> T {
    timeout(budget, work)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

// Follow the revocation fixture's recovery, precode and admission sequence.
// Keep ownership outside the timed case so setup failures and assertion
// panics still close both clients before shutting down their relay.
async fn with_nodes(admission: Admission, test: impl AsyncFnOnce(&NativeClient, &NativeClient)) {
    with_owned_nodes(admission, async |owner, peer, _| {
        test(owner.as_ref().unwrap(), peer.as_ref().unwrap()).await;
    })
    .await;
}

async fn with_owned_nodes(
    admission: Admission,
    test: impl AsyncFnOnce(&mut Option<NativeClient>, &mut Option<NativeClient>, &Path),
) {
    let dir = tempfile::tempdir().unwrap();
    let (relay, _, resources) = within(READY, "local relay", spawn_local_relay_config(true)).await;
    let mut owner = None;
    let mut peer = None;
    let result = AssertUnwindSafe(within(CASE, "virtual network case", async {
        owner = Some(
            NativeClient::create_with_resources(
                dir.path().join("owner"),
                LOOPBACK,
                resources.clone(),
            )
            .await
            .unwrap(),
        );
        let a = owner.as_ref().unwrap();
        a.export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        a.acknowledge_recovery_saved().await.unwrap();

        match admission {
            Admission::Member => {
                let invite = a
                    .issue_precode(service_policy::now() + 300, Some(1))
                    .await
                    .unwrap();
                peer = Some(
                    NativeClient::join_with_resources(
                        dir.path().join("peer"),
                        &invite,
                        LOOPBACK,
                        resources,
                    )
                    .await
                    .unwrap(),
                );
                let b = peer.as_ref().unwrap();
                assert_eq!(
                    b.request_admission(&invite).await.unwrap(),
                    AdmissionStage::Complete
                );
                b.sync_services(a.address()).await.unwrap();
            }
            Admission::Guest => {
                // Use the timed Web guest admission sequence from service_policy_runtime.
                let origin = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
                a.enable_web(
                    vec![format!("http://{}", origin.local_addr().unwrap())],
                    vec![],
                )
                .await
                .unwrap();
                let prev_web = a.service_rule_status(Service::Web).await.unwrap().revision;
                a.set_service_rule(
                    a.status().await.node.node_id,
                    Service::Web,
                    prev_web,
                    ServiceRule {
                        guests: true,
                        ..ServiceRule::default()
                    },
                )
                .await
                .unwrap();
                let invite = a
                    .issue_service_guest(a.address(), Service::Web, service_policy::now() + 300)
                    .await
                    .unwrap();
                peer = Some(
                    NativeClient::join_guest_with_resources(
                        dir.path().join("guest"),
                        &invite,
                        LOOPBACK,
                        resources,
                    )
                    .await
                    .unwrap(),
                );
                let active = peer.as_ref().unwrap().redeem_guest().await.unwrap();
                assert_eq!(active["stage"], "GuestActive");
                assert!(active["scope"]["expires"].as_u64().unwrap() > service_policy::now());
            }
        }
        #[cfg(windows)]
        {
            a.set_virtual_network_service_mode(true);
            peer.as_ref()
                .unwrap()
                .set_virtual_network_service_mode(true);
        }
        test(&mut owner, &mut peer, dir.path()).await;
    }))
    .catch_unwind()
    .await;

    async fn close(client: Option<NativeClient>) {
        if let Some(client) = client {
            client.close().await.unwrap();
        }
    }

    let peer_closed = timeout(READY, AssertUnwindSafe(close(peer)).catch_unwind()).await;
    let owner_closed = timeout(READY, AssertUnwindSafe(close(owner)).catch_unwind()).await;
    let relay_closed = timeout(READY, relay.shutdown()).await;
    if let Err(failure) = result {
        resume_unwind(failure);
    }
    peer_closed
        .expect("close peer")
        .expect("peer cleanup failed");
    owner_closed
        .expect("close owner")
        .expect("owner cleanup failed");
    relay_closed.expect("stop local relay").unwrap();
}

fn lan_subnet(local_ip: Ipv4Addr) -> PhysicalSubnetInfo {
    PhysicalSubnetInfo {
        cidr: LAN_PREFIX.parse().unwrap(),
        interface_name: "test-lan".into(),
        interface_index: 42,
        on_link: true,
        metric: 10,
        local_ip,
    }
}

async fn install_tun(client: &NativeClient, lan_provider: bool) -> InMemoryTunController {
    let (tun, host) = InMemoryTun::new(TunConfig::default());
    if lan_provider {
        host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 20))])
            .unwrap();
    }
    client
        .install_test_virtual_network_tun(Arc::new(tun), lan_provider)
        .await;
    host
}

#[cfg(target_os = "linux")]
mod android_vpn {
    use super::*;
    use miocube_native::virtual_network::tun::TestTun;
    use miocube_types::virtual_network::VpnAuthorizationState::{NoRevocation, Revoked};
    use std::sync::atomic::AtomicU64;

    struct LeaseTun {
        tun: InMemoryTun,
        generation: AtomicU64,
        replacing: Notify,
        resume: Notify,
        pause: AtomicBool,
    }

    impl LeaseTun {
        async fn install(
            client: &NativeClient,
            previous: u64,
        ) -> (Arc<Self>, InMemoryTunController) {
            let (tun, host) = InMemoryTun::new(TunConfig::default());
            let driver = Arc::new(Self {
                tun,
                generation: AtomicU64::new(previous),
                replacing: Notify::new(),
                resume: Notify::new(),
                pause: AtomicBool::new(false),
            });
            client
                .install_test_virtual_network_tun(driver.clone(), false)
                .await;
            (driver, host)
        }

        fn active_generation(&self) -> u64 {
            assert!(self.is_active());
            let generation = self.generation.load(Ordering::Acquire);
            assert_ne!(generation, 0);
            generation
        }
    }

    impl TestTun for LeaseTun {
        fn simulated_host(&self) -> &InMemoryTun {
            &self.tun
        }
    }

    impl TunDriver for LeaseTun {
        fn identity(&self) -> TunIdentity {
            self.tun.identity()
        }

        fn read_packet(&self) -> BoxFuture<'_, io::Result<Vec<u8>>> {
            self.tun.read_packet()
        }

        fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
            self.tun.write_packet(packet)
        }

        fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
            Box::pin(async move {
                if self.pause.swap(false, Ordering::AcqRel) {
                    self.replacing.notify_one();
                    self.resume.notified().await;
                }
                let mut applied = self.tun.apply_config(desired).await?;
                applied.lease_generation = Some(self.generation.fetch_add(1, Ordering::AcqRel) + 1);
                Ok(applied)
            })
        }

        fn is_active(&self) -> bool {
            self.tun.is_active()
        }

        fn host_network_inventory(&self) -> Result<HostNetworkInventory, TunError> {
            self.tun.host_network_inventory()
        }

        fn guarantees_physical_precedence(&self) -> bool {
            false
        }

        fn close(&self) -> BoxFuture<'_, io::Result<()>> {
            self.tun.close()
        }
    }

    #[tokio::test]
    async fn wifi_roam_fences_same_address_flows_without_touching_via6_consumption() {
        use miocube_native::virtual_network::tun::{AndroidExitBinding, ExitCandidate};
        with_nodes(Admission::Member, async |a, b| {
            let wifi = |network_generation| ExitCandidate {
                physical: PhysicalSubnetInfo {
                    interface_name: "wlan0".into(),
                    ..lan_subnet(Ipv4Addr::new(198, 18, 0, 20))
                },
                android: Some(AndroidExitBinding {
                    network_handle: 42,
                    network_generation,
                }),
            };
            let (tun, host) = InMemoryTun::new(TunConfig::default());
            tun.set_guarantees_physical_precedence(false);
            host.set_exit_candidates(vec![wifi(1)]).unwrap();
            b.install_test_virtual_network_tun(Arc::new(tun), true)
                .await;
            let mesh = Mesh::start_with_tuns(a, b, install_tun(a, true).await, host).await;
            let (vip, _) = mesh.ready(DEFAULT_POOL).await;
            let approved = mesh.approve_lan().await;
            mesh.l3_allow().await;
            let route = mesh.accept_lan(SubnetAcceptMode::Via6).await;
            // B provides one site and consumes a different site with the same IPv4 prefix.
            a.advertise_virtual_network_route(LAN_PREFIX.into(), None, Some("other".into()))
                .await
                .unwrap();
            let remote = a
                .approve_virtual_network_route("other".into(), mesh.a_id)
                .await
                .unwrap();
            b.sync_services(a.address()).await.unwrap();
            b.accept_virtual_network_route("other".into(), SubnetAcceptMode::Via6, None)
                .await
                .unwrap();
            let site = TunRoute::V6(remote.via6_prefix.parse().unwrap());
            assert!(mesh.b_tun.installed_routes().contains(&site));
            assert!(!mesh.b_tun.installed_routes().contains(&lan_route()));
            let status = b.virtual_network_status().await;
            assert_eq!(status.local_physical_subnets, [LAN_PREFIX]);
            let mapped = encode_via6(
                &VirtualNetworkPool {
                    ipv4: status.pool.ipv4_cidr.parse().unwrap(),
                    ipv6_ula: status.pool.ipv6_ula_cidr.parse().unwrap(),
                },
                approved.site_id,
                LAN,
            );
            let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
            let port = lan.local_addr().unwrap().port();
            let send = |src| {
                mesh.a_tun
                    .inject_outbound(udp_packet(
                        vip.v6.into(),
                        mapped.into(),
                        (src, port),
                        b"request",
                    ))
                    .unwrap()
            };
            let mut buf = [0; 32];
            send(24010);
            let (_, original) = within(PACKET, "original LAN socket", lan.recv_from(&mut buf))
                .await
                .unwrap();
            mesh.b_tun.set_exit_candidates(vec![wifi(1)]).unwrap();
            send(24010);
            let (_, renewed) = within(PACKET, "renewed LAN socket", lan.recv_from(&mut buf))
                .await
                .unwrap();
            assert_eq!(original, renewed);
            mesh.b_tun.set_exit_candidates(vec![wifi(2)]).unwrap();
            within(TEARDOWN, "same-address Wi-Fi revocation", async {
                loop {
                    let status = b.virtual_network_status().await;
                    let local = status.routes.iter().find(|r| r.route_id == ROUTE).unwrap();
                    if status.active_snat_flows == 0 && !local.offers[0].provider_online {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(mesh.b_tun.installed_routes().contains(&site));
            lan.send_to(b"late", original).await.unwrap();
            send(24011);
            no_lan_udp(&lan, &mesh.a_tun, "old reply or unconfirmed network").await;
            let original = approved.offers[0].offer_id;
            assert_eq!(b.test_reconfirm_vn_offer(original).await.unwrap(), original);
            let confirmed = b.list_virtual_network_routes().await.unwrap();
            assert!(offer_in(&confirmed, original).1.provider_online);
            let offline = a
                .list_virtual_network_routes()
                .await
                .unwrap()
                .into_iter()
                .find(|r| r.route_id == route.route_id)
                .unwrap();
            mesh.await_provider(offline).await;
            udp_echo(
                &lan,
                &mesh.a_tun,
                udp_packet(vip.v6.into(), mapped.into(), (24012, port), b"fresh"),
                b"fresh",
            )
            .await;

            // The UI captured the old row. Synchronize its withdrawal before
            // the action's first poll without changing Wi-Fi again.
            let delayed = b.test_reconfirm_vn_offer(original);
            a.withdraw_virtual_network_offer(*original.as_bytes())
                .await
                .unwrap();
            b.sync_services(a.address()).await.unwrap();
            assert!(delayed.await.is_err());
            let routes = b.list_virtual_network_routes().await.unwrap();
            let (row, old) = offer_in(&routes, original);
            assert_eq!(old.approval, SubnetOfferApproval::Withdrawn);
            assert_eq!(row.offers.len(), 1);
            assert_eq!(
                routes
                    .iter()
                    .flat_map(|r| &r.offers)
                    .filter(|o| o.provider == key_id(mesh.b_id))
                    .count(),
                1
            );
            let replacement = b
                .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
                .await
                .unwrap();
            assert_ne!(replacement, original);
            assert!(b.test_reconfirm_vn_offer(original).await.is_err());
            let routes = b.list_virtual_network_routes().await.unwrap();
            let (row, new) = offer_in(&routes, replacement);
            assert_eq!(new.approval, SubnetOfferApproval::Pending);
            assert_eq!(row.offers.len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn notification_stop_commits_only_for_the_active_lease() {
        with_owned_nodes(Admission::Member, async |owner, peer, dir| {
            let saved_enabled = || {
                let bytes = std::fs::read(dir.join("owner/services.records")).unwrap();
                let policy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                policy["local"]["virtual_network"]["enabled"]
                    .as_bool()
                    .unwrap()
            };
            let a = owner.as_ref().unwrap();
            let b = peer.as_ref().unwrap();
            let (vpn, host) = LeaseTun::install(a, 0).await;
            let mesh = Mesh::start_with_tuns(a, b, host, install_tun(b, true).await).await;
            mesh.ready(DEFAULT_POOL).await;
            let approved = mesh.approve_lan().await;
            let old = vpn.active_generation();
            vpn.pause.store(true, Ordering::Release);
            tokio::join!(mesh.accept_lan(SubnetAcceptMode::Via6), async {
                vpn.replacing.notified().await;
                assert_eq!(vpn.active_generation(), old);
                // Poll the real notification entry point while setup still owns g.
                // The next local replacement must remain armed for the current stop.
                a.test_fail_next_local_policy_replace().await;
                let stop = a.disable_virtual_network_for_android_lease(old);
                tokio::pin!(stop);
                assert!(futures_util::poll!(&mut stop).is_pending());
                vpn.resume.notify_one();
                stop.await.unwrap();
            });
            let current = vpn.active_generation();
            assert_eq!(current, old + 1);
            let site = TunRoute::V6(approved.via6_prefix.parse().unwrap());
            assert!(mesh.a_tun.installed_routes().contains(&site));
            let live = a.virtual_network_status().await;
            assert!(live.running && live.enabled && saved_enabled());

            let error = a
                .disable_virtual_network_for_android_lease(current)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "policy replacement interrupted");
            assert_eq!(vpn.active_generation(), current);
            assert!(saved_enabled());
            a.disable_virtual_network_for_android_lease(current)
                .await
                .unwrap();
            let off = a.virtual_network_status().await;
            assert!(!off.running && !off.enabled && !saved_enabled());
            assert!(mesh.a_tun.is_closed());

            let (vpn, _) = LeaseTun::install(a, current).await;
            assert!(a.set_virtual_network_enabled(true).await.unwrap().running);
            let revoked = vpn.active_generation();
            // Simulate the two effects of onRevoke: lost consent and a closed fd.
            a.android_restore_vpn_authorization_required();
            vpn.close().await.unwrap();
            assert_eq!(
                a.android_virtual_network_runtime().authorization_state,
                Revoked
            );
            a.disable_virtual_network_for_android_lease(revoked)
                .await
                .unwrap();
            let runtime = a.android_virtual_network_runtime();
            assert!(!runtime.running);
            assert_eq!(runtime.authorization_state, Revoked);
            assert!(a.virtual_network_status().await.enabled && saved_enabled());

            a.set_virtual_network_enabled(false).await.unwrap();
            let (vpn, _) = LeaseTun::install(a, revoked).await;
            assert!(a.set_virtual_network_enabled(true).await.unwrap().running);
            let stopped = vpn.active_generation();
            // Host suspension closes the packet lease before runtime retirement.
            vpn.close().await.unwrap();
            a.disable_virtual_network_for_android_lease(stopped)
                .await
                .unwrap();
            let client = owner.take().unwrap();
            client.retire_runtime().await.unwrap();
            let runtime = client.android_virtual_network_runtime();
            assert!(!runtime.running && !vpn.is_active());
            assert_eq!(runtime.authorization_state, NoRevocation);
            assert!(client.virtual_network_status().await.enabled && saved_enabled());
        })
        .await;
    }
}

fn key_id(key: VerifyingKey) -> VerifyingKeyId {
    VerifyingKeyId::from_bytes(*key.as_bytes())
}

fn host_route(ip: Ipv4Addr) -> TunRoute {
    TunRoute::V4(Ipv4Cidr::new(ip, 32).unwrap())
}

#[derive(Clone, Copy)]
struct Vips {
    v4: Ipv4Addr,
    v6: Ipv6Addr,
}

fn mesh_ready(
    status: &VirtualNetworkStatusDto,
    host: &InMemoryTunController,
    peer: VerifyingKey,
    pool: &str,
) -> Option<Vips> {
    let (addresses, routes) = host.installed_config();
    let TunAddressConfig {
        ipv4: Some(v4),
        ipv6: Some(v6),
    } = addresses
    else {
        return None;
    };
    let other = status
        .peers
        .iter()
        .find(|other| other.peer == key_id(peer))?;
    let peer_v4 = other.ipv4.as_deref()?.parse().unwrap();
    let peer_v6 = other.ipv6.as_deref()?.parse().unwrap();
    (status.running
        && status.pool.ipv4_cidr == pool
        && other.online
        && status.local_ipv4.as_deref()?.parse::<Ipv4Addr>().ok()? == v4
        && status.local_ipv6.as_deref()?.parse::<Ipv6Addr>().ok()? == v6
        && routes.contains(&host_route(peer_v4))
        && routes.contains(&TunRoute::V6(Ipv6Cidr::new(peer_v6, 128).unwrap())))
    .then_some(Vips { v4, v6 })
}

struct Mesh<'a> {
    a: &'a NativeClient,
    b: &'a NativeClient,
    a_id: VerifyingKey,
    b_id: VerifyingKey,
    a_tun: InMemoryTunController,
    b_tun: InMemoryTunController,
}

impl<'a> Mesh<'a> {
    async fn start(a: &'a NativeClient, b: &'a NativeClient, lan_provider: bool) -> Self {
        let a_tun = install_tun(a, false).await;
        let b_tun = install_tun(b, lan_provider).await;
        Self::start_with_tuns(a, b, a_tun, b_tun).await
    }

    async fn start_with_tuns(
        a: &'a NativeClient,
        b: &'a NativeClient,
        a_tun: InMemoryTunController,
        b_tun: InMemoryTunController,
    ) -> Self {
        a.set_virtual_network_enabled(true).await.unwrap();
        b.set_virtual_network_enabled(true).await.unwrap();
        // Open a real business stream before injecting any DATAGRAM. The first
        // TUN packet must not be used to trigger a background member dial.
        ping_connection(a, b).await;
        Self {
            a,
            b,
            a_id: a.status().await.node.node_id,
            b_id: b.status().await.node.node_id,
            a_tun,
            b_tun,
        }
    }

    async fn ready(&self, pool: &str) -> (Vips, Vips) {
        within(
            READY,
            "both clients' VIPs, online peers and /32 + /128 routes",
            async {
                loop {
                    let a = self.a.virtual_network_status().await;
                    let b = self.b.virtual_network_status().await;
                    // VIPs are derived from random member keys; resolve the rare
                    // collision through the same public path a real member uses.
                    if a.pool.ipv4_cidr == pool
                        && b.pool.ipv4_cidr == pool
                        && a.local_conflict_unresolved
                        && b.local_conflict_unresolved
                    {
                        assert!(a.can_claim_conflict_ip() && b.can_claim_conflict_ip());
                        self.a
                            .claim_virtual_network_conflict_ip(None, None)
                            .await
                            .unwrap();
                        self.b.sync_services(self.a.address()).await.unwrap();
                        continue;
                    }
                    if let (Some(a), Some(b)) = (
                        mesh_ready(&a, &self.a_tun, self.b_id, pool),
                        mesh_ready(&b, &self.b_tun, self.a_id, pool),
                    ) {
                        let a_routes = self.a_tun.installed_routes();
                        let b_routes = self.b_tun.installed_routes();
                        assert!(a_routes.contains(&host_route(b.v4)));
                        assert!(b_routes.contains(&host_route(a.v4)));
                        assert!(
                            a_routes.contains(&TunRoute::V6(Ipv6Cidr::new(b.v6, 128).unwrap()))
                        );
                        assert!(
                            b_routes.contains(&TunRoute::V6(Ipv6Cidr::new(a.v6, 128).unwrap()))
                        );
                        break (a, b);
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await
    }

    async fn l1_allow(&self) {
        self.b
            .set_virtual_ip_acl(
                self.b_id,
                vec![VirtualIpRuleDto {
                    provider: key_id(self.b_id),
                    peer: key_id(self.a_id),
                    selector: selector(None),
                    effect: VirtualNetworkRuleEffect::Allow,
                }],
            )
            .await
            .unwrap();
        self.sync_provider_policy().await;
    }

    async fn sync_provider_policy(&self) {
        self.a.sync_services(self.b.address()).await.unwrap();
        // Ledger merge and TUN reconciliation have separate completion points.
        // Sending before both data planes resume could make a deny check vacuous.
        within(READY, "data planes to resume after policy sync", async {
            loop {
                if self.a.virtual_network_status().await.running
                    && self.b.virtual_network_status().await.running
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    async fn approve_lan(&self) -> SubnetRouteViewDto {
        let pending = self
            .b
            .advertise_virtual_network_route(LAN_PREFIX.into(), None, Some(ROUTE.into()))
            .await
            .expect("B must be able to advertise the simulated LAN");
        assert_pending(&pending);
        self.sync_provider_policy().await;
        let pending_at_a = self.a.list_virtual_network_routes().await.unwrap();
        assert_eq!(pending_at_a.len(), 1);
        assert_pending(&pending_at_a[0]);
        let error = self
            .a
            .accept_virtual_network_route(ROUTE.into(), SubnetAcceptMode::BareIpv4, None)
            .await
            .expect_err("consumer accepted an unapproved offer");
        assert!(error.to_string().contains("not approved"), "{error}");

        let approved = self
            .a
            .approve_virtual_network_route(ROUTE.into(), self.b_id)
            .await
            .unwrap();
        assert_eq!(approved.offers[0].approval, SubnetOfferApproval::Approved);
        assert!(
            !approved.local_accepted && !approved.installed,
            "{approved:?}"
        );
        assert!(!self.a_tun.installed_routes().contains(&lan_route()));
        self.b.sync_services(self.a.address()).await.unwrap();
        approved
    }

    async fn accept_lan(&self, mode: SubnetAcceptMode) -> SubnetRouteViewDto {
        let active = self
            .a
            .accept_virtual_network_route(ROUTE.into(), mode, None)
            .await
            .unwrap();
        assert_eq!(active.accept_mode, Some(mode));
        assert!(active.local_accepted && active.installed, "{active:?}");
        assert_eq!(active.blocked_reason, None);
        self.await_provider(active).await
    }

    async fn await_provider(&self, active: SubnetRouteViewDto) -> SubnetRouteViewDto {
        // Acceptance applies locally; provider readiness arrives separately on
        // the member control stream. Do not retry the write to wait for it.
        within(READY, "provider's ready offer", async {
            let route_id = active.route_id.clone();
            let mut view = active;
            loop {
                if view.active_provider == Some(key_id(self.b_id)) {
                    return view;
                }
                sleep(Duration::from_millis(10)).await;
                view = self
                    .a
                    .list_virtual_network_routes()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|r| r.route_id == route_id)
                    .expect("accepted route disappeared");
            }
        })
        .await
    }

    async fn l3_allow(&self) {
        self.b
            .set_subnet_acl(
                self.b_id,
                [VirtualNetworkProto::Udp, VirtualNetworkProto::Tcp]
                    .into_iter()
                    .map(|proto| SubnetRuleDto {
                        provider: key_id(self.b_id),
                        route_id: ROUTE.into(),
                        peer: key_id(self.a_id),
                        sub_prefix: Some(LAN_PREFIX.into()),
                        selector: selector(Some(proto)),
                        effect: VirtualNetworkRuleEffect::Allow,
                    })
                    .collect(),
            )
            .await
            .unwrap();
        self.sync_lan_acl().await;
    }

    async fn sync_lan_acl(&self) {
        self.sync_provider_policy().await;
        for route in self.a.list_virtual_network_routes().await.unwrap() {
            if route.installed && route.route_id == ROUTE {
                self.await_provider(route).await;
            }
        }
    }
}

fn selector(proto: Option<VirtualNetworkProto>) -> VirtualNetworkSelectorDto {
    VirtualNetworkSelectorDto {
        proto,
        port_start: None,
        port_end: None,
    }
}

fn lan_route() -> TunRoute {
    TunRoute::V4(LAN_PREFIX.parse().unwrap())
}

fn assert_pending(route: &SubnetRouteViewDto) {
    assert_eq!(route.route_id, ROUTE);
    assert_eq!(route.prefix, LAN_PREFIX);
    assert_eq!(route.offers.len(), 1);
    assert_eq!(route.offers[0].approval, SubnetOfferApproval::Pending);
    assert_eq!(route.offers[0].backup_for_route_id, None);
    assert_eq!(
        route.blocked_reason,
        Some(SubnetRouteBlockReason::NotApproved)
    );
    assert!(!route.local_accepted && !route.installed, "{route:?}");
}

async fn ping_connection(from: &NativeClient, to: &NativeClient) -> u64 {
    let reply = within(PACKET, "member ping", from.ping(to.address()))
        .await
        .unwrap();
    assert_eq!(reply["reply"], "PONG");
    assert!(
        !reply["transport"]["initial_data_path"].is_null(),
        "ping used legacy transport rather than the shared MemberConnection: {reply}"
    );
    reply["transport"]["connection"]
        .as_u64()
        .expect("ping must use the shared member connection")
}

fn ipv4(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, segment: &[u8]) -> Vec<u8> {
    let len = 20 + segment.len();
    let mut raw = vec![0; len];
    raw[0] = 0x45;
    raw[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    raw[6..8].copy_from_slice(&0x4000_u16.to_be_bytes());
    raw[8] = 64;
    raw[9] = proto;
    raw[12..16].copy_from_slice(&src.octets());
    raw[16..20].copy_from_slice(&dst.octets());
    let checksum = ipv4_header_checksum(&raw[..20]);
    raw[10..12].copy_from_slice(&checksum.to_be_bytes());
    raw[20..].copy_from_slice(segment);
    raw
}

fn udp_packet(src: IpAddr, dst: IpAddr, ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    let len = 8 + data.len();
    let mut segment = vec![0; len];
    segment[..2].copy_from_slice(&ports.0.to_be_bytes());
    segment[2..4].copy_from_slice(&ports.1.to_be_bytes());
    segment[4..6].copy_from_slice(&(len as u16).to_be_bytes());
    segment[8..].copy_from_slice(data);
    let checksum = match (src, dst) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => transport_checksum_v4(src, dst, UDP, &segment),
        (IpAddr::V6(src), IpAddr::V6(dst)) => transport_checksum_v6(src, dst, UDP, &segment),
        _ => panic!("a packet's endpoints must use the same IP family"),
    };
    segment[6..8].copy_from_slice(&if checksum == 0 { u16::MAX } else { checksum }.to_be_bytes());
    match (src, dst) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => ipv4(src, dst, UDP, &segment),
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            let mut raw = vec![0; 40];
            raw[0] = 0x60;
            raw[4..6].copy_from_slice(&(len as u16).to_be_bytes());
            raw[6] = UDP;
            raw[7] = 64;
            raw[8..24].copy_from_slice(&src.octets());
            raw[24..40].copy_from_slice(&dst.octets());
            raw.extend(segment);
            raw
        }
        _ => unreachable!(),
    }
}

fn echo_v4(src: Ipv4Addr, dst: Ipv4Addr, kind: u8) -> Vec<u8> {
    let mut icmp = vec![0x6d; usize::from(VN_MTU) - 20];
    icmp[..8].copy_from_slice(&[kind, 0, 0, 0, 0x12, 0x34, 0, 1]);
    let checksum = ipv4_header_checksum(&icmp);
    icmp[2..4].copy_from_slice(&checksum.to_be_bytes());
    ipv4(src, dst, 1, &icmp)
}

async fn receive(tun: &InMemoryTunController) -> Vec<u8> {
    within(PACKET, "inbound IP packet", tun.recv_inbound())
        .await
        .expect("TUN closed while receiving")
}

async fn no_packet(tun: &InMemoryTunController, what: &str) {
    match timeout(QUIET, tun.recv_inbound()).await {
        Err(_) => {}
        Ok(Some(raw)) => panic!("{what}: unexpectedly delivered {} bytes", raw.len()),
        Ok(None) => panic!("{what}: TUN closed instead of staying open"),
    }
}

async fn deliver(from: &InMemoryTunController, to: &InMemoryTunController, raw: &[u8]) {
    from.inject_outbound(raw.to_vec()).unwrap();
    assert_eq!(receive(to).await, raw, "TUN delivery changed the IP packet");
}

fn udp4(src: Ipv4Addr, dst: Ipv4Addr, ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    udp_packet(src.into(), dst.into(), ports, data)
}

const DEFAULT_POOL: &str = "100.64.0.0/10";
const L1_PORTS: (u16, u16) = (24_001, 24_002);
const L1_RETURN: (u16, u16) = (L1_PORTS.1, L1_PORTS.0);

// Keep the transport driver on this thread: it cannot drain the pressure
// datagrams between the VN poll and the desktop sender's wakeup.
#[tokio::test]
async fn desktop_preempts_pending_vn_without_replay_on_the_member_connection() {
    with_nodes(Admission::Member, async |a, b| {
        let mesh = Mesh::start(a, b, false).await;
        let (src, dst) = mesh.ready(DEFAULT_POOL).await;
        mesh.l1_allow().await;
        let connection = ping_connection(a, b).await;
        let peer = b.address().id;
        let packet = |payload: &[u8]| udp4(src.v4, dst.v4, L1_PORTS, payload);
        deliver(&mesh.a_tun, &mesh.b_tun, &packet(b"before pressure")).await;

        let mut input = [0u8; 24];
        input[..4].copy_from_slice(b"DI\x01\x00");
        input[11] = 1; // focus
        input[15] = 1; // sequence
        let pointer = miocube_native::desktop_stream::PointerDatagram {
            session_id: 1,
            motion_seq: 1,
            x: 12,
            y: 34,
        }
        .encode();

        // Losing the first fragment must discard the whole unsent suffix.
        // Count QUIC admissions, since reassembly alone would hide tail sends.
        for old_payload in [300, 1252] {
            let sent = a.observe_test_vn_send(peer, 340).unwrap();
            let stats = a
                .test_vn_preemption(peer, vec![input.to_vec(), pointer.to_vec()])
                .expect("mounted member writer");
            let before = stats();
            mesh.a_tun
                .inject_outbound(packet(&vec![0xaa; old_payload]))
                .unwrap();
            let ((), during) = tokio::join!(
                within(PACKET, "desktop admission and VN drain", async {
                    loop {
                        let now = stats();
                        if now.high_priority_sent == before.high_priority_sent + 2
                            && now.normal_queued_packets == 0
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }),
                ping_connection(a, b)
            );
            assert_eq!(during, connection);
            assert_eq!(sent(), 0);
            let drained = stats();
            assert_eq!(drained.normal_queued_bytes, 0);
            assert_eq!(
                drained.normal_dropped_for_priority,
                before.normal_dropped_for_priority + 1
            );
            assert_eq!(
                drained.normal_dropped_queue_full,
                before.normal_dropped_queue_full
            );

            let fresh = packet(&[0xbb; 1252]);
            deliver(&mesh.a_tun, &mesh.b_tun, &fresh).await;
            no_packet(&mesh.b_tun, "preempted VN packet replayed").await;
            assert_eq!(sent(), 4);
            let after = stats();
            assert_eq!(
                (after.normal_queued_packets, after.normal_queued_bytes),
                (0, 0)
            );
            assert_eq!(
                after.normal_dropped_for_priority,
                drained.normal_dropped_for_priority
            );
            assert_eq!(ping_connection(a, b).await, connection);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l1_mesh_tun_default_deny_stateful_return_and_mtu_1280() {
    with_nodes(Admission::Member, async |a, b| {
        let mesh = Mesh::start(a, b, false).await;
        let (a_vip, b_vip) = mesh.ready(DEFAULT_POOL).await;
        assert_eq!(a.virtual_network_status().await.mtu, 1280);
        assert_eq!(b.virtual_network_status().await.mtu, 1280);

        let echo = echo_v4(a_vip.v4, b_vip.v4, 8);
        assert_eq!(echo.len(), 1280);
        mesh.a_tun.inject_outbound(echo.clone()).unwrap();
        mesh.a_tun
            .inject_outbound(udp4(a_vip.v4, b_vip.v4, (24_003, 24_004), b"default deny"))
            .unwrap();
        no_packet(&mesh.b_tun, "L1 default deny for UDP and ICMP").await;

        mesh.l1_allow().await;
        assert!(
            a.get_virtual_network_acl(None)
                .await
                .unwrap()
                .virtual_ip_rules
                .is_empty()
        );
        assert_eq!(
            a.get_virtual_network_acl(Some(mesh.b_id))
                .await
                .unwrap()
                .virtual_ip_rules,
            vec![VirtualIpRuleDto {
                provider: key_id(mesh.b_id),
                peer: key_id(mesh.a_id),
                selector: selector(None),
                effect: VirtualNetworkRuleEffect::Allow,
            }]
        );
        // Nonuniform data exposes missing, duplicated, or reordered fragments.
        let payload: Vec<u8> = (0..1280 - 20 - 8).map(|i| (i % 251) as u8).collect();
        let request = udp4(a_vip.v4, b_vip.v4, L1_PORTS, &payload);
        assert_eq!(request.len(), 1280);
        let sent = a
            .observe_test_vn_send(b.address().id, 340)
            .expect("live member writer");
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;
        assert_eq!(
            sent(),
            4,
            "frames admitted to QUIC for the single TUN packet"
        );
        let mut return_payload = payload;
        return_payload.reverse();
        let reply = udp4(b_vip.v4, a_vip.v4, L1_RETURN, &return_payload);
        assert_eq!(reply.len(), 1280);
        deliver(&mesh.b_tun, &mesh.a_tun, &reply).await;

        // The same ICMP request is valid and deliverable after the grant.
        deliver(&mesh.a_tun, &mesh.b_tun, &echo).await;
        deliver(&mesh.b_tun, &mesh.a_tun, &echo_v4(b_vip.v4, a_vip.v4, 0)).await;
        mesh.b_tun
            .inject_outbound(udp4(
                b_vip.v4,
                a_vip.v4,
                (L1_RETURN.0, 24_005),
                b"unsolicited",
            ))
            .unwrap();
        no_packet(&mesh.a_tun, "new B-to-A UDP flow under default deny").await;
    })
    .await;
}

#[test]
fn vn_v2_reassembly_rejects_mixed_binding_handles() {
    let packet = echo_v4(LOOPBACK, LAN, 8);
    let peer = p2panda_core::SigningKey::generate().verifying_key();
    let mut table = ReassemblyTable::default();
    let now = Instant::now();
    const HANDLE: u64 = 0x0102_0304_0506_0708;
    let frames = encode_datagrams(7, HANDLE, &packet, 360).unwrap();
    let other = encode_datagrams(7, HANDLE + 1, &packet, 360).unwrap();
    assert_eq!(frames.len(), 4);
    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(&frame[..4], b"VN\x02\x01");
        assert_eq!(&frame[4..12], &HANDLE.to_be_bytes());
        assert_eq!(&frame[12..16], &7_u32.to_be_bytes());
        assert_eq!(frame[16..18], [index as u8, 4]);
    }
    assert_eq!(table.ingest(peer, &frames[0], now), Ok(None));
    assert_eq!(
        table.ingest(peer, &other[1], now),
        Err(ReassemblyError::Conflict)
    );
    for frame in &frames[1..] {
        assert_eq!(
            table.ingest(peer, frame, now),
            Ok(None),
            "conflict must discard the entire partial packet"
        );
    }
    assert_eq!(table.ingest(peer, &frames[0], now), Ok(Some(packet)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn triple_guest_rejection_blocks_tun_and_ignores_vn() {
    with_nodes(Admission::Guest, async |a, guest| {
        let a_tun = install_tun(a, false).await;
        assert!(a.set_virtual_network_enabled(true).await.unwrap().running);
        let guest_id = guest.status().await.node.node_id;
        let guest_tun = install_tun(guest, true).await;
        assert!(
            !guest_tun.is_open(),
            "reconciliation left the Guest TUN open"
        );

        let error = guest
            .set_virtual_network_enabled(true)
            .await
            .expect_err("guest enabled virtual networking");
        assert_eq!(
            error.to_string(),
            "guest devices cannot use virtual networking"
        );
        assert!(!guest_tun.is_open());
        let guest_status = guest.virtual_network_status().await;
        assert!(
            !guest_status.enabled && !guest_status.running,
            "{guest_status:?}"
        );
        assert_eq!(guest_status.local_ipv4, None);
        assert_eq!(guest_status.local_ipv6, None);
        assert!(guest_status.routes.is_empty());
        assert!(!guest_status.can_manage_local);
        assert!(guest_status.local_physical_subnets.is_empty());
        assert_eq!(
            guest_tun.configured_addresses(),
            TunAddressConfig::default()
        );
        assert!(guest_tun.installed_routes().is_empty());

        for error in [
            guest
                .set_virtual_ip_acl(guest_id, vec![])
                .await
                .unwrap_err(),
            guest
                .advertise_virtual_network_route(LAN_PREFIX.into(), None, None)
                .await
                .unwrap_err(),
            guest
                .accept_virtual_network_route(ROUTE.into(), SubnetAcceptMode::Via6, None)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                error.to_string(),
                "guest devices cannot use virtual networking"
            );
        }
        let attempted = udp4(
            Ipv4Addr::new(100, 64, 0, 9),
            a.virtual_network_status()
                .await
                .local_ipv4
                .unwrap()
                .parse()
                .unwrap(),
            L1_PORTS,
            b"guest must not enter the member data plane",
        );
        assert!(guest_tun.inject_outbound(attempted).is_err());
        no_packet(&a_tun, "guest L1 traffic at the member").await;

        let member_status = a.virtual_network_status().await;
        assert!(member_status.running);
        assert!(
            member_status
                .peers
                .iter()
                .all(|peer| peer.peer != key_id(guest_id)),
            "member assigned a peer VIP to the admitted guest: {member_status:?}"
        );
        // A is the only member, and no subnet routes were offered.
        assert!(a_tun.installed_routes().is_empty());
    })
    .await;
}

async fn udp_echo(
    socket: &UdpSocket,
    tun: &InMemoryTunController,
    request: Vec<u8>,
    message: &[u8],
) -> Vec<u8> {
    tun.inject_outbound(request).unwrap();
    let mut buffer = [0; 1280];
    let (len, observed_source) = within(
        PACKET,
        "UDP datagram on the real LAN socket",
        socket.recv_from(&mut buffer),
    )
    .await
    .unwrap();
    assert_eq!(
        observed_source.ip(),
        IpAddr::V4(LOOPBACK),
        "only the OS-facing UDP socket should use loopback"
    );
    assert_eq!(&buffer[..len], message);
    assert_eq!(
        within(
            PACKET,
            "LAN UDP echo write",
            socket.send_to(&buffer[..len], observed_source)
        )
        .await
        .unwrap(),
        len
    );
    receive(tun).await
}

async fn no_lan_udp(socket: &UdpSocket, tun: &InMemoryTunController, what: &str) {
    let mut buffer = [0; 1280];
    tokio::join!(no_packet(tun, what), async {
        assert!(
            timeout(QUIET, socket.recv_from(&mut buffer)).await.is_err(),
            "{what}: packet reached the real UDP socket"
        );
    });
}

fn check_ipv4_reply(raw: &[u8], src: Ipv4Addr, dst: Ipv4Addr, proto: u8) -> &[u8] {
    assert!(raw.len() >= 20, "truncated IPv4 header: {raw:?}");
    assert_eq!(raw[0] >> 4, 4);
    let len = usize::from(raw[0] & 15) * 4;
    assert!((20..=raw.len()).contains(&len));
    assert_eq!(
        usize::from(u16::from_be_bytes(raw[2..4].try_into().unwrap())),
        raw.len()
    );
    assert_eq!(raw[9], proto);
    assert_eq!(raw[12..16], src.octets());
    assert_eq!(raw[16..20], dst.octets());
    assert_eq!(ipv4_header_checksum(&raw[..len]), 0);
    assert_eq!(transport_checksum_v4(src, dst, proto, &raw[len..]), 0);
    &raw[len..]
}

fn check_udp(segment: &[u8], src_port: u16, dst_port: u16, data: &[u8]) {
    assert_eq!(segment.len(), 8 + data.len());
    assert_eq!(segment[..2], src_port.to_be_bytes());
    assert_eq!(segment[2..4], dst_port.to_be_bytes());
    assert_eq!(segment[4..6], (segment.len() as u16).to_be_bytes());
    assert_ne!(segment[6..8], [0, 0], "missing UDP checksum");
    assert_eq!(&segment[8..], data);
}

// Minimum TCP peer on the TUN side; the server side is a real OS TCP socket.
// Sequence numbers use wrapping arithmetic because the bridge chooses its ISN.
struct TunTcp<'a> {
    tun: &'a InMemoryTunController,
    from: SocketAddrV4,
    to: SocketAddrV4,
    seq: u32,
    ack: u32,
}

struct TcpReply {
    seq: u32,
    ack: u32,
    flags: u8,
    data: Vec<u8>,
}

fn tcp4(
    from: SocketAddrV4,
    to: SocketAddrV4,
    seq: u32,
    ack: u32,
    flags: u8,
    data: &[u8],
) -> Vec<u8> {
    let mut segment = vec![0; 20];
    segment[..2].copy_from_slice(&from.port().to_be_bytes());
    segment[2..4].copy_from_slice(&to.port().to_be_bytes());
    segment[4..8].copy_from_slice(&seq.to_be_bytes());
    segment[8..12].copy_from_slice(&ack.to_be_bytes());
    segment[12] = 5 << 4;
    segment[13] = flags;
    segment[14..16].copy_from_slice(&4096_u16.to_be_bytes());
    segment.extend_from_slice(data);
    let (src, dst) = (*from.ip(), *to.ip());
    let checksum = transport_checksum_v4(src, dst, 6, &segment);
    segment[16..18].copy_from_slice(&checksum.to_be_bytes());
    ipv4(src, dst, 6, &segment)
}

#[test]
fn reordered_download_gap_accepts_old_ack_but_not_future_ack_across_wrap() {
    use miocube_core::virtual_network::acl_conntrack::L3Flow;
    let src = SocketAddrV4::new(Ipv4Addr::new(100, 64, 0, 7), 41000);
    let dst = SocketAddrV4::new(LAN, 443);
    let now = Instant::now();
    let m = u32::MAX - 49;
    let b = u32::MAX - 599;
    let syn = tcp4(src, dst, m - 1, 0, TCP_SYN, &[]);
    let start = L3Flow::start(&parse_unicast_l3_packet(&syn).unwrap(), &syn, now).unwrap();
    let observe = |flow: L3Flow, raw: Vec<u8>, returning, at| {
        flow.observe(&parse_unicast_l3_packet(&raw).unwrap(), &raw, returning, at)
    };
    let syn_ack = tcp4(dst, src, b - 1, m, TCP_SYN | TCP_ACK, &[]);
    let flow = observe(start, syn_ack, true, now).unwrap();
    let flow = observe(flow, tcp4(src, dst, m, b, TCP_ACK, &[]), false, now).unwrap();
    let flow = observe(flow, tcp4(src, dst, m, b, TCP_ACK, &[7; 100]), false, now).unwrap();
    let first = |ack| tcp4(dst, src, b, ack, TCP_ACK, &[1; 1200]);
    let second = tcp4(
        dst,
        src,
        b.wrapping_add(1200),
        m.wrapping_add(100),
        TCP_ACK,
        &[2; 1200],
    );
    let in_order = observe(flow, first(m), true, now).unwrap();
    assert!(observe(in_order, second.clone(), true, now).is_some());
    let gap = observe(flow, second, true, now).unwrap();
    let later = now + Duration::from_secs(1);
    assert!(observe(gap, first(m.wrapping_add(101)), true, later).is_none());
    let filled = observe(gap, first(m), true, later).unwrap();
    assert_eq!(filled.deadline(), gap.deadline());
}

impl<'a> TunTcp<'a> {
    async fn connect(
        tun: &'a InMemoryTunController,
        vip: Ipv4Addr,
        listener: &TcpListener,
    ) -> (Self, TcpStream) {
        let mut flow = Self {
            tun,
            from: SocketAddrV4::new(vip, 24_021),
            to: SocketAddrV4::new(LAN, listener.local_addr().unwrap().port()),
            seq: 100_000,
            ack: 0,
        };
        flow.send(TCP_SYN, &[]);
        flow.seq += 1;
        let syn_ack = flow.receive().await;
        assert_eq!(syn_ack.flags, TCP_SYN | TCP_ACK);
        assert_eq!(syn_ack.ack, flow.seq);
        assert!(syn_ack.data.is_empty());
        flow.ack = syn_ack.seq.wrapping_add(1);
        flow.send(TCP_ACK, &[]);
        let (lan, source) = within(PACKET, "real LAN TCP accept", listener.accept())
            .await
            .unwrap();
        assert_eq!(
            source.ip(),
            IpAddr::V4(LOOPBACK),
            "only the OS-facing TCP socket should use loopback"
        );
        (flow, lan)
    }

    fn send(&self, flags: u8, data: &[u8]) {
        self.tun
            .inject_outbound(tcp4(self.from, self.to, self.seq, self.ack, flags, data))
            .unwrap();
    }

    async fn receive(&self) -> TcpReply {
        let raw = receive(self.tun).await;
        let segment = check_ipv4_reply(&raw, *self.to.ip(), *self.from.ip(), 6);
        assert!(segment.len() >= 20, "truncated TCP header");
        assert_eq!(segment[..2], self.to.port().to_be_bytes());
        assert_eq!(segment[2..4], self.from.port().to_be_bytes());
        let header_len = usize::from(segment[12] >> 4) * 4;
        assert!((20..=segment.len()).contains(&header_len));
        TcpReply {
            seq: u32::from_be_bytes(segment[4..8].try_into().unwrap()),
            ack: u32::from_be_bytes(segment[8..12].try_into().unwrap()),
            flags: segment[13],
            data: segment[header_len..].to_vec(),
        }
    }

    async fn echo(&mut self, lan: &mut TcpStream, message: &[u8]) {
        self.send(TCP_PSH | TCP_ACK, message);
        self.seq = self.seq.wrapping_add(message.len() as u32);
        let mut data = vec![0; message.len()];
        within(
            PACKET,
            "TCP payload at LAN server",
            lan.read_exact(&mut data),
        )
        .await
        .unwrap();
        assert_eq!(data, message);
        within(PACKET, "LAN TCP echo write", lan.write_all(&data))
            .await
            .unwrap();

        // The OS is free to split a write into multiple reads at the bridge.
        // Consume and ACK each in-order segment, including a pure ACK if sent.
        within(PACKET, "echoed TCP payload on the TUN", async {
            let mut offset = 0;
            while offset < message.len() {
                let reply = self.receive().await;
                let reply_end = reply.seq.wrapping_add(reply.data.len() as u32);
                if reply.flags & !(TCP_ACK | TCP_PSH) == 0
                    && reply_end.wrapping_sub(self.ack) as i32 <= 0
                    && reply.ack.wrapping_sub(self.seq) as i32 <= 0
                    && (!reply.data.is_empty() || reply.ack != self.seq || reply.seq != self.ack)
                {
                    if !reply.data.is_empty() {
                        self.send(TCP_ACK, &[]);
                    }
                    continue;
                }
                assert_eq!(reply.ack, self.seq);
                assert_eq!(reply.seq, self.ack);
                if reply.data.is_empty() {
                    assert_eq!(reply.flags, TCP_ACK);
                    continue;
                }
                assert_eq!(reply.flags, TCP_PSH | TCP_ACK);
                let end = offset + reply.data.len();
                assert!(end <= message.len(), "TCP echo exceeded the sent length");
                assert_eq!(reply.data, message[offset..end]);
                offset = end;
                self.ack = self.ack.wrapping_add(reply.data.len() as u32);
                self.send(TCP_ACK, &[]);
            }
        })
        .await;
    }

    async fn keepalive(&self, data: &[u8]) {
        self.tun
            .inject_outbound(tcp4(
                self.from,
                self.to,
                self.seq.wrapping_sub(1),
                self.ack,
                TCP_ACK,
                data,
            ))
            .unwrap();
        let reply = self.receive().await;
        assert_eq!(
            (reply.seq, reply.ack, reply.flags),
            (self.ack, self.seq, TCP_ACK)
        );
        assert!(reply.data.is_empty());
    }

    async fn finish(mut self, lan: &mut TcpStream, before_ack: impl FnOnce()) {
        self.send(TCP_FIN | TCP_ACK, &[]);
        self.seq = self.seq.wrapping_add(1);
        let ack = self.receive().await;
        assert_eq!((ack.flags, ack.ack, ack.seq), (TCP_ACK, self.seq, self.ack));
        assert_eq!(
            within(PACKET, "LAN TCP half-close", lan.read(&mut [0]))
                .await
                .unwrap(),
            0
        );
        within(PACKET, "LAN TCP FIN", lan.shutdown()).await.unwrap();
        let fin = self.receive().await;
        assert_eq!(
            (fin.flags, fin.ack, fin.seq),
            (TCP_FIN | TCP_ACK, self.seq, self.ack)
        );
        self.ack = self.ack.wrapping_add(1);
        before_ack();
        self.send(TCP_ACK, &[]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_final_ack_and_upload_abort_release_the_provider_socket() {
    with_nodes(Admission::Member, async |a, b| {
        let mesh = Mesh::start(a, b, true).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        mesh.l3_allow().await;
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.echo(&mut lan, b"before FIN").await;
        let mut stats = None;
        flow.finish(&mut lan, || {
            // The final ACK commits at the consumer, then loses its send turn.
            let pressure = a
                .test_vn_preemption(b.address().id, vec![b"DI".to_vec()])
                .unwrap();
            stats = Some((pressure().normal_dropped_for_priority, pressure));
        })
        .await;
        let (before, pressure) = stats.unwrap();
        within(PACKET, "replacement ACK reaches the provider", async {
            while pressure().normal_dropped_for_priority == before
                || b.virtual_network_status().await.active_snat_flows != 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(pressure().normal_dropped_for_priority, before + 1);
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        no_packet(&mesh.a_tun, "duplicate provider FIN").await;

        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.send(TCP_ACK | TCP_PSH, b"upload");
        flow.seq = flow.seq.wrapping_add(6);
        flow.send(TCP_RST | TCP_ACK, &[]);
        let mut data = [0; 6];
        within(
            PACKET,
            "upload at silent LAN socket",
            lan.read_exact(&mut data),
        )
        .await
        .unwrap();
        assert_eq!(&data, b"upload");
        expect_lan_closed(&mut lan).await;
        within(TEARDOWN, "release after reset", async {
            while b.virtual_network_status().await.active_snat_flows != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l3_subnet_three_gates_scoped_snat_4via6_and_roaming_overlap() {
    with_nodes(Admission::Member, async |a, b| {
        let udp = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let tcp = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let port = udp.local_addr().unwrap().port();
        let mesh = Mesh::start(a, b, true).await;
        let (vip, provider_vip) = mesh.ready(DEFAULT_POOL).await;
        let error = b
            .advertise_virtual_network_route("127.0.0.0/8".into(), None, Some(ROUTE.into()))
            .await
            .expect_err("the LAN test hook must not allow advertising loopback");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        let approved = mesh.approve_lan().await;
        mesh.l1_allow().await;

        mesh.a_tun
            .inject_outbound(udp4(
                vip.v4,
                LAN,
                (24_011, port),
                b"approved but not accepted",
            ))
            .unwrap();
        no_lan_udp(&udp, &mesh.a_tun, "missing consumer acceptance").await;

        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        assert!(mesh.a_tun.installed_routes().contains(&lan_route()));
        let acl = b.get_virtual_network_acl(None).await.unwrap();
        assert_eq!(acl.virtual_ip_rules.len(), 1);
        assert!(acl.subnet_rules.is_empty());
        deliver(
            &mesh.a_tun,
            &mesh.b_tun,
            &udp4(vip.v4, provider_vip.v4, L1_PORTS, b"L1 allowed"),
        )
        .await;
        mesh.a_tun
            .inject_outbound(udp4(vip.v4, LAN, (24_011, port), b"no L3 grant"))
            .unwrap();
        no_lan_udp(&udp, &mesh.a_tun, "L1 grant must not authorize L3").await;

        mesh.l3_allow().await;
        let message = b"hello-l3-udp";
        let reply = udp_echo(
            &udp,
            &mesh.a_tun,
            udp4(vip.v4, LAN, (24_011, port), message),
            message,
        )
        .await;
        check_udp(
            check_ipv4_reply(&reply, LAN, vip.v4, UDP),
            port,
            24_011,
            message,
        );

        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &tcp).await;
        flow.echo(&mut lan, b"hello-l3").await;
        flow.finish(&mut lan, || {}).await;

        // set_physical_subnets emits the driver's roaming notification itself.
        mesh.a_tun
            .set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 30))])
            .unwrap();
        within(
            TEARDOWN,
            "roaming overlap to remove the bare route",
            async {
                loop {
                    let route = a.list_virtual_network_routes().await.unwrap().remove(0);
                    if route.blocked_reason == Some(SubnetRouteBlockReason::LocalOverlap)
                        && !mesh.a_tun.installed_routes().contains(&lan_route())
                    {
                        assert_eq!(route.route_id, ROUTE);
                        assert_eq!(route.accept_mode, Some(SubnetAcceptMode::BareIpv4));
                        assert_eq!(
                            route.overlapping_local_subnets,
                            [format!("test-lan · {LAN_PREFIX}")]
                        );
                        assert!(route.local_accepted && !route.installed, "{route:?}");
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await;

        let via6 = mesh.accept_lan(SubnetAcceptMode::Via6).await;
        assert_eq!(via6.site_id, approved.site_id);
        let pool = a.virtual_network_status().await.pool;
        let pool = VirtualNetworkPool {
            ipv4: pool.ipv4_cidr.parse().unwrap(),
            ipv6_ula: pool.ipv6_ula_cidr.parse().unwrap(),
        };
        let mapped = encode_via6(&pool, approved.site_id, LAN);
        let mut expected = pool.ipv6_ula.addr().octets();
        expected[6..8].copy_from_slice(&[0x46, 0x01]);
        expected[8..12].copy_from_slice(&approved.site_id.to_be_bytes());
        let site_prefix = Ipv6Cidr::new(Ipv6Addr::from(expected), 96).unwrap();
        assert_eq!(via6.via6_prefix, site_prefix.to_string());
        assert!(
            mesh.a_tun
                .installed_routes()
                .contains(&TunRoute::V6(site_prefix))
        );
        assert!(!mesh.a_tun.installed_routes().contains(&lan_route()));

        let message = b"hello-4via6";
        let reply = udp_echo(
            &udp,
            &mesh.a_tun,
            udp_packet(vip.v6.into(), mapped.into(), (24_012, port), message),
            message,
        )
        .await;
        let parsed =
            parse_unicast_l3_packet(&reply).expect("4via6 must return a valid IPv6 packet");
        assert_eq!(parsed.version, IpVersion::V6);
        assert_eq!(
            (parsed.src, parsed.dst),
            (IpAddr::V6(mapped), IpAddr::V6(vip.v6))
        );
        assert_eq!(parsed.proto, VnProto::Udp);
        // No extensions are needed in the reply; verify the IPv6 UDP checksum
        // against the outer addresses, not the LAN IPv4 tuple.
        assert_eq!(parsed.header_len, 40);
        let segment = &reply[parsed.header_len..];
        check_udp(segment, port, 24_012, message);
        assert_eq!(transport_checksum_v6(mapped, vip.v6, UDP, segment), 0);
    })
    .await;
}

async fn expect_lan_closed(lan: &mut TcpStream) {
    match within(
        TEARDOWN,
        "close of the pinned TCP socket",
        lan.read(&mut [0]),
    )
    .await
    {
        Ok(0) => {}
        Err(error) if is_tcp_close(&error) => {}
        other => panic!("LAN socket remained usable: {other:?}"),
    }
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn standalone_rejects_enable_before_persistence_and_retires_a_live_exit() {
    with_nodes(Admission::Member, async |a, b| {
        b.test_require_vn_service();
        b.set_virtual_network_service_mode(false);
        let host = install_tun(b, true).await;
        b.test_fail_next_local_policy_replace().await;
        let error = b.set_virtual_network_enabled(true).await.unwrap_err();
        assert!(error.to_string().contains("service mode"), "{error}");
        assert!(!b.virtual_network_status().await.enabled);

        b.set_virtual_network_service_mode(true);
        // The rejected attempt must not have reached local replacement.
        let error = b.set_virtual_network_enabled(true).await.unwrap_err();
        assert_eq!(error.to_string(), "policy replacement interrupted");
        let mesh = Mesh::start_with_tuns(a, b, install_tun(a, false).await, host).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.l3_allow().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.echo(&mut lan, b"service").await;
        let connection = ping_connection(a, b).await;

        b.set_virtual_network_service_mode(false);
        let status = b.virtual_network_status().await;
        assert!(status.enabled && !status.supported && !status.running);
        assert_eq!(status.active_snat_flows, 0);
        assert!(!status.routes[0].offers[0].provider_online);
        expect_lan_closed(&mut lan).await;
        within(READY, "exit withdrawal on the live control stream", async {
            while a.virtual_network_status().await.routes[0]
                .active_provider
                .is_some()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(ping_connection(a, b).await, connection);
    })
    .await;
}

#[cfg(not(target_os = "android"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subnet_rekey_suspends_surviving_tuples_until_confirmation_but_withdrawal_retires_them() {
    with_nodes(Admission::Member, async |a, b| {
        let (tun, pending) = install_write_gated_tun(a).await;
        let mesh = Mesh::start_with_tuns(a, b, tun, install_tun(b, true).await).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.l3_allow().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let connection = ping_connection(a, b).await;
        let udp = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let ports = (24_053, udp.local_addr().unwrap().port());
        let release = a.test_hold_vn_queue(b.address().id).unwrap();
        mesh.a_tun
            .inject_outbound(udp4(vip.v4, LAN, ports, b"queue full"))
            .unwrap();
        no_lan_udp(&udp, &mesh.a_tun, "L3 queue refusal").await;
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        release();
        let kept = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let denied = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (mut tcp, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &kept).await;
        tcp.echo(&mut lan, b"keep").await;
        tcp.keepalive(&[]).await;
        let (mut other, mut closed) = TunTcp::connect(&mesh.a_tun, vip.v4, &denied).await;
        other.echo(&mut closed, b"deny").await;

        let send = |payload: &[u8]| {
            mesh.a_tun
                .inject_outbound(udp4(vip.v4, LAN, ports, payload))
                .unwrap()
        };
        let request = async |payload: &[u8]| {
            send(payload);
            let mut buf = [0; 128];
            let (n, source) = within(PACKET, "original UDP socket", udp.recv_from(&mut buf))
                .await
                .unwrap();
            assert_eq!(&buf[..n], payload);
            source
        };
        a.advance_test_l3_time(Duration::ZERO);
        let source = request(b"before edit").await;
        pending.armed.store(true, Ordering::Release);
        udp.send_to(b"queued old return", source).await.unwrap();
        within(
            PACKET,
            "old return blocked at TUN write",
            pending.reached.notified(),
        )
        .await;

        let mut acl = [VirtualNetworkProto::Tcp, VirtualNetworkProto::Udp]
            .into_iter()
            .map(|proto| SubnetRuleDto {
                selector: selector(Some(proto)),
                sub_prefix: Some(LAN_PREFIX.into()),
                ..l3_rule(mesh.b_id, mesh.a_id, ROUTE)
            })
            .collect::<Vec<_>>();
        let port = denied.local_addr().unwrap().port();
        acl.push(SubnetRuleDto {
            selector: VirtualNetworkSelectorDto {
                proto: Some(VirtualNetworkProto::Tcp),
                port_start: Some(port),
                port_end: Some(port),
            },
            effect: VirtualNetworkRuleEffect::Deny,
            sub_prefix: Some(LAN_PREFIX.into()),
            ..l3_rule(mesh.b_id, mesh.a_id, ROUTE)
        });
        for additive in [false, true] {
            if additive {
                acl.push(SubnetRuleDto {
                    selector: selector(Some(VirtualNetworkProto::Icmp)),
                    sub_prefix: Some(LAN_PREFIX.into()),
                    ..l3_rule(mesh.b_id, mesh.a_id, ROUTE)
                });
            }
            // Stop the actual LAN byte between assembly under g and admission
            // under g'. Both runs change the session, only one denies its target.
            let (assembled, reached) = tokio::sync::oneshot::channel();
            let (resume, paused) = std::sync::mpsc::channel();
            b.test_before_tcp_reply(move || {
                let _ = assembled.send(());
                tokio::task::block_in_place(|| paused.recv_timeout(READY)).unwrap();
            });
            if additive {
                lan.write_all(b"K").await.unwrap();
            } else {
                closed.write_all(b"D").await.unwrap();
            }
            within(PACKET, "assembled reply before admission", reached)
                .await
                .unwrap();
            b.test_hold_vn_confirmations(true);
            b.set_subnet_acl(mesh.b_id, acl.clone()).await.unwrap();
            resume.send(()).unwrap();
            if !additive {
                expect_lan_closed(&mut closed).await;
            }
            mesh.sync_provider_policy().await;
            let status = a.virtual_network_status().await;
            assert_eq!(status.active_conntrack_flows, 2);
            assert_eq!(b.virtual_network_status().await.active_snat_flows, 2);
            let route = status
                .routes
                .into_iter()
                .find(|r| r.route_id == ROUTE)
                .unwrap();
            assert!(route.installed && route.active_provider.is_none());
            if !additive {
                pending.release.notify_one();
            }
            tcp.send(TCP_ACK | TCP_PSH, b"paused");
            send(b"paused");
            udp.send_to(b"unconfirmed return", source).await.unwrap();
            tokio::join!(no_lan_udp(&udp, &mesh.a_tun, "suspended grant"), async {
                assert!(timeout(QUIET, lan.read(&mut [0])).await.is_err());
            });
            b.test_hold_vn_confirmations(false);
            mesh.await_provider(route).await;
            if additive {
                let byte = tcp.receive().await;
                assert_eq!((byte.seq, byte.ack), (tcp.ack, tcp.seq));
                assert_eq!(byte.data, b"K");
                tcp.ack = tcp.ack.wrapping_add(1);
                tcp.send(TCP_ACK, &[]);
            }
            tcp.echo(&mut lan, b"same stream").await;
            tcp.keepalive(&[]).await;
            assert_eq!(request(b"same tuple").await, source);
            udp.send_to(b"new return", source).await.unwrap();
            let reply = receive(&mesh.a_tun).await;
            check_udp(
                check_ipv4_reply(&reply, LAN, vip.v4, UDP),
                ports.1,
                ports.0,
                b"new return",
            );
        }
        // Pausing a grant must not refresh its tuples. Keep the provider
        // lease healthy while only the consumer clock crosses UDP expiry.
        a.advance_test_l3_time(Duration::from_secs(59));
        b.test_hold_vn_confirmations(true);
        within(READY, "confirmation pause before withdrawal", async {
            while a.virtual_network_status().await.routes[0]
                .active_provider
                .is_some()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 2);
        send(b"must not extend UDP");
        udp.send_to(b"late return", source).await.unwrap();
        no_lan_udp(&udp, &mesh.a_tun, "paused before expiry").await;
        a.advance_test_l3_time(Duration::from_secs(1));
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 1);
        b.withdraw_virtual_network_route(ROUTE.into())
            .await
            .unwrap();
        expect_lan_closed(&mut lan).await;
        expect_udp_released(source).await;
        mesh.sync_provider_policy().await;
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        assert_eq!(ping_connection(a, b).await, connection);
    })
    .await;
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn provider_socket_survives_consumer_driver_loss_but_not_node_disable() {
    with_nodes(Admission::Member, async |a, b| {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (driver, host) = InMemoryTun::new(TunConfig::default());
        let driver = Arc::new(driver);
        host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 20))])
            .unwrap();
        b.install_test_virtual_network_tun(driver.clone(), true)
            .await;
        let mesh = Mesh::start_with_tuns(a, b, install_tun(a, false).await, host).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.l3_allow().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let connection = ping_connection(a, b).await;
        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.echo(&mut lan, b"before driver loss").await;

        driver.close().await.unwrap();
        within(READY, "consumer driver retirement", async {
            while b
                .virtual_network_status()
                .await
                .unsupported_reason
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(!b.virtual_network_status().await.running);
        flow.echo(&mut lan, b"same approved exit").await;
        let replacement = install_tun(b, true).await;
        assert!(b.virtual_network_status().await.running);
        flow.echo(&mut lan, b"same socket after consumer restart")
            .await;
        b.set_virtual_network_enabled(false).await.unwrap();
        assert!(replacement.is_closed());
        expect_lan_closed(&mut lan).await;
        assert_eq!(ping_connection(a, b).await, connection);
    })
    .await;
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn renamed_or_missing_interface_cannot_inherit_the_pinned_offer() {
    with_nodes(Admission::Member, async |a, b| {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let mesh = Mesh::start(a, b, true).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.l3_allow().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let connection = ping_connection(a, b).await;
        let original = lan_subnet(Ipv4Addr::new(198, 18, 0, 20));
        let mut renamed = original.clone();
        renamed.interface_name = "replacement".into();
        for inventory in [vec![renamed], vec![]] {
            let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
            flow.echo(&mut lan, b"original pin").await;
            mesh.b_tun.set_physical_subnets(inventory).unwrap();
            expect_lan_closed(&mut lan).await;
            let offline = within(READY, "provider to withdraw its grant", async {
                loop {
                    let route = a.list_virtual_network_routes().await.unwrap().remove(0);
                    if route.active_provider.is_none() {
                        break route;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(b.virtual_network_status().await.running);
            assert_eq!(ping_connection(a, b).await, connection);
            mesh.b_tun
                .set_physical_subnets(vec![original.clone()])
                .unwrap();
            mesh.await_provider(offline).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l3_original_socket_survives_idle_and_half_close_until_its_state_deadline() {
    with_nodes(Admission::Member, async |a, b| {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let mesh = Mesh::start(a, b, true).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        mesh.l3_allow().await;
        let advance = |secs| {
            a.advance_test_l3_time(Duration::from_secs(secs));
            b.advance_test_l3_time(Duration::from_secs(secs));
        };
        advance(0);
        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.echo(&mut lan, b"before idle").await;
        flow.keepalive(&[]).await;
        advance(7439);
        flow.keepalive(b"x").await;
        advance(301);
        flow.echo(&mut lan, b"same connection").await;

        flow.send(TCP_FIN | TCP_ACK, &[]);
        flow.seq = flow.seq.wrapping_add(1);
        let ack = flow.receive().await;
        assert_eq!((ack.flags, ack.ack), (TCP_ACK, flow.seq));
        assert_eq!(
            within(PACKET, "half-close", lan.read(&mut [0]))
                .await
                .unwrap(),
            0
        );
        advance(301);
        lan.write_all(b"R").await.unwrap();
        let result = flow.receive().await;
        assert_eq!(result.data, b"R");
        assert_eq!((result.seq, result.ack), (flow.ack, flow.seq));
        flow.ack = flow.ack.wrapping_add(1);
        // A pure ACK only queues a TUN packet. Carry the ACK for R on a
        // keepalive so the bridge confirms it before LAN EOF can race it.
        flow.keepalive(&[]).await;
        lan.shutdown().await.unwrap();
        let fin = flow.receive().await;
        assert_eq!((fin.flags, fin.seq), (TCP_FIN | TCP_ACK, flow.ack));
        // Withhold the final ACK. Neither side gets a sliding closing timer.
        advance(14);
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 1);
        let retry = flow.receive().await;
        assert_eq!((retry.flags, retry.seq), (fin.flags, fin.seq));
        advance(1);
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        no_packet(&mesh.a_tun, "expired FIN retransmission").await;

        // A new SYN on the exact tuple must reach a fresh LAN socket.
        let (flow, mut lan) = TunTcp::connect(&mesh.a_tun, vip.v4, &listener).await;
        flow.keepalive(&[]).await;
        advance(7439);
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 1);
        assert!(
            timeout(Duration::from_millis(100), lan.read(&mut [0]))
                .await
                .is_err()
        );
        advance(1);
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        expect_lan_closed(&mut lan).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instant_revocation_tears_down_l1_and_l3_without_closing_shared_quic() {
    with_nodes(Admission::Member, async |a, b| {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let mesh = Mesh::start(a, b, true).await;
        let (a_vip, b_vip) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        mesh.l1_allow().await;
        mesh.l3_allow().await;

        let connection = ping_connection(a, b).await;
        let request = udp4(a_vip.v4, b_vip.v4, L1_PORTS, b"active request");
        let reply = udp4(b_vip.v4, a_vip.v4, L1_RETURN, b"active return");
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;
        deliver(&mesh.b_tun, &mesh.a_tun, &reply).await;
        a.advance_test_l3_time(Duration::ZERO);
        b.advance_test_l3_time(Duration::ZERO);
        let (mut flow, mut lan) = TunTcp::connect(&mesh.a_tun, a_vip.v4, &listener).await;
        flow.echo(&mut lan, b"live before revocation").await;
        flow.keepalive(&[]).await;
        a.advance_test_l3_time(Duration::from_secs(301));
        b.advance_test_l3_time(Duration::from_secs(301));
        flow.echo(&mut lan, b"still live").await;

        // Revoke L3 first: an unrelated policy edit must not get credit for
        // closing this socket. Keep the same LAN handle and member session.
        let (_, during) = within(
            TEARDOWN,
            "L3 ACL revocation and physical TCP socket close",
            async {
                tokio::join!(
                    async {
                        let acl = b.set_subnet_acl(mesh.b_id, vec![]).await.unwrap();
                        assert!(acl.subnet_rules.is_empty());
                        assert_eq!(acl.virtual_ip_rules.len(), 1);
                        // A write might be buffered before FIN is observed.
                        // No post-revocation LAN bytes may arrive at A either way.
                        if let Err(error) = lan.write_all(b"post-revocation LAN bytes").await {
                            assert!(
                                is_tcp_close(&error),
                                "unexpected TCP write failure: {error}"
                            );
                        }
                        match lan.read(&mut [0]).await {
                            Ok(0) => {}
                            Err(error) if is_tcp_close(&error) => {}
                            other => {
                                panic!("revoked TCP connection still delivered data: {other:?}")
                            }
                        }
                    },
                    ping_connection(a, b),
                )
            },
        )
        .await;
        assert_eq!(
            during, connection,
            "L3 teardown replaced the live connection"
        );

        // Try the existing tuple and a fresh SYN: neither should reach LAN.
        mesh.sync_provider_policy().await;
        flow.send(TCP_PSH | TCP_ACK, b"post-revocation TUN bytes");
        let fresh = TunTcp {
            from: SocketAddrV4::new(a_vip.v4, 24_022),
            ack: 0,
            ..flow
        };
        fresh.send(TCP_SYN, &[]);
        tokio::join!(
            no_packet(&mesh.a_tun, "revoked LAN data and TCP replies"),
            async {
                assert!(
                    timeout(QUIET, listener.accept()).await.is_err(),
                    "revoked SYN opened a new LAN socket"
                );
            }
        );

        // L1 was still granted during L3 teardown; refresh the exact flow
        // immediately before removing its grant.
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;
        deliver(&mesh.b_tun, &mesh.a_tun, &reply).await;
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 1);
        within(TEARDOWN, "L1 ACL revocation", async {
            let acl = b.set_virtual_ip_acl(mesh.b_id, vec![]).await.unwrap();
            assert!(acl.virtual_ip_rules.is_empty());
            assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 0);
        })
        .await;

        // Check the provider's revoked state directly. A fresh packet forged
        // at B with the reverse tuple is not a queued, pre-revocation reply.
        mesh.a_tun.inject_outbound(request.clone()).unwrap();
        let ((), after) = tokio::join!(
            no_packet(&mesh.b_tun, "previously allowed L1 request"),
            within(
                TEARDOWN,
                "sibling ping after both ACL revocations",
                ping_connection(a, b)
            ),
        );
        assert_eq!(
            after, connection,
            "revocation replaced the shared QUIC connection"
        );

        // A transient pause during ledger reconciliation cannot account for
        // the drop: repeat on both running data planes with the revoke applied.
        mesh.sync_provider_policy().await;
        assert!(
            a.get_virtual_network_acl(Some(mesh.b_id))
                .await
                .unwrap()
                .virtual_ip_rules
                .is_empty()
        );
        mesh.a_tun.inject_outbound(request).unwrap();
        mesh.a_tun
            .inject_outbound(udp4(
                a_vip.v4,
                b_vip.v4,
                (L1_PORTS.0 + 1, L1_PORTS.1),
                b"fresh flow after revoke",
            ))
            .unwrap();
        mesh.b_tun.inject_outbound(reply).unwrap();
        tokio::join!(
            no_packet(&mesh.b_tun, "old and new L1 requests after policy sync"),
            no_packet(&mesh.a_tun, "revoked stateful return")
        );
        assert_eq!(ping_connection(a, b).await, connection);
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 0);
    })
    .await;
}

#[derive(Default)]
struct PendingWrite {
    pause_apply: AtomicBool,
    armed: AtomicBool,
    reached: Notify,
    release: Notify,
}

struct PausedProbe {
    stale_prefix: TunRoute,
    reached: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
    returned: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
struct TestInventory {
    pause: std::sync::Mutex<Option<PausedProbe>>,
    prefixes: std::sync::Mutex<Vec<TunRoute>>,
    overlay: Option<(String, IpAddr, u8)>,
    transient_failure: AtomicBool,
    failed_read: Notify,
}

/// Pause the next packet at the TUN write boundary after it has crossed QUIC
/// and passed the receiver's ACL. Other driver operations remain live.
struct WriteGatedTun {
    tun: InMemoryTun,
    pending: Arc<PendingWrite>,
    inventory: Arc<TestInventory>,
}

impl miocube_native::virtual_network::tun::TestTun for WriteGatedTun {
    fn simulated_host(&self) -> &InMemoryTun {
        &self.tun
    }
}

impl TunDriver for WriteGatedTun {
    fn identity(&self) -> TunIdentity {
        self.tun.identity()
    }

    fn read_packet(&self) -> BoxFuture<'_, io::Result<Vec<u8>>> {
        self.tun.read_packet()
    }

    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            if self.pending.armed.swap(false, Ordering::AcqRel) {
                self.pending.reached.notify_one();
                self.pending.release.notified().await;
            }
            self.tun.write_packet(packet).await
        })
    }

    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
        Box::pin(async move {
            if self.pending.pause_apply.swap(false, Ordering::AcqRel) {
                self.pending.reached.notify_one();
                self.pending.release.notified().await;
            }
            self.tun.apply_config(desired).await
        })
    }

    fn is_active(&self) -> bool {
        self.tun.is_active()
    }

    fn host_network_inventory(&self) -> Result<HostNetworkInventory, TunError> {
        if self.inventory.transient_failure.load(Ordering::Acquire) {
            self.inventory.failed_read.notify_one();
            return Err(TunError::InventoryTransient(
                io::ErrorKind::Interrupted.into(),
            ));
        }
        let mut inventory = self.tun.host_network_inventory()?;
        inventory
            .overlay_prefixes
            .extend(self.inventory.overlay.iter().cloned());
        inventory
            .physical_prefixes
            .extend(self.inventory.prefixes.lock().unwrap().iter().cloned());
        // Block only this completed read, never the simulated NIC or later reads.
        let pause = self.inventory.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            inventory.physical_prefixes.push(pause.stale_prefix);
            inventory.overlay_prefixes.push((
                "stale-overlay".into(),
                Ipv4Addr::new(100, 64, 0, 0).into(),
                10,
            ));
            let _ = pause.reached.send(());
            pause
                .release
                .recv_timeout(READY * 2)
                .map_err(io::Error::other)?;
            let _ = pause.returned.send(());
        }
        Ok(inventory)
    }

    fn subscribe_roaming(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.tun.subscribe_roaming()
    }

    fn close(&self) -> BoxFuture<'_, io::Result<()>> {
        self.tun.close()
    }
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn paused_inventory_does_not_block_status_packets_revocation_or_a_new_generation() {
    with_nodes(Admission::Member, async |a, b| {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let (tun, host) = InMemoryTun::new(TunConfig::default());
        let lan = lan_subnet(Ipv4Addr::new(198, 18, 0, 20));
        host.set_physical_subnets(vec![lan.clone()]).unwrap();
        let inventory = Arc::new(TestInventory::default());
        b.install_test_virtual_network_tun(
            Arc::new(WriteGatedTun {
                tun,
                pending: Default::default(),
                inventory: inventory.clone(),
            }),
            true,
        )
        .await;
        let mesh = Mesh::start_with_tuns(a, b, install_tun(a, false).await, host).await;
        let (client, provider) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        mesh.l1_allow().await;
        mesh.l3_allow().await;
        let (mut flow, mut socket) = TunTcp::connect(&mesh.a_tun, client.v4, &listener).await;
        flow.echo(&mut socket, b"before inventory").await;

        let (reached, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (returned, finished) = tokio::sync::oneshot::channel();
        *inventory.pause.lock().unwrap() = Some(PausedProbe {
            stale_prefix: host_route(provider.v4),
            reached,
            release: wait,
            returned,
        });
        mesh.b_tun.set_physical_subnets(vec![lan]).unwrap();
        within(READY, "paused roaming inventory", entered)
            .await
            .unwrap();

        let status = within(TEARDOWN, "cached status", b.virtual_network_status()).await;
        assert!(status.running && !status.local_conflict_unresolved);
        assert_eq!(status.overlay_probe_state, OverlayProbeState::Checked);
        let request = udp4(client.v4, provider.v4, L1_PORTS, b"live request");
        let reply = udp4(provider.v4, client.v4, L1_RETURN, b"live return");
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;
        deliver(&mesh.b_tun, &mesh.a_tun, &reply).await;
        flow.echo(&mut socket, b"during inventory").await;

        within(TEARDOWN, "revoke live LAN socket", async {
            b.set_subnet_acl(mesh.b_id, vec![]).await.unwrap();
            expect_lan_closed(&mut socket).await;
            assert_eq!(b.virtual_network_status().await.active_snat_flows, 0);
        })
        .await;
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;
        within(TEARDOWN, "revoke live L1 flow", async {
            b.set_virtual_ip_acl(mesh.b_id, vec![]).await.unwrap();
            assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 0);
        })
        .await;
        mesh.a_tun.inject_outbound(request).unwrap();
        no_packet(&mesh.b_tun, "revoked request during inventory").await;

        // Advance configuration without replacing the driver. This time only
        // IPv6 conflicts. The old read must neither remove IPv4 nor restore IPv6.
        *inventory.prefixes.lock().unwrap() =
            vec![TunRoute::V6(Ipv6Cidr::new(provider.v6, 128).unwrap())];
        b.set_virtual_network_service_mode(true);
        within(READY, "new generation applied before release", async {
            while mesh.b_tun.configured_addresses().ipv6.is_some()
                || !b.virtual_network_status().await.running
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        release.send(()).unwrap();
        within(TEARDOWN, "old probe returned", finished)
            .await
            .unwrap();
        let until = Instant::now() + QUIET;
        loop {
            let status = b.virtual_network_status().await;
            assert!(status.running);
            assert_eq!(status.overlay_probe_state, OverlayProbeState::Checked);
            assert!(
                !status
                    .pool_overlay_warnings
                    .iter()
                    .any(|w| w.contains("stale-overlay"))
            );
            assert_eq!(status.local_ipv4, Some(provider.v4.to_string()));
            assert_eq!(status.local_ipv6, None);
            assert_eq!(
                mesh.b_tun.configured_addresses(),
                TunAddressConfig {
                    ipv4: Some(provider.v4),
                    ipv6: None,
                }
            );
            if Instant::now() >= until {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn offer_and_original_interface_survive_local_edits_sync_and_restart() {
    with_owned_nodes(Admission::Member, async |owner, peer, dir| {
        let owner = owner.as_ref().unwrap();
        let advertise = async |client: &NativeClient| {
            client
                .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
                .await
        };
        let provider = peer.as_ref().unwrap();
        let host = install_tun(provider, true).await;
        assert!(
            provider
                .set_virtual_network_enabled(true)
                .await
                .unwrap()
                .running
        );
        provider.test_fail_next_local_policy_replace().await;
        let error = advertise(provider).await.unwrap_err();
        assert_eq!(error.to_string(), "policy replacement interrupted");
        assert!(
            provider
                .list_virtual_network_routes()
                .await
                .unwrap()
                .is_empty()
        );

        // The rejected edit must not pin the old source address.
        host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 21))])
            .unwrap();
        let id = advertise(provider).await.unwrap();
        owner.sync_services(provider.address()).await.unwrap();
        let routes = owner.list_virtual_network_routes().await.unwrap();
        assert_eq!(
            offer_in(&routes, id).1.approval,
            SubnetOfferApproval::Pending
        );
        assert!(!owner.virtual_network_status().await.enabled);

        // Keep the real platform TUN off while reopening the node.
        provider.set_virtual_network_enabled(false).await.unwrap();
        peer.take().unwrap().close().await.unwrap();
        *peer = Some(
            NativeClient::open(dir.join("peer"), LOOPBACK)
                .await
                .unwrap(),
        );
        let provider = peer.as_ref().unwrap();
        assert!(!provider.virtual_network_status().await.enabled);
        let routes = provider.list_virtual_network_routes().await.unwrap();
        assert_eq!(
            offer_in(&routes, id).1.approval,
            SubnetOfferApproval::Pending
        );

        let host = install_tun(provider, true).await;
        assert!(
            provider
                .set_virtual_network_enabled(true)
                .await
                .unwrap()
                .running
        );
        let error = advertise(provider).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("original interface or source IP")
        );
        host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 21))])
            .unwrap();
        assert_eq!(advertise(provider).await.unwrap(), id);
    })
    .await;
}

#[cfg(not(target_os = "android"))]
#[tokio::test]
async fn advertising_rechecks_the_physical_exit_after_the_last_inventory() {
    with_nodes(Admission::Member, async |provider, _| {
        let (tun, host) = InMemoryTun::new(TunConfig::default());
        host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 20))])
            .unwrap();
        let inventory = Arc::new(TestInventory::default());
        provider
            .install_test_virtual_network_tun(
                Arc::new(WriteGatedTun {
                    tun,
                    pending: Default::default(),
                    inventory: inventory.clone(),
                }),
                true,
            )
            .await;
        let status = provider.set_virtual_network_enabled(true).await.unwrap();
        assert_eq!(status.local_physical_subnets, [LAN_PREFIX]);

        // A failed consumer inventory must not be used as evidence about
        // the provider's interfaces. Publication probes the LAN afresh.
        inventory.transient_failure.store(true, Ordering::Release);
        host.set_physical_subnets(Vec::new()).unwrap();
        within(
            READY,
            "failed consumer inventory",
            inventory.failed_read.notified(),
        )
        .await;
        let error = provider
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the requested subnet is not covered by an advertisable local physical LAN"
        );
        let routes = provider.list_virtual_network_routes().await.unwrap();
        assert!(routes.is_empty());
    })
    .await;
}

async fn install_write_gated_tun(
    client: &NativeClient,
) -> (InMemoryTunController, Arc<PendingWrite>) {
    let (tun, host) = InMemoryTun::new(TunConfig::default());
    let pending = Arc::new(PendingWrite::default());
    client
        .install_test_virtual_network_tun(
            Arc::new(WriteGatedTun {
                tun,
                pending: pending.clone(),
                inventory: Default::default(),
            }),
            false,
        )
        .await;
    (host, pending)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l1_revocation_fences_tcp_already_queued_at_both_tun_writes() {
    with_nodes(Admission::Member, async |a, b| {
        let ((a_tun, a_pending), (b_tun, b_pending)) =
            tokio::join!(install_write_gated_tun(a), install_write_gated_tun(b));
        let mesh = Mesh::start_with_tuns(a, b, a_tun, b_tun).await;
        let (a_vip, b_vip) = mesh.ready(DEFAULT_POOL).await;
        a.update_virtual_ip_rule(
            None,
            mesh.b_id,
            selector(Some(VirtualNetworkProto::Udp)),
            Some(VirtualNetworkRuleEffect::Allow),
        )
        .await
        .unwrap();
        b.sync_services(a.address()).await.unwrap();
        mesh.l1_allow().await;
        let connection = ping_connection(a, b).await;

        let from = SocketAddrV4::new(a_vip.v4, L1_PORTS.0);
        let to = SocketAddrV4::new(b_vip.v4, L1_PORTS.1);
        deliver(
            &mesh.a_tun,
            &mesh.b_tun,
            &tcp4(from, to, 100, 0, TCP_SYN, &[]),
        )
        .await;
        deliver(
            &mesh.b_tun,
            &mesh.a_tun,
            &tcp4(to, from, 200, 101, TCP_SYN | TCP_ACK, &[]),
        )
        .await;
        deliver(
            &mesh.a_tun,
            &mesh.b_tun,
            &tcp4(from, to, 101, 201, TCP_ACK, &[]),
        )
        .await;

        // B initiates a separate UDP flow under A's grant. After B revokes
        // its grant, only this flow can authorize the A-to-B UDP reply.
        let sibling = udp4(b_vip.v4, a_vip.v4, L1_RETURN, b"sibling request");
        let sibling_reply = udp4(a_vip.v4, b_vip.v4, L1_PORTS, b"sibling reply");
        deliver(&mesh.b_tun, &mesh.a_tun, &sibling).await;
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 2);
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 2);

        a_pending.armed.store(true, Ordering::Release);
        b_pending.armed.store(true, Ordering::Release);
        let request = tcp4(from, to, 101, 201, TCP_PSH | TCP_ACK, b"queued request");
        let reply = tcp4(to, from, 201, 115, TCP_PSH | TCP_ACK, b"queued reply");
        mesh.a_tun.inject_outbound(request.clone()).unwrap();
        within(
            PACKET,
            "authorized TCP continuation at the provider",
            b_pending.reached.notified(),
        )
        .await;
        mesh.b_tun.inject_outbound(reply.clone()).unwrap();
        within(
            PACKET,
            "authorized TCP continuation at the consumer",
            a_pending.reached.notified(),
        )
        .await;

        let acl = within(
            TEARDOWN,
            "provider's L1 revoke",
            b.update_virtual_ip_rule(None, mesh.a_id, selector(None), None),
        )
        .await
        .unwrap();
        assert!(acl.virtual_ip_rules.is_empty());
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 1);
        b_pending.release.notify_one();

        // The consumer fence starts when it merges the provider's signed edit.
        mesh.sync_provider_policy().await;
        assert!(
            a.get_virtual_network_acl(Some(mesh.b_id))
                .await
                .unwrap()
                .virtual_ip_rules
                .is_empty()
        );
        a_pending.release.notify_one();
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 1);
        tokio::join!(
            no_packet(&mesh.b_tun, "provider's queued TCP continuation"),
            no_packet(&mesh.a_tun, "consumer's queued TCP continuation"),
        );

        // The writers are live again, but the revoked flow cannot resume.
        mesh.a_tun.inject_outbound(request).unwrap();
        mesh.b_tun.inject_outbound(reply).unwrap();
        tokio::join!(
            no_packet(&mesh.b_tun, "provider's post-revocation TCP continuation"),
            no_packet(&mesh.a_tun, "consumer's post-revocation TCP continuation"),
        );
        deliver(&mesh.a_tun, &mesh.b_tun, &sibling_reply).await;
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 1);
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 1);
        assert_eq!(ping_connection(a, b).await, connection);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reaccepting_an_offer_does_not_deliver_a_reply_from_its_previous_generation() {
    with_nodes(Admission::Member, async |a, b| {
        let (a_tun, pending) = install_write_gated_tun(a).await;
        let mesh = Mesh::start_with_tuns(a, b, a_tun, install_tun(b, true).await).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        mesh.l3_allow().await;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let connection = ping_connection(a, b).await;
        let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let port = lan.local_addr().unwrap().port();
        let ports = (24_053, port);
        let old = b"old generation";
        pending.armed.store(true, Ordering::Release);
        mesh.a_tun
            .inject_outbound(udp4(vip.v4, LAN, ports, old))
            .unwrap();
        let mut buf = [0; 128];
        let (n, source) = within(
            PACKET,
            "previous generation request at LAN",
            lan.recv_from(&mut buf),
        )
        .await
        .unwrap();
        assert_eq!(&buf[..n], old);
        assert_eq!(lan.send_to(old, source).await.unwrap(), old.len());
        within(
            PACKET,
            "previously authorized LAN return at TUN write",
            pending.reached.notified(),
        )
        .await;

        let removed = a
            .unaccept_virtual_network_route_view(ROUTE.into())
            .await
            .unwrap();
        assert!(!removed.local_accepted && !removed.installed);
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        pending.release.notify_one();
        no_packet(&mesh.a_tun, "previous generation reply after reaccept").await;
        let new = b"new generation";
        let reply = udp_echo(
            &lan,
            &mesh.a_tun,
            udp4(vip.v4, LAN, (24_054, port), new),
            new,
        )
        .await;
        check_udp(
            check_ipv4_reply(&reply, LAN, vip.v4, UDP),
            port,
            24_054,
            new,
        );
        assert_eq!(ping_connection(a, b).await, connection);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_tun_without_physical_precedence_blocks_bare_ipv4_but_routes_via6() {
    with_nodes(Admission::Member, async |a, b| {
        let socket = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let (tun, a_tun) = InMemoryTun::new(TunConfig {
            service_mode: true,
            ..TunConfig::default()
        });
        tun.set_guarantees_physical_precedence(false);
        a.install_test_virtual_network_tun(Arc::new(tun), false)
            .await;
        let b_tun = install_tun(b, true).await;
        let mesh = Mesh::start_with_tuns(a, b, a_tun, b_tun).await;
        let (vip, _) = mesh.ready(DEFAULT_POOL).await;
        let approved = mesh.approve_lan().await;
        mesh.l3_allow().await;
        let status = a.virtual_network_status().await;
        assert!(!status.guarantees_physical_precedence);
        assert!(status.local_physical_subnets.is_empty());

        let bare = a
            .accept_virtual_network_route(ROUTE.into(), SubnetAcceptMode::BareIpv4, None)
            .await
            .unwrap();
        assert!(bare.local_accepted && !bare.installed);
        assert_eq!(
            bare.blocked_reason,
            Some(SubnetRouteBlockReason::PhysicalPrecedenceUnavailable)
        );
        assert!(!mesh.a_tun.installed_routes().contains(&lan_route()));
        mesh.a_tun
            .inject_outbound(udp4(vip.v4, LAN, (24_010, port), b"blocked bare IPv4"))
            .unwrap();
        no_lan_udp(
            &socket,
            &mesh.a_tun,
            "bare route without physical precedence",
        )
        .await;

        mesh.accept_lan(SubnetAcceptMode::Via6).await;
        let pool = VirtualNetworkPool {
            ipv4: status.pool.ipv4_cidr.parse().unwrap(),
            ipv6_ula: status.pool.ipv6_ula_cidr.parse().unwrap(),
        };
        let mapped = encode_via6(&pool, approved.site_id, LAN);
        assert!(!mesh.a_tun.installed_routes().contains(&lan_route()));
        let message = b"via6 on a Windows-like TUN";
        let reply = udp_echo(
            &socket,
            &mesh.a_tun,
            udp_packet(vip.v6.into(), mapped.into(), (24_010, port), message),
            message,
        )
        .await;
        let parsed = parse_unicast_l3_packet(&reply).unwrap();
        assert_eq!(
            (parsed.version, parsed.src, parsed.dst, parsed.proto),
            (
                IpVersion::V6,
                IpAddr::V6(mapped),
                IpAddr::V6(vip.v6),
                VnProto::Udp
            )
        );
        let segment = &reply[parsed.header_len..];
        check_udp(segment, port, 24_010, message);
        assert_eq!(transport_checksum_v6(mapped, vip.v6, UDP, segment), 0);
    })
    .await;
}

fn is_tcp_close(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}

async fn call(
    server: &LocalApiServer,
    tier: LocalApiAccessTier,
    requests: Vec<LocalApiRequest>,
) -> Vec<LocalApiResponse> {
    let (mut client, daemon) = tokio::io::duplex(16 * 1024);
    let serve = Box::pin(server.serve_stream(
        daemon,
        |_| {
            Ok(LocalApiConnectionContext {
                tier,
                caller_id: "virtual-network-test".into(),
                transport_label: "duplex".into(),
            })
        },
        Default::default(),
    ));
    let (replies, served) = tokio::join!(
        async move {
            let mut replies = Vec::new();
            for request in requests {
                replies.push(connect_and_call(&mut client, request).await.unwrap());
            }
            replies
        },
        serve,
    );
    served.unwrap();
    replies
}

#[tokio::test]
async fn local_api_dispatch_scopes_vn_commands_and_status_flags_by_tier() {
    use LocalApiAccessTier::{Admin, Operator, ReadOnly};
    use LocalApiRequest as Request;
    use LocalApiResponse as Reply;

    within(CASE, "LocalAPI virtual-network privilege boundary", async {
        let dir = tempfile::tempdir().unwrap();
        let node_dir = dir.path().join("node");
        let client = NativeClient::create_with_resources(
            &node_dir,
            LOOPBACK,
            crate::common::local_direct_resource_config(),
        )
        .await
        .unwrap();
        client
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        client.acknowledge_recovery_saved().await.unwrap();
        let host = install_tun(&client, false).await;
        let peer = key_id(p2panda_core::SigningKey::generate().verifying_key());
        let local = key_id(client.status().await.node.node_id);
        let client = Arc::new(client);
        let server = LocalApiServer::new_with_client(
            client.clone(),
            dir.path().to_owned(),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        );

        let enable = Request::SetVirtualNetworkEnabled { enabled: true };
        let pool = Request::SetVirtualNetworkPool {
            ipv4_cidr: DEFAULT_POOL.into(),
            ula_prefix: Some("fd12:3456:789a::/48".into()),
        };
        let approve = Request::ApproveSubnetRoute {
            offer_id: DigestId::from_bytes([7; 32]),
            approve_as_backup_for: None,
            priority: None,
        };
        let virtual_rule = |provider| Request::SetVirtualIpRule {
            provider,
            peer,
            selector: selector(None),
            effect: Some(VirtualNetworkRuleEffect::Allow),
        };
        let remote_subnet_rule = Request::SetSubnetRule {
            provider: Some(peer),
            route_id: ROUTE.into(),
            peer: local,
            sub_prefix: None,
            selector: selector(None),
            effect: Some(VirtualNetworkRuleEffect::Allow),
        };
        let reads = call(
            &server,
            ReadOnly,
            vec![
                Request::VirtualNetworkStatus,
                enable.clone(),
                Request::ClaimVirtualIp {
                    ipv4_salt: Some(5),
                    ipv6_salt: None,
                },
                virtual_rule(None),
                approve.clone(),
                pool.clone(),
            ],
        )
        .await;
        let Reply::VirtualNetworkStatus { status } = &reads[0] else {
            panic!("ReadOnly status failed: {:?}", reads[0]);
        };
        assert!(
            !status.enabled
                && !status.can_manage_local
                && !status.can_manage_pool
                && !status.can_approve_routes
                && !status.can_edit_remote_acl
        );
        for reply in &reads[1..] {
            assert!(
                matches!(
                    reply,
                    Reply::Error {
                        code: LocalApiErrorCode::PermissionDenied,
                        ..
                    }
                ),
                "{reply:?}"
            );
        }

        client.test_fail_next_local_policy_replace().await;
        let rejected = call(
            &server,
            Operator,
            vec![enable.clone(), Request::VirtualNetworkStatus],
        )
        .await;
        assert!(matches!(
            &rejected[0],
            Reply::Error { code: LocalApiErrorCode::Internal, message }
                if !message.contains("policy replacement interrupted")
        ));
        assert!(matches!(
            &rejected[1],
            Reply::VirtualNetworkStatus { status } if !status.enabled && !status.running
        ));
        drop(client);

        let ops = call(
            &server,
            Operator,
            vec![
                enable,
                pool,
                approve,
                virtual_rule(Some(peer)),
                remote_subnet_rule,
            ],
        )
        .await;
        let Reply::VirtualNetworkStatus { status } = &ops[0] else {
            panic!("Operator could not enable virtual networking: {:?}", ops[0]);
        };
        assert!(status.enabled && status.can_manage_local);
        assert!(
            !status.can_manage_pool && !status.can_approve_routes && !status.can_edit_remote_acl
        );
        for reply in &ops[1..] {
            assert!(
                matches!(
                    reply,
                    Reply::Error {
                        code: LocalApiErrorCode::PermissionDenied,
                        ..
                    }
                ),
                "{reply:?}"
            );
        }
        assert!(host.is_open());

        let claim = call(
            &server,
            Operator,
            vec![Request::ClaimVirtualIp {
                ipv4_salt: Some(5),
                ipv6_salt: None,
            }],
        )
        .await;
        let Reply::VirtualNetworkStatus { status } = &claim[0] else {
            panic!("Operator could not claim a virtual IP: {:?}", claim[0]);
        };
        assert!(status.can_manage_local && status.local_ipv4.is_some());
        assert!(
            !status.can_manage_pool && !status.can_approve_routes && !status.can_edit_remote_acl
        );

        let admin = call(&server, Admin, vec![Request::VirtualNetworkStatus]).await;
        let Reply::VirtualNetworkStatus { status } = &admin[0] else {
            panic!("Admin status failed: {:?}", admin[0]);
        };
        assert!(
            status.can_manage_local
                && status.can_manage_pool
                && status.can_approve_routes
                && status.can_edit_remote_acl
        );
        server.shutdown().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_change_root_only_and_clears_old_state() {
    const OLD: &str = "100.64.0.0/16";
    const NEW: &str = "100.80.0.0/16";

    with_nodes(Admission::Member, async |a, b| {
        let mesh = Mesh::start(a, b, false).await;
        // Start with a disjoint range so no randomly derived address can be
        // valid in both pools and make a stale-address probe ambiguous.
        a.set_virtual_network_pool(OLD.into(), None).await.unwrap();
        b.sync_services(a.address()).await.unwrap();
        let (old_a, old_b) = mesh.ready(OLD).await;
        assert_eq!(old_a.v4.octets()[..2], [100, 64]);
        assert_eq!(old_b.v4.octets()[..2], [100, 64]);

        assert!(!b.virtual_network_status().await.can_edit_pool);
        let rejected = b
            .set_virtual_network_pool(NEW.into(), None)
            .await
            .expect_err("non-root changed pool");
        assert_eq!(
            rejected.to_string(),
            "this operation requires network manage permission"
        );
        let old_pool = a.virtual_network_status().await.pool;
        assert_eq!(old_pool.ipv4_cidr, OLD);
        assert_eq!(b.virtual_network_status().await.pool.ipv4_cidr, OLD);
        assert_eq!(mesh.a_tun.configured_addresses().ipv4, Some(old_a.v4));
        assert_eq!(mesh.b_tun.configured_addresses().ipv4, Some(old_b.v4));

        mesh.l1_allow().await;
        let old_request = udp4(old_a.v4, old_b.v4, L1_PORTS, b"old generation");
        let old_return = udp4(old_b.v4, old_a.v4, L1_RETURN, b"old return");
        deliver(&mesh.a_tun, &mesh.b_tun, &old_request).await;
        deliver(&mesh.b_tun, &mesh.a_tun, &old_return).await;
        assert!(a.virtual_network_status().await.active_conntrack_flows > 0);
        assert!(b.virtual_network_status().await.active_conntrack_flows > 0);

        let changed = a.set_virtual_network_pool(NEW.into(), None).await.unwrap();
        assert_eq!(changed.pool.ipv4_cidr, NEW);
        assert_eq!(changed.pool.ipv6_ula_cidr, old_pool.ipv6_ula_cidr);
        assert!(changed.pool.is_custom);
        b.sync_services(a.address()).await.unwrap();
        let (new_a, new_b) = mesh.ready(NEW).await;
        let new_pool: Ipv4Cidr = NEW.parse().unwrap();
        assert!(new_pool.contains_unicast_host(new_a.v4));
        assert!(new_pool.contains_unicast_host(new_b.v4));
        assert!(
            !mesh
                .a_tun
                .installed_routes()
                .contains(&host_route(old_b.v4))
        );
        assert!(
            !mesh
                .b_tun
                .installed_routes()
                .contains(&host_route(old_a.v4))
        );
        assert_eq!(a.virtual_network_status().await.active_conntrack_flows, 0);
        assert_eq!(b.virtual_network_status().await.active_conntrack_flows, 0);

        mesh.a_tun.inject_outbound(old_request).unwrap();
        mesh.a_tun
            .inject_outbound(udp4(old_a.v4, new_b.v4, L1_PORTS, b"old source"))
            .unwrap();
        mesh.a_tun
            .inject_outbound(udp4(new_a.v4, old_b.v4, L1_PORTS, b"old destination"))
            .unwrap();
        mesh.b_tun.inject_outbound(old_return).unwrap();
        tokio::join!(
            no_packet(&mesh.b_tun, "old pool source or destination"),
            no_packet(&mesh.a_tun, "old pool stateful return")
        );

        deliver(
            &mesh.a_tun,
            &mesh.b_tun,
            &udp4(new_a.v4, new_b.v4, L1_PORTS, b"new generation"),
        )
        .await;
        deliver(
            &mesh.b_tun,
            &mesh.a_tun,
            &udp4(new_b.v4, new_a.v4, L1_RETURN, b"new return"),
        )
        .await;
    })
    .await;
}

fn l3_rule(provider: VerifyingKey, peer: VerifyingKey, route_id: &str) -> SubnetRuleDto {
    SubnetRuleDto {
        provider: key_id(provider),
        peer: key_id(peer),
        route_id: route_id.into(),
        sub_prefix: None,
        selector: selector(Some(VirtualNetworkProto::Udp)),
        effect: VirtualNetworkRuleEffect::Allow,
    }
}

#[tokio::test]
async fn cross_provider_acl_checks_manage_before_target_lookup() {
    with_nodes(Admission::Member, async |owner, member| {
        let host = install_tun(owner, true).await;
        owner.set_virtual_network_enabled(true).await.unwrap();
        let owner_id = owner.status().await.node.node_id;
        let member_id = member.status().await.node.node_id;
        let offer = owner
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
            .await
            .unwrap();
        owner
            .approve_virtual_network_offer(*offer.as_bytes(), None, None)
            .await
            .unwrap();
        member.sync_services(owner.address()).await.unwrap();
        assert!(
            member
                .list_virtual_network_routes()
                .await
                .unwrap()
                .iter()
                .any(|r| r.route_id == ROUTE && r.primary_provider == Some(key_id(owner_id)))
        );
        for target in ["missing-site", ROUTE] {
            let rule = l3_rule(owner_id, member_id, target);
            let error = member
                .set_subnet_acl(owner_id, vec![rule])
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "this operation requires network manage permission"
            );
        }
        let absent = owner
            .set_subnet_acl(owner_id, vec![l3_rule(owner_id, member_id, "missing-site")])
            .await
            .unwrap_err();
        assert_eq!(
            absent.to_string(),
            "provider has no approved offer for this route"
        );
        let missing = p2panda_core::SigningKey::generate().verifying_key();
        for peer in [missing, member_id] {
            let rule = VirtualIpRuleDto {
                provider: key_id(owner_id),
                peer: key_id(peer),
                selector: selector(None),
                effect: VirtualNetworkRuleEffect::Allow,
            };
            let error = member
                .set_virtual_ip_acl(owner_id, vec![rule])
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "this operation requires network manage permission"
            );
        }
        let rule = l3_rule(owner_id, member_id, ROUTE);
        owner
            .set_subnet_acl(owner_id, vec![rule.clone()])
            .await
            .unwrap();
        member.sync_services(owner.address()).await.unwrap();
        assert_eq!(
            member
                .get_virtual_network_acl(Some(owner_id))
                .await
                .unwrap()
                .subnet_rules,
            [rule]
        );
        assert!(host.is_open());
    })
    .await;
}

fn offer_in(
    routes: &[SubnetRouteViewDto],
    id: DigestId,
) -> (
    &SubnetRouteViewDto,
    &miocube_types::virtual_network::SubnetOfferDto,
) {
    routes
        .iter()
        .find_map(|r| r.offers.iter().find(|o| o.offer_id == id).map(|o| (r, o)))
        .expect("offer missing from projection")
}

#[tokio::test]
async fn attaching_a_second_provider_requires_matching_offer_and_approval() {
    with_nodes(Admission::Member, async |a, b| {
        let a_tun = install_tun(a, true).await;
        let b_tun = install_tun(b, true).await;
        let mesh = Mesh::start_with_tuns(a, b, a_tun, b_tun).await;
        mesh.ready(DEFAULT_POOL).await;
        let primary = mesh.approve_lan().await;
        let ordinary = a
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, None, None)
            .await
            .unwrap();
        let approve =
            |id: DigestId, backup| a.approve_virtual_network_offer(*id.as_bytes(), backup, None);
        approve(ordinary, Some(ROUTE.into()))
            .await
            .expect_err("an ordinary offer cannot be attached as a backup");
        let (ordinary_id, _) = approve(ordinary, None).await.unwrap();
        assert_ne!(ordinary_id, ROUTE);
        let back = a
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, None, Some(ROUTE.into()))
            .await
            .unwrap();
        approve(back, None)
            .await
            .expect_err("backup needs explicit confirmation");
        let routes = a.list_virtual_network_routes().await.unwrap();
        let (_, pending) = offer_in(&routes, back);
        assert_eq!(pending.backup_for_route_id.as_deref(), Some(ROUTE));
        assert_eq!(pending.approval, SubnetOfferApproval::Pending);
        let (id, site) = approve(back, Some(ROUTE.into())).await.unwrap();
        assert_eq!((id.as_str(), site), (ROUTE, primary.site_id));
        b.sync_services(a.address()).await.unwrap();
        let routes = b.list_virtual_network_routes().await.unwrap();
        let (route, backup) = offer_in(&routes, back);
        assert_eq!(route.route_id, ROUTE);
        assert_eq!(route.primary_provider, Some(key_id(mesh.b_id)));
        assert_eq!(route.offers.len(), 2);
        assert_eq!(backup.approval, SubnetOfferApproval::Approved);
        assert_eq!(backup.provider, key_id(mesh.a_id));
        assert_eq!(offer_in(&routes, ordinary).0.route_id, ordinary_id);

        // B publishes the primary locally. Its own offer must not keep
        // a consumer /96 alive when A's backup loses approval.
        let site = TunRoute::V6(route.via6_prefix.parse().unwrap());
        let enabled = b
            .accept_virtual_network_route(ROUTE.into(), SubnetAcceptMode::Via6, None)
            .await
            .unwrap();
        assert!(enabled.installed && mesh.b_tun.installed_routes().contains(&site));
        a.revoke_virtual_network_offer(*back.as_bytes())
            .await
            .unwrap();
        b.sync_services(a.address()).await.unwrap();
        within(READY, "local-only route removed", async {
            while mesh.b_tun.installed_routes().contains(&site) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let routes = b.list_virtual_network_routes().await.unwrap();
        let alone = offer_in(&routes, primary.offers[0].offer_id).0;
        assert!(alone.local_accepted && !alone.installed);
        assert_eq!(alone.primary_provider, Some(key_id(mesh.b_id)));
        assert_eq!(alone.active_provider, None);
        approve(back, Some(ROUTE.into())).await.unwrap();
        b.sync_services(a.address()).await.unwrap();
        within(READY, "approved backup restores consumer route", async {
            while !mesh.b_tun.installed_routes().contains(&site) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let routes = b.list_virtual_network_routes().await.unwrap();
        assert!(offer_in(&routes, back).0.installed);
    })
    .await;
}

// Claim the actual SNAT source port: dropping a lookup entry alone is not
// sufficient if a socket worker can still receive LAN traffic.
async fn expect_udp_released(source: std::net::SocketAddr) {
    within(TEARDOWN, "release of the pinned UDP socket", async {
        loop {
            match UdpSocket::bind(source).await {
                Ok(_) => return,
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("cannot check LAN socket release: {error}"),
            }
        }
    })
    .await;
}

#[tokio::test]
async fn revoking_one_offer_preserves_the_other_live_socket_l1_and_ping() {
    with_nodes(Admission::Member, async |a, b| {
        let (consumer, pending) = install_write_gated_tun(a).await;
        let mesh = Mesh::start_with_tuns(a, b, consumer, install_tun(b, true).await).await;
        let (vip, provider_vip) = mesh.ready(DEFAULT_POOL).await;
        mesh.l1_allow().await;
        let connection = ping_connection(a, b).await;
        let offers = [("west", "198.18.0.0/25"), ("east", "198.18.0.128/25")];
        let mut ids = Vec::new();
        for (name, prefix) in offers {
            ids.push(
                b.advertise_virtual_network_offer(prefix.into(), None, Some(name.into()), None)
                    .await
                    .unwrap(),
            );
        }
        mesh.sync_provider_policy().await;
        for id in &ids {
            a.approve_virtual_network_offer(*id.as_bytes(), None, None)
                .await
                .unwrap();
        }
        b.sync_services(a.address()).await.unwrap();
        b.set_subnet_acl(
            mesh.b_id,
            offers
                .iter()
                .map(|(name, _)| l3_rule(mesh.b_id, mesh.a_id, name))
                .collect(),
        )
        .await
        .unwrap();
        mesh.sync_provider_policy().await;
        let west_view = a
            .accept_virtual_network_route("west".into(), SubnetAcceptMode::BareIpv4, None)
            .await
            .unwrap();
        mesh.await_provider(west_view).await;

        let lan = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let port = lan.local_addr().unwrap().port();
        let west = udp4(vip.v4, LAN, (24_060, port), b"west");
        let reply = udp_echo(&lan, &mesh.a_tun, west.clone(), b"west").await;
        check_udp(
            check_ipv4_reply(&reply, LAN, vip.v4, UDP),
            port,
            24_060,
            b"west",
        );
        // Hold the additive OS apply. The original L3 tuple and an L1
        // request must both cross the same interface before it completes.
        pending.pause_apply.store(true, Ordering::Release);
        let add = a.accept_virtual_network_route("east".into(), SubnetAcceptMode::BareIpv4, None);
        let during_apply = async {
            within(PACKET, "east apply started", pending.reached.notified()).await;
            let l1 = udp4(vip.v4, provider_vip.v4, L1_PORTS, b"apply");
            deliver(&mesh.a_tun, &mesh.b_tun, &l1).await;
            let reply = udp_echo(&lan, &mesh.a_tun, west.clone(), b"west").await;
            check_udp(
                check_ipv4_reply(&reply, LAN, vip.v4, UDP),
                port,
                24_060,
                b"west",
            );
            pending.release.notify_one();
        };
        let (east_view, ()) = tokio::join!(add, during_apply);
        mesh.await_provider(east_view.unwrap()).await;

        let east = Ipv4Addr::new(198, 18, 0, 130);
        mesh.a_tun
            .inject_outbound(udp4(vip.v4, east, (24_061, port), b"east"))
            .unwrap();
        let mut buf = [0; 128];
        let (n, east_socket) = within(PACKET, "east LAN socket", lan.recv_from(&mut buf))
            .await
            .unwrap();
        assert_eq!(&buf[..n], b"east");
        let request = udp4(vip.v4, provider_vip.v4, L1_PORTS, b"L1 request");
        deliver(&mesh.a_tun, &mesh.b_tun, &request).await;

        // Stop the revoked return at the consumer's actual TUN write. East
        // must continue even if the driver never wakes this particular write.
        pending.armed.store(true, Ordering::Release);
        mesh.a_tun.inject_outbound(west.clone()).unwrap();
        let (n, west_socket) = within(PACKET, "west LAN socket", lan.recv_from(&mut buf))
            .await
            .unwrap();
        assert_eq!(&buf[..n], b"west");
        lan.send_to(b"revoked return", west_socket).await.unwrap();
        within(
            PACKET,
            "west reply blocked at TUN",
            pending.reached.notified(),
        )
        .await;
        a.revoke_virtual_network_offer(*ids[0].as_bytes())
            .await
            .unwrap();
        b.sync_services(a.address()).await.unwrap();
        expect_udp_released(west_socket).await;
        // No new outbound packet opens a replacement: the reply has to use
        // the original east socket and the consumer's original return grant.
        lan.send_to(b"still east", east_socket).await.unwrap();
        let reply = receive(&mesh.a_tun).await;
        check_udp(
            check_ipv4_reply(&reply, east, vip.v4, UDP),
            port,
            24_061,
            b"still east",
        );
        deliver(
            &mesh.b_tun,
            &mesh.a_tun,
            &udp4(provider_vip.v4, vip.v4, L1_RETURN, b"L1 return"),
        )
        .await;
        mesh.a_tun.inject_outbound(west).unwrap();
        no_lan_udp(&lan, &mesh.a_tun, "revoked west offer").await;
        assert_eq!(ping_connection(a, b).await, connection);

        // Losing membership, unlike losing west, must close the remaining
        // socket and both directions of the provider's virtual-IP session.
        let leave = b
            .propose_device_operation(miocube_types::device::DeviceAction::Leave, mesh.b_id)
            .await
            .unwrap();
        let id = serde_json::from_value(leave["operation"]["id"].clone()).unwrap();
        b.execute_device_operation(id).await.unwrap();
        let after = b.virtual_network_status().await;
        assert!(!after.running);
        expect_udp_released(east_socket).await;
        within(TEARDOWN, "provider TUN closure", async {
            while !mesh.b_tun.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn dormant_acceptance_survives_reopen_and_can_be_cancelled_before_reapproval() {
    with_owned_nodes(Admission::Member, async |owner, peer, dir| {
        let a = owner.as_ref().unwrap();
        let b = peer.as_ref().unwrap();
        let mesh = Mesh::start(a, b, true).await;
        mesh.ready(DEFAULT_POOL).await;
        let route = mesh.approve_lan().await;
        let offer = *route.offers[0].offer_id.as_bytes();
        let site = TunRoute::V6(route.via6_prefix.parse().unwrap());
        mesh.accept_lan(SubnetAcceptMode::Via6).await;
        a.revoke_virtual_network_offer(offer).await.unwrap();
        within(READY, "dormant route removed", async {
            while mesh.a_tun.installed_routes().contains(&site) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        a.set_virtual_network_enabled(false).await.unwrap();
        owner.take().unwrap().close().await.unwrap();
        *owner = Some(
            NativeClient::open(dir.join("owner"), LOOPBACK)
                .await
                .unwrap(),
        );
        let a = owner.as_ref().unwrap();
        let tun = install_tun(a, false).await;
        a.set_virtual_network_enabled(true).await.unwrap();
        let routes = a.list_virtual_network_routes().await.unwrap();
        let dormant = offer_in(&routes, route.offers[0].offer_id).0;
        assert_eq!(dormant.route_id, ROUTE);
        assert_eq!(dormant.accept_mode, Some(SubnetAcceptMode::Via6));
        assert!(!dormant.local_accepted && !dormant.installed);
        let receipt = a
            .unaccept_virtual_network_route_view(ROUTE.into())
            .await
            .unwrap();
        assert_eq!(receipt.accept_mode, None);
        a.approve_virtual_network_offer(offer, None, None)
            .await
            .unwrap();
        let routes = a.list_virtual_network_routes().await.unwrap();
        let restored = offer_in(&routes, route.offers[0].offer_id).0;
        assert_eq!(restored.accept_mode, None);
        assert!(!restored.local_accepted && !restored.installed);
        assert!(!tun.installed_routes().contains(&site));
    })
    .await;
}

#[tokio::test]
async fn digest_and_route_name_are_ambiguous_for_both_withdrawal_entry_points() {
    with_owned_nodes(Admission::Member, async |owner, _, dir| {
        let a = Arc::new(owner.take().unwrap());
        let _tun = install_tun(&a, true).await;
        a.set_virtual_network_enabled(true).await.unwrap();
        let first = a
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
            .await
            .unwrap();
        let name = first.to_string();
        let second = a
            .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(name.clone()), None)
            .await
            .unwrap();
        assert_ne!(first, second);
        let server = LocalApiServer::new_with_client(
            a.clone(),
            dir.join("owner"),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        );
        let replies = call(
            &server,
            LocalApiAccessTier::Admin,
            vec![LocalApiRequest::WithdrawSubnetRouteBy {
                offer: miocube_types::host_ipc::LocalApiOfferSelector::Bare(name.clone()),
                provider: None,
            }],
        )
        .await;
        assert!(
            matches!(
                replies.as_slice(),
                [LocalApiResponse::Error {
                    code: LocalApiErrorCode::AmbiguousPeer,
                    ..
                }]
            ),
            "{replies:?}"
        );
        let err = a
            .withdraw_virtual_network_route(name.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("multiple subnet offers"), "{err}");
        let routes = a.list_virtual_network_routes().await.unwrap();
        for id in [first, second] {
            assert_eq!(
                offer_in(&routes, id).1.approval,
                SubnetOfferApproval::Pending
            );
        }
        let routes = a
            .withdraw_virtual_network_offer(*first.as_bytes())
            .await
            .unwrap();
        assert_eq!(
            offer_in(&routes, first).1.approval,
            SubnetOfferApproval::Withdrawn
        );
        assert_eq!(
            offer_in(&routes, second).1.approval,
            SubnetOfferApproval::Pending
        );
        let routes = a.withdraw_virtual_network_route(name).await.unwrap();
        assert_eq!(
            offer_in(&routes, second).1.approval,
            SubnetOfferApproval::Withdrawn
        );
        drop(a);
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn a_reused_route_name_does_not_inherit_the_old_prefix_grant() {
    with_nodes(Admission::Member, async |a, b| {
        let mesh = Mesh::start(a, b, true).await;
        let (local, _) = mesh.ready(DEFAULT_POOL).await;
        let old = mesh.approve_lan().await.offers[0].offer_id;
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        let rule = l3_rule(mesh.b_id, mesh.a_id, ROUTE);
        b.set_subnet_acl(mesh.b_id, vec![rule.clone()])
            .await
            .unwrap();
        mesh.sync_lan_acl().await;
        let socket = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let packet = |source, msg: &[u8]| udp4(local.v4, LAN, (source, port), msg);
        udp_echo(
            &socket,
            &mesh.a_tun,
            packet(24_051, b"old grant"),
            b"old grant",
        )
        .await;
        a.revoke_virtual_network_offer(*old.as_bytes())
            .await
            .unwrap();
        b.sync_services(a.address()).await.unwrap();
        b.withdraw_virtual_network_offer(*old.as_bytes())
            .await
            .unwrap();
        let new = b
            .advertise_virtual_network_offer("198.18.0.0/25".into(), None, Some(ROUTE.into()), None)
            .await
            .unwrap();
        mesh.sync_provider_policy().await;
        let (id, _) = a
            .approve_virtual_network_offer(*new.as_bytes(), None, None)
            .await
            .unwrap();
        assert_eq!(id, ROUTE);
        b.sync_services(a.address()).await.unwrap();
        let routes = a.list_virtual_network_routes().await.unwrap();
        let replaced = offer_in(&routes, new).0;
        assert!(!replaced.local_accepted && !replaced.installed);
        assert_eq!(replaced.accept_mode, Some(SubnetAcceptMode::BareIpv4));
        mesh.accept_lan(SubnetAcceptMode::BareIpv4).await;
        assert!(
            b.get_virtual_network_acl(None)
                .await
                .unwrap()
                .subnet_rules
                .is_empty()
        );
        mesh.a_tun
            .inject_outbound(packet(24_052, b"old grant must not survive"))
            .unwrap();
        no_lan_udp(
            &socket,
            &mesh.a_tun,
            "same route name with replacement prefix",
        )
        .await;
        b.set_subnet_acl(mesh.b_id, vec![rule]).await.unwrap();
        mesh.sync_lan_acl().await;
        udp_echo(
            &socket,
            &mesh.a_tun,
            packet(24_052, b"new grant"),
            b"new grant",
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn revoking_one_hidden_approval_resolves_concurrent_primary_conflict() {
    use miocube_core::device_operation::{DeviceAction, DeviceOperation};
    with_owned_nodes(Admission::Member, async |owner, peer, dir| {
        let a = owner.as_ref().unwrap();
        let b = peer.as_ref().unwrap();
        let a_id = a.status().await.node.node_id;
        let b_id = b.status().await.node.node_id;
        let proposal = a
            .propose_device_operation(DeviceAction::AppointAdministrator, b_id)
            .await
            .unwrap();
        let promotion: DeviceOperation =
            serde_json::from_value(proposal["operation"].clone()).unwrap();
        a.confirm_device_operation(promotion.id).await.unwrap();
        b.sync_services(a.address()).await.unwrap();
        let pool = b.virtual_network_status().await.pool;
        for cidr in [pool.ipv4_cidr.as_str(), "100.80.0.0/16"] {
            let err = b
                .set_virtual_network_pool(cidr.into(), None)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "changing the virtual-network pool requires verified genesis custody"
            );
        }
        let advertise = async |client: &NativeClient| {
            install_tun(client, true).await;
            client.set_virtual_network_enabled(true).await.unwrap();
            let id = client
                .advertise_virtual_network_offer(LAN_PREFIX.into(), None, Some(ROUTE.into()), None)
                .await
                .unwrap();
            client.set_virtual_network_enabled(false).await.unwrap();
            id
        };
        let left = advertise(a).await;
        let right = advertise(b).await;
        b.sync_services(a.address()).await.unwrap();
        // Both replicas start with both offers, then sign without seeing each other's approval.
        peer.take().unwrap().close().await.unwrap();
        a.approve_virtual_network_offer(*left.as_bytes(), None, None)
            .await
            .unwrap();
        owner.take().unwrap().close().await.unwrap();
        *peer = Some(
            NativeClient::open(dir.join("peer"), LOOPBACK)
                .await
                .unwrap(),
        );
        let b = peer.as_ref().unwrap();
        b.approve_virtual_network_offer(*right.as_bytes(), None, None)
            .await
            .unwrap();
        *owner = Some(
            NativeClient::open(dir.join("owner"), LOOPBACK)
                .await
                .unwrap(),
        );
        let a = owner.as_ref().unwrap();
        a.sync_services(b.address()).await.unwrap();
        let hidden = a.list_virtual_network_routes().await.unwrap();
        for id in [left, right] {
            let (r, o) = offer_in(&hidden, id);
            assert_eq!(r.primary_provider, None);
            assert_eq!(o.approval, SubnetOfferApproval::Conflicted);
            assert!(o.has_raw_approval);
            assert_eq!(o.approval_action(true), Some(SubnetApprovalAction::Revoke));
            assert_eq!(o.approval_action(false), None);
            assert_eq!(
                r.blocked_reason,
                Some(SubnetRouteBlockReason::ApprovalConflict)
            );
            for check in [&r.bare_ipv4_preflight, &r.via6_preflight] {
                assert!(
                    check
                        .blockers()
                        .iter()
                        .any(|b| b.reason == SubnetRouteBlockReason::ApprovalConflict)
                );
            }
        }
        a.revoke_virtual_network_offer(*right.as_bytes())
            .await
            .unwrap();
        b.sync_services(a.address()).await.unwrap();
        let restored = b.list_virtual_network_routes().await.unwrap();
        let (r, o) = offer_in(&restored, left);
        assert_eq!(o.approval, SubnetOfferApproval::Approved);
        assert_eq!(r.primary_provider, Some(key_id(a_id)));
        assert_eq!(
            offer_in(&restored, right).1.approval,
            SubnetOfferApproval::Revoked
        );
    })
    .await;
}

#[tokio::test]
async fn only_a_live_allocation_collision_can_be_claimed_automatically() {
    use miocube_core::virtual_network::ip_pool::derive_raw_vips;

    with_nodes(Admission::Member, async |a, b| {
        let node = a.status().await.node;
        let anchor = node.anchor;
        let local = node.node_id;
        let other = b.status().await.node.node_id;
        let status = a
            .set_virtual_network_pool("100.80.0.0/24".into(), None)
            .await
            .unwrap();
        let pool = VirtualNetworkPool {
            ipv4: status.pool.ipv4_cidr.parse().unwrap(),
            ipv6_ula: status.pool.ipv6_ula_cidr.parse().unwrap(),
        };
        let other_v4 = derive_raw_vips(&anchor, &pool, other, 0).0;
        let salt = (0..=u16::MAX as u32)
            .find(|salt| derive_raw_vips(&anchor, &pool, local, *salt).0 == other_v4)
            .unwrap();
        let collision = a
            .claim_virtual_network_ip_salt(Some(salt), None)
            .await
            .unwrap();
        assert_eq!(
            collision.local_conflicts.ipv4,
            Some(LocalVipConflict::AllocationCollision)
        );
        assert_eq!(collision.local_ipv4, None);
        assert!(collision.local_ipv6.is_some() && collision.can_claim_conflict_ip());
        let resolved = a
            .claim_virtual_network_conflict_ip(None, None)
            .await
            .unwrap();
        assert!(!resolved.local_conflicts.any() && !resolved.can_claim_conflict_ip());
        assert_ne!(resolved.local_ipv4.unwrap(), other_v4.to_string());
        // A second click based on the previous projection cannot sign another claim.
        assert!(
            a.claim_virtual_network_conflict_ip(None, None)
                .await
                .is_err()
        );
        b.sync_services(a.address()).await.unwrap();
        let peer = b.virtual_network_status().await;
        assert!(!peer.local_conflicts.any());
        assert_eq!(peer.local_ipv4, Some(other_v4.to_string()));
    })
    .await;
}

#[tokio::test]
async fn physical_prefix_changes_remove_only_conflicting_overlay_addresses_and_routes() {
    with_nodes(Admission::Member, check_physical_prefixes).await;
}

async fn check_physical_prefixes(a: &NativeClient, b: &NativeClient) {
    const OVERLAY: &str = "vn-integration-overlay";
    let inventory = Arc::new(TestInventory {
        overlay: Some((OVERLAY.into(), Ipv4Addr::new(100, 64, 0, 0).into(), 10)),
        ..Default::default()
    });
    let (tun, host) = InMemoryTun::new(TunConfig::default());
    a.install_test_virtual_network_tun(
        Arc::new(WriteGatedTun {
            tun,
            pending: Default::default(),
            inventory: inventory.clone(),
        }),
        false,
    )
    .await;
    let mesh = Mesh::start_with_tuns(a, b, host, install_tun(b, true).await).await;
    let (local, remote) = mesh.ready(DEFAULT_POOL).await;
    let approved = mesh.approve_lan().await;
    mesh.accept_lan(SubnetAcceptMode::Via6).await;
    let site = TunRoute::V6(approved.via6_prefix.parse().unwrap());
    assert!(mesh.a_tun.installed_routes().contains(&site));
    assert_eq!(
        a.virtual_network_status().await.overlay_probe_state,
        OverlayProbeState::Checked
    );
    let local4 = host_route(local.v4);
    let local6 = TunRoute::V6(Ipv6Cidr::new(local.v6, 128).unwrap());
    let remote4 = host_route(remote.v4);
    let remote6 = TunRoute::V6(Ipv6Cidr::new(remote.v6, 128).unwrap());
    for overlap in [&local4, &local6, &remote4, &remote6, &site] {
        *inventory.prefixes.lock().unwrap() = vec![overlap.clone()];
        mesh.a_tun.set_physical_subnets(Vec::new()).unwrap();
        let local_v4 = overlap != &local4;
        let local_v6 = overlap != &local6;
        let peer_v4 = local_v4 && overlap != &remote4;
        let peer_v6 = local_v6 && overlap != &remote6;
        let via6 = local_v4 && local_v6 && overlap != &site;
        within(READY, "reconciled VIPs and 4via6 route", async {
            loop {
                let (addrs, routes) = mesh.a_tun.installed_config();
                let status = a.virtual_network_status().await;
                let peer = status
                    .peers
                    .iter()
                    .find(|p| p.peer == key_id(mesh.b_id))
                    .unwrap();
                let route = status.routes.iter().find(|r| r.route_id == ROUTE).unwrap();
                if addrs.ipv4 == local_v4.then_some(local.v4)
                    && addrs.ipv6 == local_v6.then_some(local.v6)
                    && routes.contains(&remote4) == peer_v4
                    && routes.contains(&remote6) == peer_v6
                    && routes.contains(&site) == via6
                    && route.installed == via6
                {
                    assert_eq!(peer.ipv4.is_some(), peer_v4);
                    assert_eq!(peer.ipv6.is_some(), peer_v6);
                    assert_eq!(status.local_conflict_unresolved, !local_v4 || !local_v6);
                    assert_eq!(
                        status.local_conflicts.ipv4,
                        (!local_v4).then_some(LocalVipConflict::PhysicalOverlap)
                    );
                    assert_eq!(
                        status.local_conflicts.ipv6,
                        (!local_v6).then_some(LocalVipConflict::PhysicalOverlap)
                    );
                    assert!(status.can_manage_local && !status.can_claim_conflict_ip());
                    if !local_v4 {
                        assert!(
                            a.claim_virtual_network_conflict_ip(None, None)
                                .await
                                .is_err()
                        );
                    }
                    assert_eq!(
                        peer.conflict_unresolved,
                        overlap == &remote4 || overlap == &remote6
                    );
                    assert!(route.local_accepted);
                    if overlap == &site {
                        assert_eq!(
                            route.blocked_reason,
                            Some(SubnetRouteBlockReason::LocalOverlap)
                        );
                        assert!(
                            route
                                .overlapping_local_subnets
                                .contains(&approved.via6_prefix)
                        );
                    }
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    inventory.prefixes.lock().unwrap().clear();
    mesh.a_tun.set_physical_subnets(Vec::new()).unwrap();
    mesh.ready(DEFAULT_POOL).await;
    within(
        READY,
        "4via6 route reinstalled after LAN overlap clears",
        async {
            while !mesh.a_tun.installed_routes().contains(&site) {
                sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await;
    let live = a.virtual_network_status().await;
    assert!(!live.local_conflicts.any());
    assert_eq!(live.local_ipv4, Some(local.v4.to_string()));
    assert_eq!(live.local_ipv6, Some(local.v6.to_string()));
    assert!(
        live.pool_overlay_warnings
            .iter()
            .any(|w| w.contains(OVERLAY))
    );

    // A degraded inventory and a stopped TUN both consult the independent host probe.
    // The injected overlay distinguishes a new, successful probe from stale cache.
    let check_probe = async || {
        let independent = tokio::task::spawn_blocking(
            miocube_native::virtual_network::tun::probe_host_network_inventory,
        )
        .await
        .unwrap();
        let status = within(READY, "independent diagnostic snapshot", async {
            loop {
                let status = a.virtual_network_status().await;
                let pending = matches!(&status.overlay_probe_state,
                    OverlayProbeState::Unavailable { reason } if reason == "host network inventory pending");
                if !pending && status.pool_overlay_warnings.iter().all(|w| !w.contains(OVERLAY)) {
                    break status;
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await;
        match independent {
            Ok(_) => assert_eq!(status.overlay_probe_state, OverlayProbeState::Checked),
            Err(_) => assert!(matches!(status.overlay_probe_state,
                OverlayProbeState::Unavailable { reason } if !reason.is_empty())),
        }
    };
    inventory.transient_failure.store(true, Ordering::Release);
    mesh.a_tun.set_physical_subnets(Vec::new()).unwrap();
    within(
        READY,
        "degraded driver inventory",
        inventory.failed_read.notified(),
    )
    .await;
    check_probe().await;
    let off = a.set_virtual_network_enabled(false).await.unwrap();
    assert!(!off.running);
    check_probe().await;
}

#[tokio::test]
async fn ipc_acceptance_echoes_applied_state_and_omitted_ula_survives_concurrent_writes() {
    use LocalApiAccessTier::{Admin, Operator};
    use LocalApiRequest as Req;
    use LocalApiResponse as Resp;
    with_owned_nodes(Admission::Member, async |owner, peer, dir| {
        let a = owner.as_ref().unwrap();
        let b = peer.as_ref().unwrap();
        let mesh = Mesh::start(a, b, true).await;
        mesh.ready(DEFAULT_POOL).await;
        mesh.approve_lan().await;
        let host = mesh.a_tun;
        let server = LocalApiServer::new_with_client(
            Arc::new(owner.take().unwrap()),
            dir.join("owner"),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        );
        let accept = |enabled| Req::AcceptSubnetRoute {
            route_id: ROUTE.into(),
            enabled,
            via6: false,
        };
        for (enabled, installed, reason) in [
            (true, true, None),
            (false, false, Some(SubnetRouteBlockReason::Disabled)),
            (true, false, Some(SubnetRouteBlockReason::LocalOverlap)),
        ] {
            if reason == Some(SubnetRouteBlockReason::LocalOverlap) {
                host.set_physical_subnets(vec![lan_subnet(Ipv4Addr::new(198, 18, 0, 20))])
                    .unwrap();
            }
            let replies = call(&server, Operator, vec![accept(enabled)]).await;
            let [Resp::SubnetRouteAcceptance { route }] = replies.as_slice() else {
                panic!("acceptance: {replies:?}")
            };
            assert_eq!(route.route_id, ROUTE);
            assert_eq!(
                (route.local_accepted, route.installed, route.blocked_reason),
                (enabled, installed, reason)
            );
            assert_eq!(host.installed_routes().contains(&lan_route()), installed);
        }
        let overlaps: Vec<_> = (0..16)
            .map(|i| {
                let ip = Ipv4Addr::new(198, 18, 0, i * 16 + 1);
                PhysicalSubnetInfo {
                    cidr: Ipv4Cidr::new(ip, 28).unwrap(),
                    ..lan_subnet(ip)
                }
            })
            .collect();
        let mut expected: Vec<_> = overlaps.iter().map(|s| s.cidr.to_string()).collect();
        expected.sort();
        host.set_physical_subnets(overlaps).unwrap();
        let query = within(READY, "compact overlap overview", async {
            loop {
                let replies = call(&server, Operator, vec![Req::SubnetRoutes]).await;
                let [Resp::SubnetRoutes { routes }] = replies.as_slice() else {
                    panic!("route listing: {replies:?}")
                };
                let route = &routes[0];
                if let Some(blocker) = route
                    .bare_ipv4_preflight
                    .blockers()
                    .iter()
                    .find(|b| b.reason == SubnetRouteBlockReason::LocalOverlap)
                    && let Some(detail) = &blocker.detail
                {
                    assert_eq!(detail.count, expected.len());
                    assert!(
                        blocker.conflicts.is_empty() && route.overlapping_local_subnets.is_empty()
                    );
                    break miocube_types::virtual_network::SubnetConflictQuery {
                        revision: detail.revision,
                        route_id: route.route_id.clone(),
                        mode: SubnetAcceptMode::BareIpv4,
                        reason: blocker.reason,
                        offset: 0,
                    };
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let replies = call(
            &server,
            Operator,
            vec![
                Req::VirtualNetworkStatus,
                Req::SubnetConflicts { query },
                Req::Ping { seq: 42 },
            ],
        )
        .await;
        let [
            Resp::VirtualNetworkStatus { .. },
            Resp::SubnetConflicts { page },
            Resp::Pong { seq: 42 },
        ] = replies.as_slice()
        else {
            panic!("status, detail and ping: {replies:?}")
        };
        assert_eq!(page.conflicts, expected);
        assert!(page.next_offset.is_none());
        let pool = |v4: &str, v6: Option<&str>| Req::SetVirtualNetworkPool {
            ipv4_cidr: v4.into(),
            ula_prefix: v6.map(str::to_owned),
        };
        let ula = "fd12:3456:789a::/48";
        let (explicit, omitted) = tokio::join!(
            call(&server, Admin, vec![pool(DEFAULT_POOL, Some(ula))]),
            call(&server, Admin, vec![pool("100.80.0.0/16", None)]),
        );
        for replies in [explicit, omitted] {
            assert!(
                matches!(replies.as_slice(), [Resp::VirtualNetworkStatus { .. }]),
                "{replies:?}"
            );
        }
        let replies = call(&server, Admin, vec![Req::VirtualNetworkStatus]).await;
        let [Resp::VirtualNetworkStatus { status }] = replies.as_slice() else {
            panic!("pool status: {replies:?}")
        };
        assert_eq!(status.pool.ipv6_ula_cidr, ula);
        let replies = call(&server, Admin, vec![pool("100.82.0.0/16", None)]).await;
        let [Resp::VirtualNetworkStatus { status }] = replies.as_slice() else {
            panic!("IPv4-only pool change: {replies:?}")
        };
        assert_eq!(status.pool.ipv4_cidr, "100.82.0.0/16");
        assert_eq!(status.pool.ipv6_ula_cidr, ula);
        server.shutdown().await;
    })
    .await;
}

#[cfg(target_os = "linux")]
mod unix_permissions {
    use super::*;
    use LocalApiRequest as Req;
    use LocalApiResponse as Resp;
    use miocube_native::unix_local_api::{UnixDaemonConfig, run_unix_daemon};
    use std::{os::unix::fs::PermissionsExt, process::Stdio};
    use tokio_util::sync::CancellationToken;

    // socat only relays bytes. The daemon obtains the UID of that process
    // from the connected Unix socket, exactly as for an installed CLI.
    async fn as_uid(socket: &Path, uid: u32, req: Req) -> Resp {
        let mut child = tokio::process::Command::new("/usr/bin/socat")
            .arg("-")
            .arg(format!("UNIX-CONNECT:{}", socket.display()))
            .uid(uid)
            .gid(uid)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stream = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let reply = connect_and_call(&mut stream, req).await.unwrap();
        drop(stream);
        assert!(child.wait().await.unwrap().success());
        reply
    }

    fn denied(reply: Resp) {
        assert!(
            matches!(
                reply,
                Resp::Error {
                    code: LocalApiErrorCode::PermissionDenied,
                    ..
                }
            ),
            "{reply:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "isolated Linux netns with root, /dev/net/tun, socat, and a physical interface on 198.18.0.0/24"]
    async fn unix_peer_credentials_enforce_vn_permissions() {
        assert!(rustix::process::geteuid().is_root());
        with_owned_nodes(Admission::Member, check_roles).await;
    }

    async fn check_roles(
        owner: &mut Option<NativeClient>,
        peer: &mut Option<NativeClient>,
        dir: &Path,
    ) {
        const OP: u32 = 61001;
        const RO: u32 = 61002;
        let b = peer.as_ref().unwrap();
        let a = owner.as_ref().unwrap();
        let me = key_id(a.status().await.node.node_id);
        let remote = key_id(b.status().await.node.node_id);
        let mesh = Mesh::start(a, b, true).await;
        let foreign = mesh.approve_lan().await.offers[0].offer_id;
        a.set_virtual_network_enabled(false).await.unwrap();
        owner.take().unwrap().close().await.unwrap();
        let public = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(public.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
        let socket = public.path().join("localapi.sock");
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let daemon = tokio::spawn(run_unix_daemon(
            UnixDaemonConfig {
                data_dir: dir.join("owner"),
                socket_path: socket.clone(),
                operator_uid: Some(OP),
            },
            stop,
        ));
        within(
            READY,
            "saved node listening on its authenticated socket",
            async {
                loop {
                    if let Ok(mut stream) = tokio::net::UnixStream::connect(&socket).await {
                        assert!(matches!(
                            connect_and_call(&mut stream, Req::VirtualNetworkStatus)
                                .await
                                .unwrap(),
                            Resp::VirtualNetworkStatus { .. }
                        ));
                        break;
                    }
                    assert!(
                        !daemon.is_finished(),
                        "Unix daemon exited before accepting a client"
                    );
                    sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await;
        let read = as_uid(&socket, RO, Req::VirtualNetworkStatus).await;
        let Resp::VirtualNetworkStatus { status } = read else {
            panic!("read-only status: {read:?}")
        };
        assert!(
            !status.can_manage_local
                && status
                    .routes
                    .iter()
                    .any(|r| r.route_id == ROUTE && r.primary_provider == Some(remote))
        );
        let acl = |provider, peer| Req::SetVirtualIpRule {
            provider,
            peer,
            selector: selector(None),
            effect: Some(VirtualNetworkRuleEffect::Allow),
        };
        let subnet = |provider, peer| Req::SetSubnetRule {
            provider,
            peer,
            route_id: ROUTE.into(),
            selector: selector(None),
            sub_prefix: None,
            effect: Some(VirtualNetworkRuleEffect::Allow),
        };
        let advertise = Req::AdvertiseSubnetRoute {
            prefix: LAN_PREFIX.into(),
            route_id: Some("local-site".into()),
            backup_for_route_id: None,
            label: None,
        };
        let revoke = Req::RevokeSubnetRoute { offer_id: foreign };
        let withdraw = Req::WithdrawSubnetRoute { offer_id: foreign };
        let approve = Req::ApproveSubnetRoute {
            offer_id: foreign,
            approve_as_backup_for: None,
            priority: None,
        };
        let pool = Req::SetVirtualNetworkPool {
            ipv4_cidr: DEFAULT_POOL.into(),
            ula_prefix: None,
        };
        let accept = |enabled| Req::AcceptSubnetRoute {
            route_id: ROUTE.into(),
            enabled,
            via6: true,
        };
        let enable = Req::SetVirtualNetworkEnabled { enabled: true };
        for req in [
            enable.clone(),
            Req::ClaimVirtualIp {
                ipv4_salt: Some(1),
                ipv6_salt: None,
            },
            advertise.clone(),
            accept(true),
            accept(false),
            approve.clone(),
            revoke.clone(),
            pool.clone(),
            withdraw.clone(),
            acl(None, remote),
            subnet(None, remote),
        ] {
            denied(as_uid(&socket, RO, req).await);
        }
        for req in [
            approve.clone(),
            revoke.clone(),
            pool.clone(),
            withdraw.clone(),
            acl(Some(remote), me),
            subnet(Some(remote), me),
        ] {
            denied(as_uid(&socket, OP, req).await);
        }
        let Resp::VirtualNetworkStatus { status } = as_uid(&socket, OP, enable).await else {
            panic!("operator failed to enable TUN")
        };
        assert!(status.running && status.can_manage_local && !status.can_manage_pool);
        let Resp::SubnetOfferCreated { offer_id } = as_uid(&socket, OP, advertise).await else {
            panic!("operator could not advertise connected LAN")
        };
        let local_approve = Req::ApproveSubnetRoute {
            offer_id,
            approve_as_backup_for: None,
            priority: None,
        };
        assert!(matches!(
            as_uid(&socket, 0, local_approve).await,
            Resp::SubnetRouteApproved { .. }
        ));
        let Resp::VirtualNetworkAcl { snapshot } = as_uid(&socket, OP, acl(None, remote)).await
        else {
            panic!("operator could not set own ACL")
        };
        assert_eq!(snapshot.provider, me);
        assert_eq!(snapshot.virtual_ip_rules.len(), 1);
        let local_rule = Req::SetSubnetRule {
            provider: None,
            peer: remote,
            route_id: "local-site".into(),
            selector: selector(None),
            sub_prefix: None,
            effect: Some(VirtualNetworkRuleEffect::Allow),
        };
        let Resp::VirtualNetworkAcl { snapshot } = as_uid(&socket, OP, local_rule).await else {
            panic!("operator could not set own ACL")
        };
        assert_eq!(snapshot.provider, me);
        assert_eq!(snapshot.subnet_rules.len(), 1);
        // A workbench can name its own key explicitly. Read from a different
        // connection, delete by that key and read again via the implicit form.
        let read = Req::VirtualNetworkAcl { provider: Some(me) };
        let Resp::VirtualNetworkAcl { snapshot: explicit } = as_uid(&socket, RO, read).await else {
            panic!("missing local ACL by key")
        };
        assert_eq!(explicit, snapshot);
        for remove in [
            Req::SetVirtualIpRule {
                provider: Some(me),
                peer: remote,
                selector: selector(None),
                effect: None,
            },
            Req::SetSubnetRule {
                provider: Some(me),
                peer: remote,
                route_id: "local-site".into(),
                selector: selector(None),
                sub_prefix: None,
                effect: None,
            },
        ] {
            assert!(matches!(
                as_uid(&socket, OP, remove).await,
                Resp::VirtualNetworkAcl { .. }
            ));
        }
        let read = Req::VirtualNetworkAcl { provider: None };
        let Resp::VirtualNetworkAcl { snapshot } = as_uid(&socket, RO, read).await else {
            panic!("missing local ACL after deletion")
        };
        assert_eq!(snapshot.provider, me);
        assert!(snapshot.virtual_ip_rules.is_empty() && snapshot.subnet_rules.is_empty());
        for enabled in [true, false] {
            let Resp::SubnetRouteAcceptance { route } = as_uid(&socket, OP, accept(enabled)).await
            else {
                panic!("operator acceptance failed")
            };
            assert_eq!(route.local_accepted, enabled);
            assert_eq!(route.route_id, ROUTE);
        }
        assert!(matches!(
            as_uid(&socket, OP, Req::WithdrawSubnetRoute { offer_id }).await,
            Resp::Ok
        ));
        assert!(matches!(
            as_uid(&socket, 0, acl(Some(remote), me)).await,
            Resp::VirtualNetworkAcl { .. }
        ));
        assert!(matches!(
            as_uid(&socket, 0, subnet(Some(remote), me)).await,
            Resp::VirtualNetworkAcl { .. }
        ));
        let read_remote_acl = Req::VirtualNetworkAcl {
            provider: Some(remote),
        };
        let Resp::VirtualNetworkAcl { snapshot } = as_uid(&socket, RO, read_remote_acl).await
        else {
            panic!("read-only caller could not inspect the remote ACL")
        };
        assert_eq!(snapshot.provider, remote);
        assert_eq!(snapshot.subnet_rules.len(), 1);
        assert_eq!(snapshot.virtual_ip_rules.len(), 1);
        assert_eq!(snapshot.virtual_ip_rules[0].peer, me);
        assert_eq!(snapshot.subnet_rules[0].route_id, ROUTE);
        assert!(matches!(
            as_uid(&socket, 0, pool).await,
            Resp::VirtualNetworkStatus { .. }
        ));
        assert!(matches!(as_uid(&socket, 0, revoke).await, Resp::Ok));
        assert!(matches!(
            as_uid(&socket, 0, approve).await,
            Resp::SubnetRouteApproved { .. }
        ));
        assert!(matches!(as_uid(&socket, 0, withdraw).await, Resp::Ok));
        drop(guard);
        daemon.await.unwrap().unwrap();
    }
}

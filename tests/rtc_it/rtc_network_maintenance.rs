//! Maintained member repair through the RTC-enabled coordinator.

#[path = "network_maintenance_fixture.rs"]
mod maintenance_fixture;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/member_path_lab.rs"]
mod member_path_lab;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/path_contention_baseline.rs"]
mod path_contention_baseline;
#[cfg(target_os = "linux")]
#[path = "../support/tcp_binding_observer.rs"]
mod tcp_binding_observer;

#[cfg(target_os = "linux")]
use crate::common::mqtt_broker::Broker;
use iroh::endpoint::Connection;
use maintenance_fixture::join;
#[cfg(target_os = "linux")]
use maintenance_fixture::{ObserveReplica, observe_queries, wait_neighbors};
use miopunch_native_probe::{
    native_network::NativeNetwork,
    resources::{Resource, ResourceUse},
};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

// Exercise the RTC member protocol's native fallback paths after RTC permission is withdrawn.
fn rtc_without_direct_permission() -> miopunch_native_probe::rtc_transport::RtcTransport {
    let rtc = miopunch_native_probe::rtc_transport::RtcTransport::new();
    rtc.set_resource_allowed(false);
    rtc
}

#[test]
fn explicit_repair_waits_for_transport_to_close_a_removed_relay() {
    // Libtest names omit the crate component that module_path!() includes.
    let (_, worker) = concat!(
        module_path!(),
        "::explicit_repair_failed_relay_close_fixture"
    )
    .split_once("::")
    .unwrap();
    // Assert the public operation and the actual SDK records from the same run.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", worker, "--ignored", "--nocapture"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    println!("{stdout}");
    eprintln!("{stderr}");
    assert!(output.status.success());
    let stable_id = stdout
        .lines()
        .find_map(|line| {
            let record = serde_json::from_str::<serde_json::Value>(line).ok()?;
            (record["event"] == "repair-baseline-trigger")
                .then(|| record["stableId"].as_u64().unwrap())
        })
        .unwrap();
    let events: Vec<serde_json::Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|record: &serde_json::Value| {
            record["stableId"] == stable_id && record["source"] == "foreground_repair"
        })
        .collect();
    assert!(!events.iter().any(|record| record["phase"] == "close"));
    assert!(events.iter().any(|record| record["phase"] == "repair"
        && record["result"] == "failed"
        && record["detail"]["output"]["originalOpen"] == true));
    let ended = events
        .iter()
        .find(|record| record["phase"] == "connection-ended")
        .unwrap();
    assert_eq!(ended["detail"]["owner"], "transport");
    assert_eq!(ended["detail"]["reason"], "transport_timeout");
}

#[tokio::test]
#[ignore = "run through explicit_repair_waits_for_transport_to_close_a_removed_relay to assert the emitted records"]
async fn explicit_repair_failed_relay_close_fixture() {
    use iroh::protocol::{AcceptError, ProtocolHandler};
    use miopunch_native_probe::{
        connection_coordinator::MEMBER_ALPN, connection_recovery::ConnectionPathRecoveryError,
    };

    #[derive(Clone, Debug)]
    struct ObserveMember(tokio::sync::mpsc::Sender<Connection>);
    impl ProtocolHandler for ObserveMember {
        async fn accept(&self, original: Connection) -> Result<(), AcceptError> {
            self.0.send(original.clone()).await.unwrap();
            original.closed().await;
            Ok(())
        }
    }

    tokio::time::timeout(Duration::from_secs(60), async {
        let dir = tempfile::tempdir().unwrap();
        let server_store = dir.path().join("server");
        let client_store = dir.path().join("client");
        let mut server = NativeNetwork::create(&server_store).await.unwrap();
        let client = join(&mut server, &client_store).await;
        let mut config = iroh_relay::server::ServerConfig::default();
        config.relay = Some(iroh_relay::server::RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
        let relay_url = relay.http_url().unwrap();
        let relay_addr = relay.http_addr().unwrap();
        for node in [&client, &server] {
            let mut config = node.resource_configuration().unwrap();
            config.replacement = Some(vec![Resource {
                url: relay_url.to_string(),
                uses: BTreeSet::from([ResourceUse::DataRelay]),
                limitation: "local repair failure fixture".into(),
            }]);
            config.udp_direct_disabled = true;
            config.tcp_direct_disabled = true;
            config.member_data_relay_disabled = true;
            node.save_resource_configuration(&config).unwrap();
        }
        let (incoming, mut originals) = tokio::sync::mpsc::channel(1);
        let routes = |router: iroh::protocol::RestrictedRouterBuilder| {
            router.accept(MEMBER_ALPN, ObserveMember(incoming.clone()))
        };
        let server = server.maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, &routes).await.unwrap();
        let client = client.maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, |r| r).await.unwrap();
        let _server_business = server.business_activity();
        tokio::join!(client.endpoint().online(), server.endpoint().online());
        let target = iroh::EndpointAddr::new(server.endpoint().id())
            .with_addrs([iroh::TransportAddr::Relay(relay_url)]);
        let (original, _business) = client.connect(target.clone(), MEMBER_ALPN).await.unwrap();
        let remote = originals.recv().await.unwrap();
        let (mut send, mut recv) = original.open_bi().await.unwrap();
        send.write_all(b"live original").await.unwrap();
        let (mut reply, mut request) = remote.accept_bi().await.unwrap();
        let mut bytes = [0; 13];
        request.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"live original");
        reply.write_all(&bytes).await.unwrap();
        recv.read_exact(&mut bytes).await.unwrap();

        let stable_id = original.stable_id();
        let peer_stable_id = remote.stable_id();
        relay.shutdown().await.unwrap();
        assert!(original.close_reason().is_none(), "fault begins inside the original lifetime");
        let repaired = client.repair_member_connection_until(
            &original, target.clone(), n0_future::time::Instant::now() + Duration::from_millis(500),
        ).await;
        assert!(matches!(repaired, Err(ConnectionPathRecoveryError::Retryable { stable_id: actual, .. }) if actual == stable_id), "{repaired:?}");
        assert!(original.close_reason().is_none());
        // Noq can restart the idle timer on the first ack-eliciting send since
        // receiving a packet, including the existing five-second keepalive.
        let closed = tokio::time::timeout(Duration::from_secs(40), original.closed()).await.unwrap();
        assert!(matches!(closed, iroh::endpoint::ConnectionError::TimedOut));
        assert!(send.write_all(b"old stream").await.is_err());
        assert!(recv.read_exact(&mut [0]).await.is_err());
        let terminal = client.repair_member_connection_until(
            &original, target.clone(), n0_future::time::Instant::now() + Duration::from_millis(500),
        ).await;
        assert!(matches!(terminal, Err(ConnectionPathRecoveryError::Terminal { stable_id: actual }) if actual == stable_id));
        tokio::join!(client.close(), server.close());

        // Reestablish live relay registrations using the same saved identities.
        // The old M and its failed stream are still held by this caller.
        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new(relay_addr));
        let relay = iroh_relay::server::Server::spawn(relay_config).await.unwrap();
        let client = NativeNetwork::open(&client_store).await.unwrap().maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, |r| r).await.unwrap();
        let server = NativeNetwork::open(&server_store).await.unwrap().maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, routes).await.unwrap();
        tokio::join!(client.endpoint().online(), server.endpoint().online());
        let (replacement, _business) = client.connect(target, MEMBER_ALPN).await.unwrap();
        let replacement_remote = originals.recv().await.unwrap();
        assert_ne!(replacement.stable_id(), stable_id);
        assert_ne!(replacement_remote.stable_id(), peer_stable_id);
        println!("{}", serde_json::json!({"event":"repair-baseline-trigger","stableId":stable_id,"trigger":"relay_shutdown","replacementStableId":replacement.stable_id()}));
        relay.shutdown().await.unwrap();
        client.close().await;
        server.close().await;
    }).await.unwrap();
}

// The NAT lab switch is process-wide. Set it only for the exact libtest
// worker, so these assertions can run alongside tests of ordinary UDP repair.
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
fn run_enhanced_udp_fixture(test: &str, reject: bool) {
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::{test}"),
            "--ignored",
            "--nocapture",
        ])
        .env("MIOPUNCH_NAT_LAB_ENHANCED_ONLY", "1")
        .env(
            "MIOPUNCH_NAT_LAB_REJECT_CANDIDATE",
            if reject { "1" } else { "0" },
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    println!("{stdout}");
    eprintln!("{stderr}");
    assert!(output.status.success() && stdout.lines().any(|line| line == "running 1 test"));
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[test]
fn enhanced_udp_experiment_preserves_original_member_business() {
    for reject in [false, true] {
        run_enhanced_udp_fixture("enhanced_udp_original_member_worker", reject);
    }
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[test]
fn same_original_hello_hands_off_live_business() {
    run_enhanced_udp_fixture(
        "path_contention_baseline::same_original_hello_hands_off_live_business",
        false,
    );
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[test]
fn independent_originals_contend_for_node_rounds() {
    run_enhanced_udp_fixture(
        "path_contention_baseline::independent_originals_contend_for_node_rounds",
        false,
    );
}

/// Exercise the full active protocol through the public maintained-node entry.
/// First-connection NAT probes deliberately do not stand in for these old flows.
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "owned MIOPUNCH-139 enhanced-UDP experiment; run in its isolated process"]
async fn enhanced_udp_original_member_worker() {
    use iroh::{EndpointAddr, TransportAddr};
    use miopunch_native_probe::{
        connection_coordinator::MEMBER_ALPN, connection_recovery::ConnectionPathRecoveryError,
    };
    assert_eq!(
        std::env::var("MIOPUNCH_NAT_LAB_ENHANCED_ONLY").as_deref(),
        Ok("1")
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        // These reflect the actual source tuple from the Endpoint UDP socket.
        let mut observers = Vec::new();
        let mut observer_tasks = Vec::new();
        for _ in 0..2 {
            let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            observers.push(Resource { url: format!("stun://{}/", socket.local_addr().unwrap()), uses: BTreeSet::from([ResourceUse::Observation]), limitation: "owned ordered UDP Binding observer".into() });
            observer_tasks.push(tokio::spawn(async move {
                loop {
                    let mut request = [0u8; 1500];
                    let (length, source) = socket.recv_from(&mut request).await.unwrap();
                    assert_eq!(length, 20);
                    assert_eq!(&request[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
                    let std::net::SocketAddr::V4(source) = source else { panic!("IPv4 fixture") };
                    let mut reply = [0u8; 32];
                    reply[..8].copy_from_slice(&[1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42]);
                    reply[8..20].copy_from_slice(&request[8..20]);
                    reply[20..26].copy_from_slice(&[0, 0x20, 0, 8, 0, 1]);
                    reply[26..28].copy_from_slice(&(source.port() ^ 0x2112).to_be_bytes());
                    reply[28..32].copy_from_slice(&(u32::from(*source.ip()) ^ 0x2112a442).to_be_bytes());
                    socket.send_to(&reply, source).await.unwrap();
                }
            }));
        }
        let dir = tempfile::tempdir().unwrap();
        let mut creator = NativeNetwork::create(dir.path().join("creator")).await.unwrap();
        let joining = join(&mut creator, &dir.path().join("joining")).await;
        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let relay = iroh_relay::server::Server::spawn(relay_config).await.unwrap();
        let relay_url = relay.http_url().unwrap();
        let relay_path = TransportAddr::Relay(relay_url.clone());
        for node in [&creator, &joining] {
            let mut config = node.resource_configuration().unwrap();
            let mut resources = observers.clone();
            resources.push(Resource { url: relay_url.to_string(), uses: BTreeSet::from([ResourceUse::DataRelay]), limitation: "owned original member business relay".into() });
            config.replacement = Some(resources);
            config.tcp_direct_disabled = true;
            config.member_data_relay_disabled = true;
            config.maintenance.exploration_interval_ms = 60_000;
            config.maintenance.quality_interval_ms = 30_000;
            config.path_selection.preference = miopunch_native_probe::path_selection::PathPreference::PreferDirect;
            node.save_resource_configuration(&config).unwrap();
        }
        let (incoming, mut accepted) = tokio::sync::mpsc::channel(2);
        let server = creator.maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, |router| router.accept(MEMBER_ALPN, ObserveBusiness(incoming))).await.unwrap();
        let client = joining.maintain_network_with_rtc(Ipv4Addr::LOCALHOST, rtc_without_direct_permission(), |b| b, |r| r).await.unwrap();
        tokio::join!(client.endpoint().online(), server.endpoint().online());
        let target = EndpointAddr::new(server.endpoint().id()).with_addrs([relay_path.clone()]);
        let (original, original_business_lease) = client.connect(target.clone(), MEMBER_ALPN).await.unwrap();
        let remote = accepted.recv().await.unwrap();
        let ids = (original.stable_id(), remote.stable_id());
        let reject = std::env::var("MIOPUNCH_NAT_LAB_REJECT_CANDIDATE").as_deref() == Ok("1");
        for (owner, connection) in [(client.endpoint(), &original), (server.endpoint(), &remote)] {
            // The existing mask is one-way. Only the rejection case installs
            // it; the successful active attempt keeps ordinary UDP permission.
            if reject {
                owner.control_handle(connection).test_limit_transport_paths(vec![relay_path.clone()]).await.unwrap();
            }
            for path in connection.paths().iter().filter(|path| path.is_ip()) { path.close().unwrap(); }
            assert!(connection.paths().iter().any(|p| p.is_selected() && p.is_relay()));
        }
        let (mut send, mut reply) = original.open_bi().await.unwrap();
        send.write_all(b"first").await.unwrap();
        let (mut echo, mut receive) = remote.accept_bi().await.unwrap();
        let mut bytes = [0; 5];
        receive.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"first");
        echo.write_all(b"ready").await.unwrap();
        reply.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"ready");
        let outcome = client.repair_member_connection_until(&original, target, n0_future::time::Instant::now() + Duration::from_secs(3)).await;
        if reject {
            assert!(matches!(&outcome, Err(ConnectionPathRecoveryError::Retryable { stable_id, .. }) if *stable_id == ids.0), "candidate must really fail on original M: {outcome:?}");
            assert!(original.paths().iter().any(|p| p.is_selected() && p.is_relay()));
            assert!(remote.paths().iter().any(|p| p.is_selected() && p.is_relay()));
        } else {
            outcome.as_ref().unwrap(); // The public repair result is after the active ACK/commit barrier.
            assert!(original.paths().iter().any(|p| p.is_selected() && p.is_ip()));
            assert!(remote.paths().iter().any(|p| p.is_selected() && p.is_ip()));
        }
        send.write_all(b"after").await.unwrap();
        receive.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"after");
        echo.write_all(b"there").await.unwrap();
        reply.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"there");
        assert_eq!((original.stable_id(), remote.stable_id()), ids);
        assert!(original.close_reason().is_none() && remote.close_reason().is_none());
        println!("ORIGINAL_ACTIVE_BUSINESS_OK stable_ids={ids:?} rejected_candidate={reject} same_streams_both_directions=true repair={outcome:?}");
        drop(original_business_lease);
        tokio::join!(client.close(), server.close());
        relay.shutdown().await.unwrap();
        for task in observer_tasks { task.abort(); }
    }).await.expect("original active protocol and old streams stay bounded");
}

#[derive(Debug, Clone)]
struct ObserveBusiness(tokio::sync::mpsc::Sender<Connection>);
impl iroh::protocol::ProtocolHandler for ObserveBusiness {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        self.0.send(connection.clone()).await.unwrap();
        connection.closed().await;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn relay_member_improves_during_the_original_business_lease() {
    use iroh::{EndpointAddr, TransportAddr};
    use miopunch_native_probe::{
        connection_coordinator::{ACTIVE_IMPROVEMENT_ALPN, MEMBER_ALPN},
        control_session::ControlSession,
        network_maintenance::MaintenanceState,
        offline_replica::REPLICA_ALPN,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct ObserveOrdinaryDial(Arc<AtomicUsize>);
    impl iroh::endpoint::EndpointHooks for ObserveOrdinaryDial {
        async fn before_connect(
            &self,
            _remote: &EndpointAddr,
            alpn: &[u8],
        ) -> iroh::endpoint::BeforeConnectOutcome {
            if alpn == REPLICA_ALPN {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            iroh::endpoint::BeforeConnectOutcome::Accept
        }
    }

    let broker = Broker::new().await;
    let dir = tempfile::tempdir().unwrap();
    let mut client = NativeNetwork::create(dir.path().join("client"))
        .await
        .unwrap();
    let server = join(&mut client, &dir.path().join("server")).await;
    let neighbor = join(&mut client, &dir.path().join("neighbor")).await;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let relay_url = relay.http_url().unwrap();
    let observer_ready = Arc::new(tokio::sync::Notify::new());
    let (observer_addr, observations) =
        tcp_binding_observer::tcp_binding_observer(Some(observer_ready.clone()), 2).await;
    let observer = Resource {
        url: format!("stun+tcp://{observer_addr}/"),
        uses: BTreeSet::from([ResourceUse::Observation]),
        limitation: "owned TCP Binding observer".into(),
    };
    for (node, floor) in [(&client, 250), (&server, 60_000)] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![
            Resource {
                url: relay_url.to_string(),
                uses: BTreeSet::from([ResourceUse::DataRelay]),
                limitation: "owned native relay".into(),
            },
            observer.clone(),
        ]);
        config.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
        config.maintenance.exploration_interval_ms = floor;
        config.maintenance.path_retry_base_ms = floor;
        config.maintenance.enhanced_udp_cooldown_ms = 32 * floor;
        config.maintenance.quality_interval_ms = 250;
        config.path_selection.preference =
            miopunch_native_probe::path_selection::PathPreference::PreferDirect;
        if floor == 250 {
            config.maintenance.discovery_interval_ms = 1_000;
            config.maintenance.max_neighbors = 2;
            config.replacement.as_mut().unwrap().push(Resource {
                url: format!("mqtt://{}/", broker.address),
                uses: BTreeSet::from([ResourceUse::Signaling, ResourceUse::Lookup]),
                limitation: "owned MQTT broker".into(),
            });
        }
        node.save_resource_configuration(&config).unwrap();
    }
    let mut config = neighbor.resource_configuration().unwrap();
    config.replacement = Some(Vec::new());
    neighbor.save_resource_configuration(&config).unwrap();
    let neighbor_resources = neighbor
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (directs, mut accepted_direct) = tokio::sync::mpsc::channel(1);
    let syncs = Arc::new(AtomicUsize::new(0));
    let neighbor_router =
        iroh::protocol::RestrictedRouter::builder(neighbor_resources.endpoint().clone())
            .accept(
                REPLICA_ALPN,
                ObserveReplica {
                    node: Arc::new(neighbor),
                    syncs: syncs.clone(),
                },
            )
            .accept(MEMBER_ALPN, ObserveBusiness(directs))
            .spawn();
    let (incoming, mut accepted) = tokio::sync::mpsc::channel(2);
    let server = server
        .maintain_network_with_rtc(
            Ipv4Addr::LOCALHOST,
            rtc_without_direct_permission(),
            |b| b,
            |router| router.accept(MEMBER_ALPN, ObserveBusiness(incoming)),
        )
        .await
        .unwrap();
    let (queries, query_task) = observe_queries(broker.address, &client).await;
    let udp = client
        .control_udp()
        .with_maintenance_policy(&client.resource_configuration().unwrap().maintenance)
        .unwrap();
    let gate = client.admission_gate();
    let ordinary_dials = Arc::new(AtomicUsize::new(0));
    let client = client
        .maintain_network_with_rtc(
            Ipv4Addr::LOCALHOST,
            rtc_without_direct_permission(),
            |builder| builder.hooks(ObserveOrdinaryDial(ordinary_dials.clone())),
            |router| router,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        tokio::join!(client.endpoint().online(), server.endpoint().online());
        // Learn the neighbor's actual active IP before its ordinary contact
        // considers configured relay fallback for a cold address.
        let direct_target = EndpointAddr::new(neighbor_resources.endpoint().id())
            .with_ip_addr(neighbor_resources.endpoint().bound_sockets()[0]);
        let healthy = client
            .endpoint()
            .connect(direct_target.clone(), MEMBER_ALPN)
            .await
            .unwrap();
        let healthy_remote = accepted_direct.recv().await.unwrap();
        assert!(healthy.paths().iter().any(|path| path.is_ip()));
        client.offer_contact(direct_target).await.unwrap();
        wait_neighbors(&client, 1).await;
        let neighbor_id = client.maintenance_status().neighbors[0].stable_id;
        let setup_lease = client.business_activity();
        let before = client.maintenance_status();
        let before_queries = queries.lock().unwrap().len();
        let before_syncs = syncs.load(Ordering::SeqCst);
        let before_ordinary = ordinary_dials.load(Ordering::SeqCst);
        let relay_path = TransportAddr::Relay(relay_url);
        let target = EndpointAddr::new(server.endpoint().id()).with_addrs([relay_path.clone()]);
        let observation = ControlSession::from_control_connection(
            client
                .endpoint()
                .connect_control(target.clone(), ACTIVE_IMPROVEMENT_ALPN)
                .await
                .unwrap(),
        );
        let held = udp.observe(&observation, &gate).await.unwrap();
        assert!(held.is_current());
        let (original, activity) = client.connect(target.clone(), MEMBER_ALPN).await.unwrap();
        let remote = accepted.recv().await.unwrap();
        drop(setup_lease);
        let ids = (original.stable_id(), remote.stable_id());
        // Both mechanisms stay negotiated. Force the already admitted original
        // onto its relay by masking its UDP paths, while leaving TCP permitted.
        for (owner, connection, peer_addr) in [
            (client.endpoint(), &original, server.addr()),
            (server.endpoint(), &remote, client.addr()),
        ] {
            let tcp = peer_addr
                .addrs
                .into_iter()
                .find(|address| {
                    matches!(address, TransportAddr::Custom(addr)
                    if addr.id() == miopunch_native_probe::tcp_transport::DATA_TRANSPORT_ID)
                })
                .unwrap();
            owner
                .control_handle(connection)
                .test_limit_transport_paths(vec![relay_path.clone(), tcp])
                .await
                .unwrap();
            for path in connection.paths().iter().filter(|path| path.is_ip()) {
                path.close().unwrap();
            }
            assert!(connection.paths().iter().any(|path| path.is_relay()));
            assert!(connection.paths().iter().all(|path| path.is_relay()));
        }

        let (mut send, mut reply) = original.open_bi().await.unwrap();
        send.write_all(b"first").await.unwrap();
        let (mut echo, mut receive) = remote.accept_bi().await.unwrap();
        let mut bytes = [0; 5];
        receive.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"first");
        echo.write_all(b"ready").await.unwrap();
        reply.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"ready");

        client
            .offer_contact(
                EndpointAddr::new(server.endpoint().id()).with_addrs(
                    server
                        .addr()
                        .addrs
                        .into_iter()
                        .filter(|addr| matches!(addr, TransportAddr::Relay(_))),
                ),
            )
            .await
            .unwrap();
        observer_ready.notify_one();
        let direct_tcp = |connection: &Connection| {
            connection
                .paths()
                .iter()
                .find(|path| {
                    matches!(path.remote_addr(), TransportAddr::Custom(addr)
                    if addr.id() == miopunch_native_probe::tcp_transport::DATA_TRANSPORT_ID)
                })
                .map(|path| path.id())
        };
        let mut status = client.watch_maintenance();
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            status.wait_for(|s| {
                s.contact_attempts == before.contact_attempts + 1
                    && s.cause
                        .as_deref()
                        .is_some_and(|cause| cause.contains("active improvement"))
            }),
        )
        .await
        .expect("the first TCP observation fails and UDP reaches the occupied round")
        .unwrap();
        assert!(first.cause.as_deref().unwrap().contains("WouldBlock"));
        drop(first);
        tokio::time::timeout(Duration::from_secs(4), async {
            while client.maintenance_status().contact_attempts < before.contact_attempts + 2
                || [&original, &remote]
                    .into_iter()
                    .any(|m| direct_tcp(m).is_none())
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the same relay original must retry TCP despite its occupied enhanced UDP round");
        assert!(
            held.is_current(),
            "TCP succeeds while the same node's enhanced UDP round is occupied"
        );
        assert_eq!(
            udp.observe(&observation, &gate).await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop((held, observation));
        let originals = [&original, &remote];
        let previous_paths = originals.map(|connection| direct_tcp(connection).unwrap());
        for (connection, previous) in originals.into_iter().zip(previous_paths) {
            let paths = connection.paths();
            assert!(paths.iter().any(|path| path.is_relay()));
            paths.get(previous).unwrap().close().unwrap();
            assert!(
                direct_tcp(connection).is_none(),
                "actual direct path absent after abandonment"
            );
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while originals
                .into_iter()
                .zip(previous_paths)
                .any(|(connection, previous)| {
                    direct_tcp(connection).is_none_or(|id| id == previous)
                })
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("each original acquires a new direct path after abandonment");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let active = client.maintenance_status();
        assert_eq!(active.state, MaintenanceState::BusinessPriority);
        assert!((2..=3).contains(&(active.contact_attempts - before.contact_attempts)));
        assert_eq!(ordinary_dials.load(Ordering::SeqCst), before_ordinary);
        assert_eq!(active.discovery_rounds, before.discovery_rounds);
        assert_eq!(queries.lock().unwrap().len(), before_queries);
        assert_eq!(syncs.load(Ordering::SeqCst), before_syncs);
        assert_eq!(active.neighbors.len(), 1);
        assert_eq!((original.stable_id(), remote.stable_id()), ids);
        tokio::time::timeout(Duration::from_secs(3), async {
            while [&original, &remote].into_iter().any(|connection| {
                let paths = connection.paths();
                direct_tcp(connection)
                    .and_then(|id| paths.get(id))
                    .is_none_or(|path| !path.is_selected())
            }) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the new qualified path is selected on both original handles");
        send.write_all(b"after").await.unwrap();
        receive.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"after");
        echo.write_all(b"there").await.unwrap();
        reply.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"there");
        drop(activity);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let status = client.maintenance_status();
                if status.discovery_rounds > before.discovery_rounds
                    && queries.lock().unwrap().len() > before_queries
                    && syncs.load(Ordering::SeqCst) > before_syncs
                    && ordinary_dials.load(Ordering::SeqCst) > before_ordinary
                    && status.neighbors.len() == 2
                {
                    assert!(status.neighbors.iter().any(|n| n.stable_id == neighbor_id));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("lease release resumes due sync, discovery and ordinary contacts");
        send.write_all(b"final").await.unwrap();
        receive.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"final");
        echo.write_all(b"again").await.unwrap();
        reply.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"again");
        assert!(healthy_remote.close_reason().is_none());
    })
    .await
    .unwrap();
    tokio::join!(client.close(), server.close());
    neighbor_router.shutdown().await.unwrap();
    neighbor_resources.close().await;
    relay.shutdown().await.unwrap();
    observations.abort();
    query_task.abort();
    broker.close().await;
}

#[tokio::test]
async fn only_a_real_network_generation_restarts_failed_member_pacing() {
    use iroh::{
        EndpointAddr, TransportAddr,
        endpoint::ControlConnection,
        protocol::{AcceptError, ControlProtocolHandler},
    };
    use miopunch_native_probe::connection_coordinator::{ACTIVE_IMPROVEMENT_ALPN, MEMBER_ALPN};
    use tokio::{sync::mpsc, time::Instant};

    #[derive(Debug)]
    struct UnavailablePath(mpsc::UnboundedSender<Instant>);
    impl ControlProtocolHandler for UnavailablePath {
        async fn accept(&self, control: ControlConnection) -> Result<(), AcceptError> {
            self.0.send(Instant::now()).unwrap();
            control.close(0u32.into(), b"fixture path unavailable");
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut client = NativeNetwork::create(dir.path().join("client"))
        .await
        .unwrap();
    let server = join(&mut client, &dir.path().join("server")).await;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let relay_url = relay.http_url().unwrap();
    for (node, floor) in [(&client, 250), (&server, 60_000)] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![Resource {
            url: relay_url.to_string(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "owned native relay".into(),
        }]);
        config.udp_direct_disabled = floor == 60_000;
        config.maintenance.exploration_interval_ms = floor;
        config.maintenance.path_retry_base_ms = floor;
        config.maintenance.enhanced_udp_cooldown_ms = 32 * floor;
        config.maintenance.contact_timeout_ms = 5_000;
        node.save_resource_configuration(&config).unwrap();
    }
    let (incoming, mut accepted) = mpsc::channel(1);
    let (failures, mut failed) = mpsc::unbounded_channel();
    let server = server
        .maintain_network_with_rtc(
            Ipv4Addr::LOCALHOST,
            rtc_without_direct_permission(),
            |b| b,
            |router| {
                router
                    .accept(MEMBER_ALPN, ObserveBusiness(incoming))
                    .accept_control(ACTIVE_IMPROVEMENT_ALPN, UnavailablePath(failures))
            },
        )
        .await
        .unwrap();
    let client = client
        .maintain_network_with_rtc(
            Ipv4Addr::LOCALHOST,
            rtc_without_direct_permission(),
            |b| b,
            |r| r,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(server.endpoint().online(), client.endpoint().online());
        let target =
            EndpointAddr::new(server.endpoint().id()).with_addrs([TransportAddr::Relay(relay_url)]);
        let (original, _lease) = client.connect(target.clone(), MEMBER_ALPN).await.unwrap();
        let remote = accepted.recv().await.unwrap();
        assert!(remote.paths().iter().all(|path| path.is_relay()));
        let first = failed.recv().await.unwrap();
        let generation = client.endpoint().udp_network_generation();
        for _ in 0..8 {
            client.network_changed().await.unwrap();
            client.offer_contact(target.clone()).await.unwrap();
        }
        let second = failed.recv().await.unwrap();
        assert!(second.duration_since(first) >= Duration::from_millis(500));
        for _ in 0..8 {
            client.network_changed().await.unwrap();
        }
        let third = failed.recv().await.unwrap();
        assert!(third.duration_since(second) >= Duration::from_secs(1));
        assert!(
            generation.is_current(),
            "selector notifications are not endpoint changes"
        );

        // Let the third actual failure settle with F × 8 due. Then produce
        // a real endpoint generation change through its normal entry point.
        let mut status = client.watch_maintenance();
        status.wait_for(|s| s.contact_attempts == 3).await.unwrap();
        client.endpoint().network_change().await;
        while generation.is_current() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let reset = tokio::time::timeout(Duration::from_millis(1750), failed.recv())
            .await
            .expect("generation invalidates the current session delay")
            .unwrap();
        assert!(reset.duration_since(third) < Duration::from_secs(2));
        for _ in 0..12 {
            client.network_changed().await.unwrap();
        }
        let after_reset = failed.recv().await.unwrap();
        assert!(after_reset.duration_since(reset) >= Duration::from_millis(500));
        assert!(original.close_reason().is_none());
        original.close(0u32.into(), b"original completed");
        remote.closed().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1250), failed.recv())
                .await
                .is_err()
        );

        let (replacement, _replacement_lease) = client.connect(target, MEMBER_ALPN).await.unwrap();
        let replacement_remote = accepted.recv().await.unwrap();
        assert_ne!(replacement.stable_id(), original.stable_id());
        assert_ne!(replacement_remote.stable_id(), remote.stable_id());
        tokio::time::timeout(Duration::from_millis(1750), failed.recv())
            .await
            .expect("replacement gets its own first maintenance opportunity")
            .unwrap();
        eprintln!(
            "OBSERVED real_failure_gaps_ms={:?} first_after_generation_ms={} original={}",
            [
                second.duration_since(first).as_millis(),
                third.duration_since(second).as_millis()
            ],
            after_reset.duration_since(reset).as_millis(),
            original.stable_id()
        );
    })
    .await
    .unwrap();
    tokio::join!(client.close(), server.close());
    relay.shutdown().await.unwrap();
}

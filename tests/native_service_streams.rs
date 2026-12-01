#[path = "support/delayed_relay.rs"]
mod delayed_relay;
#[path = "support/native_service_nat.rs"]
mod native_service_nat;
#[path = "support/native_service_parallel.rs"]
mod native_service_parallel;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "support/native_service_backup.rs"]
mod native_service_backup;
#[path = "support/native_service_recovery.rs"]
mod native_service_recovery;
#[path = "support/native_service_tcp_nat.rs"]
mod native_service_tcp_nat;
#[path = "support/relay_contact_broker.rs"]
#[allow(dead_code)]
mod relay_contact_broker;

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use miopunch_native_probe::{
    admission_gate::ProtocolScope,
    data_stream::DataStream,
    device_operation::{DeviceAction, DeviceOperation},
    file_transfer::{FILE_ALPN, FileTaskStatus},
    forwarding::Protocol,
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    native_network::NativeNetwork,
    resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy::{self, Service, ServiceRule},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::{Instant, sleep, timeout},
};

const IO: Duration = Duration::from_secs(5);

async fn relay() -> iroh_relay::server::Server {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    iroh_relay::server::Server::spawn(config).await.unwrap()
}

fn relay_resource(url: &iroh::RelayUrl) -> Resource {
    Resource {
        url: url.to_string(),
        uses: [ResourceUse::DataRelay].into(),
        limitation: "owned relay for native service streams".into(),
    }
}

struct Pair {
    root: tempfile::TempDir,
    provider: NativeClient,
    consumer: NativeClient,
    target: iroh::EndpointAddr,
}

impl Pair {
    async fn admit(relay_url: iroh::RelayUrl) -> Self {
        let mut resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![relay_resource(&relay_url)],
        });
        resources.udp_direct_disabled = true;
        resources.tcp_direct_disabled = true;
        let mut pair = Self::admit_with_resources(resources).await;
        pair.target = iroh::EndpointAddr::new(pair.provider.address().id).with_relay_url(relay_url);
        pair
    }

    async fn admit_with_resources(resources: ResourceConfig) -> Self {
        let root = tempfile::tempdir().unwrap();
        let provider = NativeClient::create_with_resources(
            root.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(root.path().join("card"), None)
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider
            .issue_precode(service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let consumer = NativeClient::join_with_resources(
            root.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resources,
        )
        .await
        .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let target = provider.address();
        Self {
            root,
            provider,
            consumer,
            target,
        }
    }

    async fn close(self) {
        self.consumer.close().await.unwrap();
        self.provider.close().await.unwrap();
    }
}

async fn reopen_with_resources(
    path: &std::path::Path,
    update: impl FnOnce(&mut ResourceConfig),
) -> NativeClient {
    let node = NativeNetwork::open(path).await.unwrap();
    let mut resources = node.resource_configuration().unwrap();
    update(&mut resources);
    node.save_resource_configuration(&resources).unwrap();
    node.close().await;
    NativeClient::open(path, Ipv4Addr::LOCALHOST).await.unwrap()
}

async fn member_pong(client: &NativeClient, target: iroh::EndpointAddr) -> serde_json::Value {
    let peer = target.id.to_string();
    // The SDK bounds the cold dial, then starts the five-second PING budget.
    let reply = client.ping(target).await.unwrap();
    println!("first-pong {reply}");
    assert_eq!(reply["reply"], "PONG");
    assert_eq!(reply["transport"]["peer"], peer);
    assert!(reply["timing"]["response_ms"].as_f64().unwrap() <= IO.as_secs_f64() * 1000.0);
    reply
}

async fn first_pong(
    client: &NativeClient,
    target: iroh::EndpointAddr,
    expected_path: iroh::TransportAddr,
) -> u64 {
    timeout(IO, cold_pong_on_path(client, target, expected_path))
        .await
        .expect("member PONG within the fixture deadline")
}

async fn cold_pong_on_path(
    client: &NativeClient,
    target: iroh::EndpointAddr,
    expected_path: iroh::TransportAddr,
) -> u64 {
    let reply = member_pong(client, target).await;
    let transport = serde_json::to_value(expected_path).unwrap();
    assert_eq!(
        reply["transport"]["initial_data_path"], transport,
        "the released connection was qualified on {transport}: {reply}"
    );
    reply["transport"]["connection"].as_u64().unwrap()
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn native_member_congestion_control_applies_on_startup() {
    use iroh::{TransportAddr, endpoint::CongestionControl};
    use noq_proto::congestion::{Bbr3, Cubic, NewReno};

    let server = relay().await;
    let url = server.http_url().unwrap();
    let Pair {
        root,
        provider,
        mut consumer,
        target,
    } = Pair::admit(url.clone()).await;
    let consumer_path = root.path().join("consumer");
    let config_path = consumer_path.join("resources.json");
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert!(config.get("congestion_control").is_none());
    let mut invalid = config;
    invalid["congestion_control"] = serde_json::json!("unknown");
    assert!(serde_json::from_value::<ResourceConfig>(invalid).is_err());

    for control in [
        None,
        Some(CongestionControl::Cubic),
        Some(CongestionControl::NewReno),
    ] {
        if let Some(control) = control {
            consumer.close().await.unwrap();
            consumer = reopen_with_resources(&consumer_path, |resources| {
                resources.congestion_control = Some(control);
            })
            .await;
        }

        let original_id = first_pong(&consumer, target.clone(), TransportAddr::Relay(url.clone()))
            .await;
        let connection = consumer.test_member_connection(target.id).await.unwrap();
        assert_eq!(connection.stable_id() as u64, original_id);
        let paths = connection.paths();
        let path = paths.iter().find(|path| path.is_selected()).unwrap();
        assert!(path.is_relay());
        let controller = connection
            .test_congestion_state(path.id())
            .unwrap()
            .into_any();
        let algorithm = control.unwrap_or_default();
        assert!(
            match algorithm {
                CongestionControl::Bbrv3 => controller.is::<Bbr3>(),
                CongestionControl::Cubic => controller.is::<Cubic>(),
                CongestionControl::NewReno => controller.is::<NewReno>(),
            },
            "relay path must use {algorithm:?}"
        );
    }

    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_ping_reuses_a_verified_member_address_after_reopen() {
    let server = relay().await;
    let backend = (
        Ipv4Addr::LOCALHOST,
        server.http_url().unwrap().port().unwrap(),
    )
        .into();
    let (relay, stop) = delayed_relay::delay_relay(backend, Duration::from_millis(100)).await;
    let Pair {
        root,
        provider,
        consumer,
        target,
    } = Box::pin(Pair::admit_with_resources(ResourceConfig {
        replacement: Some(vec![relay_resource(&relay)]),
        tcp_direct_disabled: true,
        ..ResourceConfig::default()
    }))
    .await;
    let consumer_path = root.path().join("consumer");
    let consumer_id = consumer.address().id;
    let direct = target
        .ip_addrs()
        .find(|address| address.is_ipv4())
        .copied()
        .unwrap();
    Box::pin(consumer.close()).await.unwrap();
    let consumer = Box::pin(reopen_with_resources(&consumer_path, |resources| {
        resources.disabled_uses.insert(ResourceUse::DataRelay);
    }))
    .await;
    Box::pin(cold_pong_on_path(
        &consumer,
        iroh::EndpointAddr::new(target.id).with_ip_addr(direct),
        iroh::TransportAddr::Ip(direct),
    ))
    .await;
    Box::pin(consumer.close()).await.unwrap();

    let verified = read_member_routes(&consumer_path, target.id);
    let verified_direct = verified
        .into_iter()
        .find(|route| route["verified"] == true && route["address"]["Ip"] == direct.to_string())
        .expect("the first PONG saved the actual verified address");
    let consumer = Box::pin(reopen_with_resources(&consumer_path, |resources| {
        resources.disabled_uses.remove(&ResourceUse::DataRelay);
    }))
    .await;
    assert_eq!(consumer.address().id, consumer_id);
    println!("redial-fixture verified-ip-wins");
    let selected = Box::pin(cold_pong_on_path(
        &consumer,
        iroh::EndpointAddr::new(target.id),
        iroh::TransportAddr::Ip(direct),
    ))
    .await;
    assert_eq!(
        Box::pin(first_pong(
            &consumer,
            iroh::EndpointAddr::new(target.id).with_relay_url(relay.clone()),
            iroh::TransportAddr::Ip(direct)
        ))
        .await,
        selected
    );
    Box::pin(consumer.close()).await.unwrap();
    Box::pin(provider.close()).await.unwrap();

    // Keep the old port open without a QUIC endpoint while the same target
    // identity starts on a different port.
    let stale = UdpSocket::bind(direct).await.unwrap();
    let provider_path = root.path().join("provider");
    // Keep each cached-route restart initiated by the consumer under test.
    let provider = Box::pin(reopen_with_resources(&provider_path, |resources| {
        resources.maintenance.standby_member_limit = Some(0);
    }))
    .await;
    assert_eq!(provider.address().id, target.id);
    let consumer = Box::pin(NativeClient::open(&consumer_path, Ipv4Addr::LOCALHOST))
        .await
        .unwrap();
    assert_eq!(consumer.address().id, consumer_id);
    println!("redial-fixture stale-ip");
    let mut packet = [0; 2048];
    let (_, observed) = tokio::join!(
        Box::pin(cold_pong_on_path(
            &consumer,
            iroh::EndpointAddr::new(target.id),
            iroh::TransportAddr::Relay(relay.clone())
        )),
        timeout(IO, stale.recv_from(&mut packet)),
    );
    assert!(
        observed.unwrap().unwrap().0 >= 1200,
        "the stale UDP port saw the QUIC Initial"
    );
    drop(stale);
    Box::pin(consumer.close()).await.unwrap();

    // A reachable device with an unrelated TLS key takes the same cached port.
    let wrong = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(direct)
        .unwrap()
        .alpns(vec![
            miopunch_native_probe::native_network::FUSED_MEMBER_ALPN.to_vec(),
        ])
        .bind()
        .await
        .unwrap();
    assert_ne!(wrong.id(), target.id);
    // A previous relay session can learn the live provider's new UDP port.
    // Each failure case starts with the original verified contact.
    write_member_routes(&consumer_path, target.id, vec![verified_direct.clone()]);
    let consumer = Box::pin(NativeClient::open(&consumer_path, Ipv4Addr::LOCALHOST))
        .await
        .unwrap();
    println!("redial-fixture wrong-peer-ip");
    let (reply, observed) = tokio::join!(
        Box::pin(member_pong(&consumer, iroh::EndpointAddr::new(target.id))),
        timeout(IO, async {
            let mut connecting = wrong.accept().await.unwrap().accept().unwrap();
            let alpn = connecting.alpn().await.unwrap();
            (alpn, connecting)
        }),
    );
    let (alpn, wrong_connection) = observed.unwrap();
    assert_eq!(
        alpn,
        miopunch_native_probe::native_network::FUSED_MEMBER_ALPN
    );
    assert_ne!(
        reply["transport"]["initial_data_path"],
        serde_json::to_value(iroh::TransportAddr::Ip(direct)).unwrap(),
        "the cached address now authenticates the wrong peer"
    );
    drop(wrong_connection);
    Box::pin(consumer.close()).await.unwrap();
    wrong.close().await;
    drop(wrong);

    // The cached route authenticates the right TLS identity, then loses its
    // SCRAM stream. The admitted provider is still reachable through relay.
    let key: [u8; 32] = std::fs::read(provider_path.join("node.key"))
        .unwrap()
        .try_into()
        .unwrap();
    let interrupted = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&key))
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(direct)
        .unwrap()
        .alpns(vec![
            miopunch_native_probe::native_network::FUSED_MEMBER_ALPN.to_vec(),
        ])
        .bind()
        .await
        .unwrap();
    assert_eq!(interrupted.id(), target.id);
    write_member_routes(&consumer_path, target.id, vec![verified_direct]);
    let consumer = Box::pin(NativeClient::open(&consumer_path, Ipv4Addr::LOCALHOST))
        .await
        .unwrap();
    println!("redial-fixture reset-scram");
    let (_, observed) = tokio::join!(
        Box::pin(cold_pong_on_path(
            &consumer,
            iroh::EndpointAddr::new(target.id),
            iroh::TransportAddr::Relay(relay.clone())
        )),
        timeout(IO, async {
            let connection = interrupted.accept().await.unwrap().await.unwrap();
            assert_eq!(connection.remote_id(), consumer_id);
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let mut length = [0; 2];
            recv.read_exact(&mut length).await.unwrap();
            let mut message = vec![0; usize::from(u16::from_be_bytes(length))];
            recv.read_exact(&mut message).await.unwrap();
            assert!(message.starts_with(b"p=tls-exporter,,n="));
            send.reset(1u32.into()).unwrap();
            recv.stop(1u32.into()).unwrap();
            println!(
                "scram-reset tls-peer={} stream={}",
                connection.remote_id(),
                send.id()
            );
            connection
        }),
    );
    drop(observed.unwrap());
    Box::pin(consumer.close()).await.unwrap();
    interrupted.close().await;

    let current = provider
        .address()
        .ip_addrs()
        .find(|address| address.is_ipv4())
        .copied()
        .unwrap();
    assert_ne!(current, direct);
    let now = service_policy::now();
    let recent = |address: SocketAddr, observed_at, verified| {
        serde_json::json!({
            "address": {"Ip": address}, "observed_at": observed_at, "verified": verified,
        })
    };
    for (label, contacts, udp, data_relay, expected) in [
        (
            "newer-ip",
            vec![recent(direct, now - 100, true), recent(current, now, true)],
            true,
            true,
            iroh::TransportAddr::Ip(current),
        ),
        (
            "announced-ip",
            vec![recent(current, now, false)],
            true,
            true,
            iroh::TransportAddr::Relay(relay.clone()),
        ),
        (
            "expired-ip",
            vec![recent(current, now - 301, true)],
            true,
            true,
            iroh::TransportAddr::Relay(relay.clone()),
        ),
        (
            "expired-ip-without-relay",
            vec![recent(current, now - 301, true)],
            true,
            false,
            iroh::TransportAddr::Ip(current),
        ),
        (
            "disabled-ip",
            vec![recent(current, now, true)],
            false,
            true,
            iroh::TransportAddr::Relay(relay.clone()),
        ),
    ] {
        write_member_routes(&consumer_path, target.id, contacts);
        let consumer = Box::pin(reopen_with_resources(&consumer_path, |resources| {
            resources.udp_direct_disabled = !udp;
            if data_relay {
                resources.disabled_uses.remove(&ResourceUse::DataRelay);
            } else {
                resources.disabled_uses.insert(ResourceUse::DataRelay);
            }
        }))
        .await;
        println!("redial-fixture {label}");
        Box::pin(cold_pong_on_path(&consumer, iroh::EndpointAddr::new(target.id), expected)).await;
        Box::pin(consumer.close()).await.unwrap();
    }

    // The removed peer is stopped when the administrator applies the record,
    // so the fresh dial reaches the target's refusal rather than a local check.
    let peer = p2panda_core::VerifyingKey::from_bytes(consumer_id.as_bytes()).unwrap();
    let proposal = Box::pin(provider.propose_device_operation(DeviceAction::RemoveMember, peer))
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    assert_eq!(
        Box::pin(provider.execute_device_operation(operation.id))
            .await
            .unwrap()["effective_locally"],
        true
    );
    write_member_routes(&consumer_path, target.id, vec![recent(current, now, true)]);
    let consumer = Box::pin(reopen_with_resources(&consumer_path, |resources| {
        resources.udp_direct_disabled = false;
    }))
    .await;
    assert!(!consumer.status().await.membership_ended);
    println!("redial-fixture target-denied");
    let rejected = timeout(IO, consumer.ping(iroh::EndpointAddr::new(target.id)))
        .await
        .expect("the authenticated target rejected within the original attempt")
        .unwrap_err();
    assert_eq!(
        rejected.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    println!("target-admission-denied {rejected}");
    Box::pin(consumer.close()).await.unwrap();
    Box::pin(provider.close()).await.unwrap();
    stop.cancel();
    server.shutdown().await.unwrap();
}

fn read_member_routes(path: &std::path::Path, peer: iroh::EndpointId) -> Vec<serde_json::Value> {
    let bytes = std::fs::read(path.join("member.contacts.json")).unwrap();
    let peers: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    let id = serde_json::to_value(peer).unwrap();
    peers.iter().find(|entry| entry["id"] == id).unwrap()["routes"]
        .as_array()
        .unwrap()
        .clone()
}

fn write_member_routes(
    path: &std::path::Path,
    peer: iroh::EndpointId,
    routes: Vec<serde_json::Value>,
) {
    let saved = serde_json::json!([{"id":peer,"routes":routes}]);
    std::fs::write(
        path.join("member.contacts.json"),
        serde_json::to_vec(&saved).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn native_ping_reaches_a_configured_relay_when_the_advertised_relay_is_silent() {
    let server = relay().await;
    let healthy = server.http_url().unwrap();
    let Pair {
        root,
        provider,
        consumer,
        target,
    } = Pair::admit(healthy.clone()).await;
    let backend = (Ipv4Addr::LOCALHOST, healthy.port().unwrap()).into();
    let (silent, stop) = delayed_relay::delay_relay(backend, Duration::from_secs(30)).await;
    consumer.close().await.unwrap();
    let consumer = reopen_with_resources(&root.path().join("consumer"), |resources| {
        resources.replacement = Some(vec![relay_resource(&healthy), relay_resource(&silent)]);
    })
    .await;
    let target = iroh::EndpointAddr::new(target.id).with_relay_url(silent);
    println!("redial-fixture silent-relay");
    let start = Instant::now();
    first_pong(&consumer, target, iroh::TransportAddr::Relay(healthy)).await;
    let elapsed = start.elapsed();
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    stop.cancel();
    server.shutdown().await.unwrap();
    assert!(
        elapsed >= Duration::from_millis(250),
        "the second relay started after the stagger"
    );
}

#[tokio::test]
#[ignore = "requires an actual host LAN address in MIOPUNCH_TEST_LAN"]
async fn native_ping_keeps_lan_candidates() {
    let lan: Ipv4Addr = std::env::var("MIOPUNCH_TEST_LAN").unwrap().parse().unwrap();
    let Pair {
        root,
        provider,
        consumer,
        ..
    } = Pair::admit_with_resources(ResourceConfig {
        replacement: Some(Vec::new()),
        tcp_direct_disabled: true,
        ..ResourceConfig::default()
    })
    .await;
    let provider_id = provider.address().id;
    let consumer_id = consumer.address().id;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    let provider = NativeClient::open(root.path().join("provider"), lan)
        .await
        .unwrap();
    let consumer_path = root.path().join("consumer");
    let consumer = NativeClient::open(&consumer_path, lan).await.unwrap();
    let addresses = provider.address();
    assert_eq!(addresses.id, provider_id);
    assert_eq!(consumer.address().id, consumer_id);
    let ipv4 = addresses
        .ip_addrs()
        .copied()
        .find(|address| address.ip() == std::net::IpAddr::V4(lan))
        .unwrap();
    println!("redial-fixture lan-ipv4");
    first_pong(
        &consumer,
        iroh::EndpointAddr::new(provider_id).with_ip_addr(ipv4),
        iroh::TransportAddr::Ip(ipv4),
    )
    .await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

#[tokio::test]
async fn file_stop_causes_are_visible_without_ending_the_member_session() {
    use miopunch_native_probe::file_transfer::{FileError, FileState};
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let inbox = pair.root.path().join("stop-inbox");
    let source = pair.root.path().join("stop-source");
    std::fs::File::create(&source)
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    for cause in [
        FileError::Cancelled,
        FileError::ServiceDisabled,
        FileError::AccessRevoked,
    ] {
        pair.provider.enable_files(&inbox).await.unwrap();
        pair.consumer
            .sync_services(pair.target.clone())
            .await
            .unwrap();
        let before = pair.consumer.ping(pair.target.clone()).await.unwrap();
        let id = pair
            .consumer
            .send_file(pair.target.clone(), &source)
            .await
            .unwrap();
        timeout(Duration::from_secs(30), async {
            loop {
                let status = pair.provider.file_tasks().into_iter().find(|s| s.id == id);
                if status.is_some_and(|s| s.bytes > 0 && !s.state.terminal()) {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("actual file bytes precede the stop request");
        match cause {
            FileError::Cancelled => {
                pair.provider.cancel_file(&id).unwrap();
            }
            FileError::ServiceDisabled => {
                pair.provider.disable_files().await.unwrap();
            }
            FileError::AccessRevoked => {
                let provider = pair.provider.status().await.node.node_id;
                pair.provider
                    .set_service_rule(
                        provider,
                        Service::Files,
                        None,
                        ServiceRule {
                            members: false,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let statuses = timeout(Duration::from_secs(10), async {
            loop {
                let send = pair
                    .consumer
                    .file_tasks()
                    .into_iter()
                    .find(|s| s.id == id)
                    .unwrap();
                let receive = pair
                    .provider
                    .file_tasks()
                    .into_iter()
                    .find(|s| s.id == id)
                    .unwrap();
                if send.state.terminal() && receive.state.terminal() {
                    break [send, receive];
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both file owners settle");
        for status in &statuses {
            assert_eq!(status.error, Some(cause));
            assert_eq!(
                status.state,
                if cause == FileError::Cancelled {
                    FileState::Cancelled
                } else {
                    FileState::Failed
                }
            );
        }
        assert_eq!(statuses[0].attempts, 1, "explicit stops do not retry");
        let after = pair.consumer.ping(pair.target.clone()).await.unwrap();
        assert_eq!(after["reply"], "PONG");
        assert_eq!(
            before["transport"]["connection"],
            after["transport"]["connection"]
        );
        if cause == FileError::Cancelled {
            pair.provider.disable_files().await.unwrap();
        }
    }
    pair.consumer.close().await.unwrap();
    pair.provider.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn public_native_file_and_ping_share_the_admitted_member_connection() {
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let Pair {
        root,
        provider,
        consumer,
        target,
    } = pair;
    let inbox = root.path().join("inbox");
    provider.enable_files(&inbox).await.unwrap();
    consumer.sync_services(target.clone()).await.unwrap();
    let source = root.path().join("member-file.bin");
    let bytes = b"independent member file\0\xff";
    std::fs::write(&source, bytes).unwrap();
    let selection = miopunch_native_probe::native_client::FileSelection::open(&source)
        .await
        .unwrap();
    std::fs::rename(&source, root.path().join("selected-object.bin")).unwrap();
    std::fs::write(&source, b"different contents at the original path").unwrap();
    assert_eq!(consumer.file_targets().await.unwrap(), [target.id]);
    let (replies, file) = tokio::time::timeout(Duration::from_secs(20), async {
        let (first, task) = tokio::join!(
            consumer.ping(target.clone()),
            consumer.send_selected_file(target.id, selection)
        );
        let task = task.unwrap();
        let status = loop {
            let found = consumer
                .file_tasks()
                .into_iter()
                .find(|status| status.id == task)
                .unwrap();
            if found.state.terminal() {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let second = consumer.ping(target).await.unwrap();
        ([first.unwrap(), second], status)
    })
    .await
    .unwrap();
    let receive = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = received_file_status(&provider, &file.id)
                && status.state.terminal()
            {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("receiver task completes");
    assert_eq!(receive.receipt, file.receipt);
    assert_eq!(
        receive.local_path,
        Some(inbox.canonicalize().unwrap().join("member-file.bin"))
    );
    assert_eq!(file.local_path, None);
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    relay.shutdown().await.unwrap();
    for reply in &replies {
        assert_eq!(reply["reply"], "PONG");
        assert!(reply["transport"]["connection"].is_u64());
    }
    assert_eq!(
        replies[0]["transport"]["connection"],
        replies[1]["transport"]["connection"]
    );
    let receipt = file.receipt.expect("real file transfer completes");
    assert_eq!(receipt.saved_name, "member-file.bin");
    assert_eq!(
        std::fs::read(inbox.join(receipt.saved_name)).unwrap(),
        bytes
    );
    assert_eq!(
        file.transport.unwrap()["connection"],
        replies[0]["transport"]["connection"]
    );
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn lookup_after_lost_file_reply_reuses_actual_collision_name() {
    use miopunch_native_probe::file_transfer::{FileOffer, FileReceipt, FileState};
    use sha2::{Digest, Sha256};

    async fn lookup(consumer: &NativeClient, target: iroh::EndpointAddr, offer: &FileOffer) -> FileReceipt {
        let mut stream = consumer.test_file_records(target).await.unwrap();
        let request = serde_json::json!({"type":"check_result", "offer":offer});
        stream.write_chunk(&serde_json::to_vec(&request).unwrap()).await.unwrap();
        stream.finish().unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&stream.read_chunk().await.unwrap()).unwrap();
        assert_eq!(reply["type"], "saved");
        serde_json::from_value(reply["receipt"].clone()).unwrap()
    }

    let relay = relay().await;
    let Pair { root, provider, consumer, target } = Pair::admit(relay.http_url().unwrap()).await;
    let inbox = root.path().join("inbox");
    provider.enable_files(&inbox).await.unwrap();
    consumer.sync_services(target.clone()).await.unwrap();
    std::fs::write(inbox.join("报价单.pdf"), b"original").unwrap();

    let bytes = b"second copy";
    let offer = FileOffer {
        selected_destination: false,
        tree_entries: None,
        id: "92".repeat(16),
        name: "报价单.pdf".into(),
        size: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
    };
    timeout(Duration::from_secs(30), async {
        let mut stream = consumer.test_file_records(target.clone()).await.unwrap();
        stream.write_chunk(&serde_json::to_vec(&offer).unwrap()).await.unwrap();
        assert_eq!(stream.read_chunk().await.unwrap(), br#"{"type":"ready","offset":0}"#);
        stream.write_chunk(bytes).await.unwrap();
        stream.write_chunk(&[]).await.unwrap();
        stream.finish().unwrap();
        wait_until(|| received_file_status(&provider, &offer.id)
            .is_some_and(|s| s.state == FileState::Complete)).await;
        drop(stream); // Discard the first application's receipt; do not make a new offer.
        let receipt = lookup(&consumer, target.clone(), &offer).await;
        let saved = received_file_status(&provider, &offer.id).unwrap();
        assert_eq!(receipt.saved_name, "报价单 (2).pdf");
        assert_eq!(saved.attempts, 1);
        assert_eq!(saved.receipt, Some(receipt));

        let unbound = FileOffer {
            selected_destination: true,
            id: "94".repeat(16),
            name: "unclaimed-drop.txt".into(),
            ..offer.clone()
        };
        let mut stream = consumer.test_file_records(target.clone()).await.unwrap();
        stream.write_chunk(&serde_json::to_vec(&unbound).unwrap()).await.unwrap();
        stream.finish().unwrap();
        let rejection: serde_json::Value = serde_json::from_slice(&stream.read_chunk().await.unwrap()).unwrap();
        assert_eq!(rejection, serde_json::json!({"type":"failed", "reason":"rejected"}));
        assert!(!inbox.join("unclaimed-drop.txt").exists());

        let directory = FileOffer {
            selected_destination: false,
            tree_entries: Some(0),
            id: "93".repeat(16),
            name: "空根".into(),
            size: 0,
            sha256: hex::encode(Sha256::digest([])),
        };
        let mut stream = consumer.test_file_records(target.clone()).await.unwrap();
        stream.write_chunk(&serde_json::to_vec(&directory).unwrap()).await.unwrap();
        let ready: serde_json::Value = serde_json::from_slice(&stream.read_chunk().await.unwrap()).unwrap();
        assert_eq!(ready, serde_json::json!({"type":"tree_ready","next":1,"offset":0,"received":0}));
        stream.write_chunk(&[]).await.unwrap();
        stream.finish().unwrap();
        wait_until(|| received_file_status(&provider, &directory.id)
            .is_some_and(|s| s.state == FileState::Complete)).await;
        drop(stream);
        let receipt = lookup(&consumer, target, &directory).await;
        let saved = received_file_status(&provider, &directory.id).unwrap();
        assert_eq!(receipt.id, directory.id);
        assert_eq!(receipt.saved_name, directory.name);
        assert_eq!(saved.attempts, 1);
        assert_eq!(saved.receipt, Some(receipt));
        assert!(inbox.join(directory.name).is_dir());
    }).await.unwrap();
    assert_eq!(std::fs::read(inbox.join("报价单.pdf")).unwrap(), b"original");
    assert_eq!(std::fs::read(inbox.join("报价单 (2).pdf")).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 3);
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn slow_terminal_contact_does_not_block_another_peers_healthy_terminal() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalProvider, TerminalRequest};

    let relay = relay().await;
    let url = relay.http_url().unwrap();
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&url)],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    resources.maintenance.standby_member_limit = Some(0);
    let Pair { root, provider, consumer, .. } = Pair::admit_with_resources(resources.clone()).await;
    let healthy = iroh::EndpointAddr::new(provider.address().id).with_relay_url(url.clone());
    provider.enable_terminal(TerminalProvider {
        directory: root.path().join("healthy-terminal").to_str().unwrap().into(),
        distribution: None,
    }).await.unwrap();
    let invitation = provider.issue_precode(service_policy::now() + 300, Some(1)).await.unwrap();
    let offline = NativeClient::join_with_resources(
        root.path().join("offline-terminal"), &invitation, Ipv4Addr::LOCALHOST, resources,
    ).await.unwrap();
    assert_eq!(offline.request_admission(&invitation).await.unwrap(), AdmissionStage::Complete);
    offline.enable_terminal(TerminalProvider {
        directory: root.path().join("offline-workspaces").to_str().unwrap().into(),
        distribution: None,
    }).await.unwrap();
    offline.sync_services(healthy.clone()).await.unwrap();
    consumer.sync_services(healthy.clone()).await.unwrap();
    let offline_peer = offline.address().id;
    offline.close().await.unwrap();

    let workspace = consumer.request_terminal(healthy.clone(), TerminalRequest::Create)
        .await.unwrap()["workspace"].as_str().unwrap().to_owned();
    let first = consumer.attach_terminal(healthy.clone(), workspace.clone(), 80, 24)
        .await.unwrap()["id"].as_str().unwrap().to_owned();
    consumer.send_terminal(&first, TerminalInput::Bytes {
        data: b"stty -echo; printf 'ISOLATED_'; printf 'FIRST\\n'\n".to_vec(),
    }).await.unwrap();
    terminal_literal(&consumer, &first, b"ISOLATED_FIRST").await;
    let original = consumer.test_member_connection(healthy.id).await.unwrap().stable_id() as u64;

    let mut blocked = Box::pin(consumer.request_terminal(
        iroh::EndpointAddr::new(offline_peer).with_relay_url(url), TerminalRequest::List,
    ));
    timeout(IO, async {
        tokio::select! {
            _ = async {
                while !consumer.test_member_dial_pending(offline_peer) {
                    sleep(Duration::from_millis(1)).await;
                }
            } => {},
            result = &mut blocked => panic!("A should still be dialing: {result:?}"),
        }
    }).await.expect("A's actual terminal dial started");
    let (listed, second) = timeout(IO, async {
        tokio::select! {
            result = async { tokio::join!(
                consumer.request_terminal(healthy.clone(), TerminalRequest::List),
                consumer.attach_terminal(healthy.clone(), workspace.clone(), 80, 24),
            ) } => result,
            result = &mut blocked => panic!("B must finish while A is still dialing: {result:?}"),
        }
    }).await.expect("B's list and attachment cannot queue behind A's dial");
    assert!(listed.unwrap()["workspaces"].as_array().unwrap().iter().any(|id| id == &workspace));
    let second = second.unwrap()["id"].as_str().unwrap().to_owned();
    assert!(consumer.test_member_dial_pending(offline_peer));
    let status = consumer.terminal_status();
    for id in [&first, &second] {
        let flow = status["operations"].as_array().unwrap().iter().find(|flow| flow["id"] == *id).unwrap();
        assert_eq!(flow["transport"]["connection"], original);
    }
    drop(blocked);
    timeout(IO, async {
        while consumer.test_member_dial_pending(offline_peer) {
            sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("cancelling A releases its pending member dial");
    consumer.send_terminal(&second, TerminalInput::Bytes {
        data: b"printf 'ISOLATED_'; printf 'AFTER_CANCEL\\n'\n".to_vec(),
    }).await.unwrap();
    terminal_literal(&consumer, &first, b"ISOLATED_AFTER_CANCEL").await;
    terminal_literal(&consumer, &second, b"ISOLATED_AFTER_CANCEL").await;
    assert_eq!(consumer.test_member_connection(healthy.id).await.unwrap().stable_id() as u64, original);
    for id in [&first, &second] {
        assert_eq!(consumer.detach_terminal(id).await.unwrap()["failed"], false);
    }
    consumer.request_terminal(healthy, TerminalRequest::End { workspace }).await.unwrap();
    assert_eq!(consumer.terminal_status()["active_operations"], 0);
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    relay.shutdown().await.unwrap();
    eprintln!("offline A terminal dial isolated; concurrent B list/attach share member={original}; A cancellation leaves both B attachments live");
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn slow_web_contact_leaves_healthy_http_and_websocket_available() {
    use futures_util::{SinkExt, StreamExt};
    use miopunch_native_probe::web::WebRequest;

    let relay = relay().await;
    let url = relay.http_url().unwrap();
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1, resources: vec![relay_resource(&url)],
    });
    config.udp_direct_disabled = true;
    config.tcp_direct_disabled = true;
    config.maintenance.standby_member_limit = Some(0);
    let pair = Pair::admit_with_resources(config.clone()).await;
    let healthy = iroh::EndpointAddr::new(pair.provider.address().id).with_relay_url(url.clone());
    let invite = pair.provider.issue_precode(service_policy::now() + 300, Some(1)).await.unwrap();
    let offline = NativeClient::join_with_resources(pair.root.path().join("offline-web"), &invite,
        Ipv4Addr::LOCALHOST, config).await.unwrap();
    assert_eq!(offline.request_admission(&invite).await.unwrap(), AdmissionStage::Complete);
    let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let http_url = format!("http://{}", http.local_addr().unwrap());
    let socket_url = format!("ws://{}", socket.local_addr().unwrap());
    let origins = vec![http_url.clone(), socket_url.replacen("ws:", "http:", 1)];
    offline.enable_web(origins.clone(), vec![]).await.unwrap();
    pair.provider.enable_web(origins, vec![]).await.unwrap();
    offline.sync_services(healthy.clone()).await.unwrap();
    pair.consumer.sync_services(healthy.clone()).await.unwrap();
    let offline_peer = offline.address().id;
    offline.close().await.unwrap();
    let request = WebRequest { url: http_url, method: "GET".into(), headers: vec![], body: vec![] };
    // A live request keeps B's original member connection in use with standby disabled.
    let held = pair.consumer.begin_web_request(healthy.clone(), request.clone()).await.unwrap();
    let (mut held_http, _) = timeout(IO, http.accept()).await.unwrap().unwrap();
    let mut first_head = [0; 1024];
    assert!(held_http.read(&mut first_head).await.unwrap() > 0);
    let original = pair.consumer.test_member_connection(healthy.id).await.unwrap().stable_id();
    let mut pending = Box::pin(pair.consumer.request_web(
        iroh::EndpointAddr::new(offline_peer).with_relay_url(url), request.clone()));
    timeout(IO, async {
        tokio::select! {
            _ = async { while !pair.consumer.test_member_dial_pending(offline_peer) { sleep(Duration::from_millis(1)).await; } } => {},
            _ = &mut pending => panic!("offline Web contact ended before isolation check"),
        }
    }).await.unwrap();

    let http_target = async {
        let (mut stream, _) = http.accept().await.unwrap();
        let mut head = [0; 1024];
        assert!(stream.read(&mut head).await.unwrap() > 0);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK").await.unwrap();
    };
    let socket_target = async {
        let (stream, _) = socket.accept().await.unwrap();
        let (_, mut websocket) = tokio_websockets::ServerBuilder::new().accept(stream).await.unwrap();
        websocket.send(tokio_websockets::Message::text("healthy")).await.unwrap();
        assert!(websocket.next().await.unwrap().unwrap().is_close());
        websocket.flush().await.unwrap();
    };
    let client = async {
        let response = pair.consumer.request_web(healthy.clone(), request).await.unwrap();
        assert_eq!(response.body, b"OK");
        let opened = pair.consumer.open_web_socket(healthy.clone(), socket_url, vec![]).await.unwrap();
        let id = opened["id"].as_str().unwrap();
        assert_eq!(pair.consumer.read_web_socket(id, IO).await.unwrap()["message"]["text"], "healthy");
        assert!(pair.consumer.test_member_dial_pending(offline_peer));
        assert_eq!(pair.consumer.test_member_connection(healthy.id).await.unwrap().stable_id(), original);
        pair.consumer.close_web_socket(id).await.unwrap();
    };
    timeout(Duration::from_secs(12), async {
        tokio::select! {
            _ = async { tokio::join!(client, http_target, socket_target); } => {},
            _ = &mut pending => panic!("healthy Web traffic must finish during the offline dial"),
        }
    }).await.unwrap();
    drop(pending);
    pair.consumer.cancel_web_request(held["id"].as_str().unwrap()).await.unwrap();
    drop(held_http);
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn slow_file_contact_does_not_block_another_peers_healthy_member_session() {
    let relay = relay().await;
    let url = relay.http_url().unwrap();
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&url)],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    // A's pending dial below must be the new file operation, rather than a
    // background standby contact. B remains active through a real TCP stream.
    resources.maintenance.standby_member_limit = Some(0);
    let Pair {
        root,
        provider,
        consumer,
        ..
    } = Pair::admit_with_resources(resources.clone()).await;
    let healthy = iroh::EndpointAddr::new(provider.address().id).with_relay_url(url.clone());
    let invitation = provider
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let offline = NativeClient::join_with_resources(
        root.path().join("offline"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    assert_eq!(
        offline.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    let offline_peer = offline.address().id;
    offline
        .enable_files(root.path().join("offline-inbox"))
        .await
        .unwrap();
    offline.sync_services(healthy.clone()).await.unwrap();
    let inbox = root.path().join("healthy-inbox");
    provider.enable_files(&inbox).await.unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let local_target = listener.local_addr().unwrap();
    provider
        .enable_forwarding(Protocol::Tcp, vec![local_target])
        .await
        .unwrap();
    consumer.sync_services(healthy.clone()).await.unwrap();
    offline.close().await.unwrap();

    let mut held = Box::pin(consumer.forward_exchange(
        healthy.clone(),
        Protocol::Tcp,
        local_target,
        b"hold",
        4,
    ));
    let (mut socket, _) = timeout(Duration::from_secs(20), async {
        tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            result = &mut held => panic!("the held target has not replied: {result:?}"),
        }
    })
    .await
    .unwrap();
    let mut marker = [0; 4];
    timeout(IO, async {
        tokio::select! {
            read = socket.read_exact(&mut marker) => { read.unwrap(); },
            result = &mut held => panic!("the held target has not replied: {result:?}"),
        }
    })
    .await
    .unwrap();
    assert_eq!(&marker, b"hold");
    let original = consumer
        .test_member_connection(healthy.id)
        .await
        .unwrap()
        .stable_id() as u64;
    assert!(!consumer.test_member_dial_pending(offline_peer));

    let path = root.path().join("independent.bin");
    let bytes = vec![0x93; 256 * 1024];
    std::fs::write(&path, &bytes).unwrap();
    let blocked = consumer
        .send_file(
            iroh::EndpointAddr::new(offline_peer).with_relay_url(url),
            &path,
        )
        .await
        .unwrap();
    timeout(IO, async {
        while !consumer.test_member_dial_pending(offline_peer) {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("A's actual file dial has started");
    let task = consumer.send_file(healthy.clone(), &path).await.unwrap();
    let completed = timeout(IO, async {
        loop {
            let status = consumer
                .file_tasks()
                .into_iter()
                .find(|status| status.id == task)
                .unwrap();
            if status.state.terminal() {
                break status;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("B sends bytes while A's file dial is still pending");
    assert!(
        consumer.test_member_dial_pending(offline_peer),
        "B did not wait for A's setup budget"
    );
    let receipt = completed.receipt.as_ref().expect("B's real saved receipt");
    assert_eq!(completed.bytes, bytes.len() as u64);
    assert_eq!(
        completed.transport.as_ref().unwrap()["connection"],
        original
    );
    assert_eq!(
        std::fs::read(inbox.join(&receipt.saved_name)).unwrap(),
        bytes
    );
    let received = provider
        .file_tasks()
        .into_iter()
        .find(|status| status.id == task)
        .unwrap();
    assert_eq!(received.receipt.as_ref(), Some(receipt));
    assert_eq!(received.bytes, bytes.len() as u64);

    assert!(consumer.cancel_file(&blocked).unwrap());
    timeout(IO, async {
        loop {
            let status = consumer
                .file_tasks()
                .into_iter()
                .find(|status| status.id == blocked)
                .unwrap();
            if status.state.terminal() && !consumer.test_member_dial_pending(offline_peer) {
                assert_eq!(
                    status.state,
                    miopunch_native_probe::file_transfer::FileState::Cancelled
                );
                assert_eq!(status.bytes, 0);
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelling A releases its shared pending dial");
    socket.write_all(b"done").await.unwrap();
    assert_eq!(timeout(IO, &mut held).await.unwrap().unwrap(), b"done");
    drop(held);
    eprintln!(
        "offline file dial isolated; B saved {} bytes on original member={original}; A cancellation released setup",
        completed.bytes
    );
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn file_resume_keeps_its_bound_directory_after_the_default_changes() {
    use miopunch_native_probe::{
        file_transfer::{FileFuture, FileSource, FileState},
        native_client::FileReceiveFolder,
    };
    use tokio_util::sync::CancellationToken;

    struct PausedFile {
        bytes: Vec<u8>,
        initial_read_done: bool,
        release: CancellationToken,
    }

    impl FileSource for PausedFile {
        fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
            Box::pin(async move {
                let offset = offset as usize;
                let end = offset + length;
                // The first full read prepares the offer. Let actual transfer
                // start, then hold it halfway through the setting change.
                if self.initial_read_done && offset >= self.bytes.len() / 2 {
                    self.release.cancelled().await;
                }
                self.initial_read_done |= end == self.bytes.len();
                Ok(self.bytes[offset..end].to_vec())
            })
        }
    }

    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let inbox = pair.root.path().join("resume-inbox");
    let next_inbox = pair.root.path().join("next-inbox");
    std::fs::create_dir(&inbox).unwrap();
    std::fs::create_dir(&next_inbox).unwrap();
    let original = FileReceiveFolder::ChosenDirectory(inbox.clone());
    let updated = FileReceiveFolder::ChosenDirectory(next_inbox.clone());
    pair.provider
        .set_file_receive_folder(original.clone())
        .await
        .unwrap();
    assert!(!pair.provider.files_enabled());
    pair.provider.enable_preferred_files().await.unwrap();
    pair.consumer
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    let bytes: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let release = CancellationToken::new();
    let id = pair
        .consumer
        .start_file(
            pair.target.id,
            "resume-source.bin".into(),
            bytes.len() as u64,
            PausedFile { bytes: bytes.clone(), initial_read_done: false, release: release.clone() },
        )
        .await
        .unwrap();
    let partial = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(status) = pair
                .provider
                .file_tasks()
                .into_iter()
                .find(|status| status.id == id && status.bytes >= status.size / 2)
            {
                break status;
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(partial.bytes < partial.size);
    assert!(pair.provider.saved_file_path(&id).await.is_err());
    assert!(pair.provider
        .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(pair.root.path().join("card")))
        .await
        .is_err());
    assert_eq!(
        pair.provider.file_receive_folder().unwrap(),
        (original, inbox.canonicalize().unwrap())
    );
    pair.provider
        .set_file_receive_folder(updated.clone())
        .await
        .unwrap();
    assert!(pair.provider.files_enabled());
    pair.consumer.disconnect_file(&id).unwrap();
    release.cancel();
    let sent = timeout(Duration::from_secs(60), async {
        loop {
            let status = pair
                .consumer
                .file_tasks()
                .into_iter()
                .find(|status| status.id == id)
                .unwrap();
            if status.state.terminal() {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(sent.attempts, 1, "{sent:?}");
    assert_eq!(sent.resumed_bytes, 0, "no new file request");
    let received = pair
        .provider
        .file_tasks()
        .into_iter()
        .find(|status| status.id == id)
        .unwrap();
    let receipt = sent
        .receipt
        .as_ref()
        .expect("file service returns its saved receipt");
    assert_eq!(Some(receipt), received.receipt.as_ref());
    assert_eq!(received.attempts, 1);
    assert_eq!(received.resumed_bytes, 0);
    let (a, b) = (sent.transport.as_ref().unwrap(), received.transport.as_ref().unwrap());
    assert_eq!(a["channel_id"], b["channel_id"]);
    assert!(a["channel_carrier_replacements"].as_u64().unwrap() >= 1);
    assert!(b["channel_carrier_replacements"].as_u64().unwrap() >= 1);
    let saved = pair.provider.saved_file_path(&id).await.unwrap();
    assert_eq!(saved, inbox.canonicalize().unwrap().join(&receipt.saved_name));
    assert!(pair.consumer.saved_file_path(&id).await.is_err());
    assert_eq!(
        std::fs::read(inbox.join(&receipt.saved_name)).unwrap(),
        bytes
    );
    eprintln!(
        "file partial={} channel_carrier_replacements={} attempts={} matching_saved_receipt=true",
        partial.bytes, a["channel_carrier_replacements"], sent.attempts
    );

    let next_file = pair.root.path().join("next-file.txt");
    std::fs::write(&next_file, b"new directory").unwrap();
    let next_id = pair.consumer
        .send_file(pair.target.clone(), next_file)
        .await
        .unwrap();
    let next_saved = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(status) = received_file_status(&pair.provider, &next_id)
                && status.state.terminal()
            {
                assert_eq!(status.state, FileState::Complete);
                break pair.provider.saved_file_path(&next_id).await.unwrap();
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        next_saved,
        next_inbox.canonicalize().unwrap().join("next-file.txt")
    );
    assert_eq!(std::fs::read(&next_saved).unwrap(), b"new directory");
    assert!(!inbox.join("next-file.txt").exists());
    let tree = pair.root.path().join("资料");
    std::fs::create_dir_all(tree.join("空目录")).unwrap();
    std::fs::write(tree.join("notes.txt"), b"tree in new directory").unwrap();
    let selection = miopunch_native_probe::native_client::OwnedFileSelection::open(vec![tree])
        .await
        .unwrap();
    let group = pair.consumer.submit_share(pair.target.id, selection).await.unwrap();
    let share = pair.consumer.file_shares().into_iter()
        .find(|share| share.id == group).unwrap();
    let tree_id = &share.items[0].task_id;
    wait_until(|| {
        received_file_status(&pair.provider, tree_id)
            .is_some_and(|task| task.state == FileState::Complete)
    }).await;
    let tree_path = pair.provider.saved_file_path(tree_id).await.unwrap();
    assert_eq!(tree_path, next_inbox.canonicalize().unwrap().join("资料"));
    assert!(tree_path.join("空目录").is_dir());
    assert_eq!(std::fs::read(tree_path.join("notes.txt")).unwrap(), b"tree in new directory");
    assert!(!inbox.join("资料").exists());
    std::fs::remove_file(saved).unwrap();
    assert!(pair.provider.saved_file_path(&id).await.is_err());

    pair.consumer.close().await.unwrap();
    pair.provider.close().await.unwrap();
    let reopened = NativeClient::open(pair.root.path().join("provider"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert_eq!(reopened.file_receive_folder().unwrap(), (updated, next_inbox));
    assert!(!reopened.files_enabled());
    reopened.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn udp_keeps_datagram_boundaries_and_discards_only_an_oversized_datagram() {
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let target = UdpSocket::bind("[::1]:0").await.unwrap();
    let client = UdpSocket::bind("[::1]:0").await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider.enable_forwarding(Protocol::Udp, vec![destination]).await.unwrap();
    pair.consumer.sync_services(pair.target.clone()).await.unwrap();
    let listener = pair.consumer.start_forwarding(pair.target.clone(), Protocol::Udp, destination, "[::1]:0".parse().unwrap()).await.unwrap();
    let listen: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
    timeout(IO, async {
        let oversized = vec![77; 65508];
        // IPv6 legally carries this host datagram, unlike IPv4. Establish the
        // OS premise independently before checking the forwarding wire bound.
        client.send_to(&oversized, destination).await.unwrap();
        let mut buffer = vec![0; 65536];
        let (count, _) = target.recv_from(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..count], oversized);
        client.send_to(&oversized, listen).await.unwrap();
        wait_until(|| pair.consumer.forwarding_status()["listeners"][0]["counters"]["dropped_datagrams"] == 1).await;
        assert!(timeout(Duration::from_millis(100), target.recv_from(&mut buffer)).await.is_err());
        for length in [0, 17, 65000, 65507] {
            let payload: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
            client.send_to(&payload, listen).await.unwrap();
            let (count, source) = target.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..count], payload);
            if length == 17 {
                target.send_to(&oversized, source).await.unwrap();
                wait_until(|| flow(&pair.provider, Protocol::Udp)["dropped_datagrams"] == 1).await;
                assert!(timeout(Duration::from_millis(100), client.recv_from(&mut buffer)).await.is_err());
            }
            target.send_to(&payload, source).await.unwrap();
            let (count, _) = client.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..count], payload);
        }
    }).await.expect("UDP drops one host datagram and continues with whole datagrams");
    eprintln!("MIO171 IPv6 UDP lengths=0,17,65000,65507 exact; oversized=65508 discarded once in both directions");
    pair.close().await;
    relay.shutdown().await.unwrap();
}

fn flow(client: &NativeClient, protocol: Protocol) -> serde_json::Value {
    let status = client.forwarding_status();
    status["flows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|flow| flow["protocol"] == serde_json::to_value(protocol).unwrap())
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

async fn tcp_round_trip(client: &mut TcpStream, target: &mut TcpStream, bytes: &[u8]) {
    client.write_all(bytes).await.unwrap();
    let mut received = vec![0; bytes.len()];
    timeout(IO, target.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, bytes);
    target.write_all(b"reply over TCP").await.unwrap();
    let mut reply = [0; 14];
    timeout(IO, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"reply over TCP");
}

async fn udp_round_trip(socket: &UdpSocket, target: &UdpSocket, destination: SocketAddr) {
    let bytes = b"original UDP datagram";
    socket.send_to(bytes, destination).await.unwrap();
    let mut data = [0; 64];
    let (count, source) = timeout(IO, target.recv_from(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..count], bytes);
    target.send_to(b"reply over UDP", source).await.unwrap();
    let (count, _) = timeout(IO, socket.recv_from(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..count], b"reply over UDP");
}

async fn wait_until(mut check: impl FnMut() -> bool) {
    timeout(IO, async {
        while !check() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ordinary_service_close_and_revocation_are_scoped_until_membership_ends() {
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let Pair {
        provider,
        consumer,
        target,
        ..
    } = &pair;
    let tcp_target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let udp_target = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let tcp_address = tcp_target.local_addr().unwrap();
    let udp_address = udp_target.local_addr().unwrap();
    provider
        .enable_forwarding(Protocol::Tcp, vec![tcp_address])
        .await
        .unwrap();
    provider
        .enable_forwarding(Protocol::Udp, vec![udp_address])
        .await
        .unwrap();
    consumer.sync_services(target.clone()).await.unwrap();

    let (tcp, udp) = tokio::join!(
        consumer.start_forwarding(
            target.clone(),
            Protocol::Tcp,
            tcp_address,
            (Ipv4Addr::LOCALHOST, 0).into()
        ),
        consumer.start_forwarding(
            target.clone(),
            Protocol::Udp,
            udp_address,
            (Ipv4Addr::LOCALHOST, 0).into()
        ),
    );
    let tcp: SocketAddr = serde_json::from_value(tcp.unwrap()["listen"].clone()).unwrap();
    let udp: SocketAddr = serde_json::from_value(udp.unwrap()["listen"].clone()).unwrap();
    let mut client_socket = TcpStream::connect(tcp).await.unwrap();
    let udp_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let (accepted, ()) = tokio::join!(
        timeout(IO, tcp_target.accept()),
        udp_round_trip(&udp_socket, &udp_target, udp),
    );
    let (mut target_socket, _) = accepted.unwrap().unwrap();
    tcp_round_trip(
        &mut client_socket,
        &mut target_socket,
        b"two services are active",
    )
    .await;
    let client_transport = flow(consumer, Protocol::Tcp)["transport"].clone();
    let server_transport = flow(provider, Protocol::Tcp)["transport"].clone();
    for (endpoint, tcp) in [(consumer, &client_transport), (provider, &server_transport)] {
        let udp = &flow(endpoint, Protocol::Udp)["transport"];
        assert!(tcp["connection"].is_u64());
        assert_eq!(tcp["connection"], udp["connection"]);
        assert_ne!(tcp["stream"], udp["stream"]);
    }

    let id = flow(consumer, Protocol::Udp)["id"]
        .as_str()
        .unwrap()
        .to_owned();
    consumer.cancel_forwarding_flow(&id).await.unwrap();
    wait_until(|| flow(provider, Protocol::Udp).is_null()).await;
    tcp_round_trip(
        &mut client_socket,
        &mut target_socket,
        b"TCP stays after UDP close",
    )
    .await;
    let next_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    udp_round_trip(&next_udp, &udp_target, udp).await;

    let provider_id = provider.status().await.node.node_id;
    provider
        .set_service_rule(
            provider_id,
            Service::UdpForward,
            None,
            ServiceRule {
                members: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_until(|| {
        flow(provider, Protocol::Udp).is_null() && flow(consumer, Protocol::Udp).is_null()
    })
    .await;
    assert!(
        timeout(
            IO,
            consumer.forward_exchange(target.clone(), Protocol::Udp, udp_address, b"denied", 1)
        )
        .await
        .expect("the provider promptly rejects a new unauthorized UDP stream")
        .is_err()
    );
    let mut denied = [0; 64];
    assert!(
        timeout(
            Duration::from_millis(150),
            udp_target.recv_from(&mut denied)
        )
        .await
        .is_err()
    );
    tcp_round_trip(
        &mut client_socket,
        &mut target_socket,
        b"TCP stays after UDP revoke",
    )
    .await;
    for (node, before) in [(consumer, &client_transport), (provider, &server_transport)] {
        let current = &flow(node, Protocol::Tcp)["transport"];
        assert_eq!(current["connection"], before["connection"]);
        assert_eq!(current["stream"], before["stream"]);
    }

    let peer = consumer.status().await.node.node_id;
    let proposal = provider
        .propose_device_operation(DeviceAction::RemoveMember, peer)
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    let executed = provider
        .execute_device_operation(operation.id)
        .await
        .unwrap();
    assert_eq!(executed["effective_locally"], true);
    let mut byte = [0];
    assert_eq!(
        timeout(IO, client_socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        timeout(IO, target_socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(
        timeout(IO, consumer.ping(target.clone()))
            .await
            .expect("revoked member redial is rejected")
            .is_err()
    );
    eprintln!(
        "MIO145 lifecycle client_connection={} provider_connection={} udp_revoked=true tcp_survived=true member_redial_denied=true",
        client_transport["connection"], server_transport["connection"]
    );
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_configured_mqtt_contact_qualifies_the_first_native_member_path() {
    let broker = relay_contact_broker::Broker::new().await;
    let (_root, provider, consumer, contact) = restricted_service_pair(
        format!("mqtt://{}/", broker.address),
        miopunch_native_probe::mqtt_transport::TRANSPORT_ID,
        true,
    )
    .await;
    verify_first_forward_reply(&provider, &consumer, contact).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    broker.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the UDP filter"]
async fn native_tcp_channel_keeps_quic_and_stream_when_only_udp_path_is_cut() {
    let relay = relay().await;
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&relay.http_url().unwrap())],
    });
    config.maintenance.standby_member_limit = Some(0);
    let pair = Pair::admit_with_resources(config).await;
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider
        .enable_forwarding(Protocol::Tcp, vec![destination])
        .await
        .unwrap();
    pair.consumer
        .sync_services(pair.provider.address())
        .await
        .unwrap();
    let mut direct = pair.provider.address();
    direct
        .addrs
        .retain(|route| matches!(route, iroh::TransportAddr::Ip(_)));
    assert!(!direct.addrs.is_empty(), "provider advertises UDP address");
    let listener = pair
        .consumer
        .start_forwarding(
            direct,
            Protocol::Tcp,
            destination,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let address: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
    let mut sender = TcpStream::connect(address).await.unwrap();
    let (mut receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut sender, &mut receiver, 1).await;
    let original = pair
        .consumer
        .test_member_connection(pair.provider.address().id)
        .await
        .unwrap();
    assert!(original.initial_data_path().is_ip());
    pair.consumer
        .ping(
            iroh::EndpointAddr::new(pair.provider.address().id)
                .with_relay_url(relay.http_url().unwrap()),
        )
        .await
        .unwrap();
    wait_until(|| {
        original
            .paths()
            .iter()
            .any(|path| path.is_relay() && path.stats().acknowledgment.is_some())
    })
    .await;
    let udp_frames = original
        .paths()
        .iter()
        .find(|path| path.is_ip())
        .unwrap()
        .stats()
        .frame_tx
        .stream;
    sequence_reply(&mut sender, &mut receiver, 11).await;
    assert!(
        original
            .paths()
            .iter()
            .find(|path| path.is_ip())
            .unwrap()
            .stats()
            .frame_tx
            .stream
            > udp_frames,
        "the pre-fault business uses UDP"
    );
    let before = flow(&pair.consumer, Protocol::Tcp);
    let iroh::TransportAddr::Ip(address) = original.initial_data_path() else {
        unreachable!()
    };
    let fault_filter = PortBlackhole(address.port().to_string(), "udp");
    let fault = Instant::now();
    fault_filter.apply("-I");
    wait_until(|| {
        original.paths().iter().any(|path| {
            path.is_relay()
                && path.is_selected()
                && path
                    .stats()
                    .acknowledgment
                    .is_some_and(|ack| ack.received_at >= fault.into_std())
        })
    })
    .await;
    sequence_reply(&mut sender, &mut receiver, 2).await;
    sequence_reply(&mut receiver, &mut sender, 3).await;
    let after = flow(&pair.consumer, Protocol::Tcp);
    assert_eq!(before["channel"], after["channel"]);
    assert_eq!(
        before["transport"]["connection"],
        after["transport"]["connection"]
    );
    assert_eq!(before["transport"]["stream"], after["transport"]["stream"]);
    assert!(fault_filter.dropped() > 0);
    eprintln!("MIO170 same carrier before={before} after={after}");
    pair.close().await;
    relay.shutdown().await.unwrap();
}

struct NativeStreamCut {
    pair: Pair,
    broker: relay_contact_broker::Broker,
    target: TcpListener,
    listener_id: String,
    sender: TcpStream,
    receiver: TcpStream,
    proxy: tokio_util::sync::CancellationToken,
    before: [serde_json::Value; 2],
    contact: [iroh::EndpointAddr; 2],
}

impl NativeStreamCut {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    fn block_direct_tcp(&self) -> [PortBlackhole; 2] {
        use miopunch_native_probe::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport};

        [&self.pair.consumer, &self.pair.provider].map(|node| {
            let port = node
                .address()
                .addrs
                .iter()
                .find_map(|route| match route {
                    iroh::TransportAddr::Custom(address) if address.id() == DATA_TRANSPORT_ID => {
                        Some(TcpTransport::socket_addr(address).unwrap().port())
                    }
                    _ => None,
                })
                .unwrap();
            PortBlackhole::new(port)
        })
    }

    async fn new() -> Self {
        Self::new_open(false).await
    }

    async fn new_open(pause_ready: bool) -> Self {
        Self::new_policy(pause_ready, Default::default()).await
    }

    async fn new_policy(pause_ready: bool, policy: miopunch_native_probe::forwarding::ChannelPolicy) -> Self {
        Self::new_configured(pause_ready, policy, |_| {}).await
    }

    async fn new_configured(
        pause_ready: bool,
        policy: miopunch_native_probe::forwarding::ChannelPolicy,
        configure_signaling: impl Fn(&mut ResourceConfig),
    ) -> Self {
        use miopunch_native_probe::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport};
        let broker = relay_contact_broker::Broker::new().await;
        let relay = relay().await;
        let Pair {
            root,
            provider,
            consumer,
            ..
        } = Pair::admit(relay.http_url().unwrap()).await;
        provider.close().await.unwrap();
        consumer.close().await.unwrap();
        relay.shutdown().await.unwrap();
        let mqtt = Resource {
            url: format!("mqtt://{}/", broker.address),
            uses: [ResourceUse::Signaling].into(),
            limitation: "owned restricted contact for path recovery".into(),
        };
        let configure = |resources: &mut ResourceConfig| {
            resources.defaults.resources = vec![mqtt.clone()];
            resources.business_channel = policy.clone();
            resources.tcp_direct_disabled = false;
            resources.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
            configure_signaling(resources);
        };
        let provider = reopen_with_resources(&root.path().join("provider"), configure).await;
        let [provider_route]: [String; 1] = broker.datagram_routes().try_into().unwrap();
        let consumer = reopen_with_resources(&root.path().join("consumer"), configure).await;
        let [consumer_route]: [String; 1] = broker
            .datagram_routes()
            .into_iter()
            .filter(|route| route != &provider_route)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let mut provider_contact = provider.invitation().await.unwrap().address().clone();
        use miopunch_native_probe::mqtt_datagram::{TRANSPORT_ID, address_for};
        provider_contact.addrs.retain(|route| {
            matches!(route,
            iroh::TransportAddr::Custom(address) if address.id() == TRANSPORT_ID)
        });
        let Some(iroh::TransportAddr::Custom(address)) = provider_contact.addrs.first() else {
            panic!("provider advertises the configured signaling carrier");
        };
        assert_eq!(provider_contact.addrs.len(), 1);
        assert_eq!(hex::encode(&address.data()[16..]), provider_route);
        // The admitted ordinary member cannot issue invitations. Read its
        // actual broker subscription and use the shared configured origin tag.
        let service = address.data()[..16].try_into().unwrap();
        let route = hex::decode(consumer_route).unwrap().try_into().unwrap();
        let consumer_contact = iroh::EndpointAddr::new(consumer.address().id).with_addrs([
            iroh::TransportAddr::Custom(address_for(Some(service), route)),
        ]);
        let contact = [provider_contact, consumer_contact];
        let (mut sender, mut receiver, before, target, listener_id, proxy) = {
            let server_data = provider.address();
            let actual = server_data
                .addrs
                .iter()
                .find_map(|address| match address {
                    iroh::TransportAddr::Custom(address) if address.id() == DATA_TRANSPORT_ID => {
                        Some(TcpTransport::socket_addr(address).unwrap())
                    }
                    _ => None,
                })
                .unwrap();
            let (proxy_address, proxy) = delayed_relay::delay_relay(actual, Duration::ZERO).await;
            let route = iroh::TransportAddr::Custom(TcpTransport::address((
                Ipv4Addr::LOCALHOST,
                proxy_address.port_or_known_default().unwrap(),
            )));
            let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let target_address = target.local_addr().unwrap();
            provider
                .enable_forwarding(Protocol::Tcp, vec![target_address])
                .await
                .unwrap();
            let dial = iroh::EndpointAddr::new(server_data.id).with_addrs([route.clone()]);
            #[cfg(feature = "nat-lab-test-hooks")]
            provider.test_pause_forward_ready(pause_ready);
            let listener = consumer
                .start_forwarding(
                    dial,
                    Protocol::Tcp,
                    target_address,
                    (Ipv4Addr::LOCALHOST, 0).into(),
                )
                .await
                .unwrap();
            let address: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
            let sender = TcpStream::connect(address).await.unwrap();
            let (receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
            let before =
                [&consumer, &provider].map(|node| flow(node, Protocol::Tcp)["transport"].clone());
            assert_eq!(
                before[0]["initial_data_path"],
                serde_json::to_value(route).unwrap()
            );
            assert!(
                before
                    .iter()
                    .all(|side| side["paths"].as_array().unwrap().len() == 1)
            );
            (
                sender,
                receiver,
                before,
                target,
                listener["id"].as_str().unwrap().to_owned(),
                proxy,
            )
        };
        if !pause_ready {
            sequence_reply(&mut sender, &mut receiver, 1).await;
        }
        let target_address = provider.address();
        Self {
            pair: Pair {
                root,
                provider,
                consumer,
                target: target_address,
            },
            broker,
            target,
            listener_id,
            sender,
            receiver,
            proxy,
            before,
            contact,
        }
    }

    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    async fn interrupt_member(&self) {
        self.interrupt_with_inflight(None).await;
    }

    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    async fn interrupt_with_inflight(&self, data: Option<(&[u8], &[u8], bool)>) {
        let original = self
            .pair
            .consumer
            .test_member_connection(self.pair.target.id)
            .await
            .unwrap();
        let provider_original = self
            .pair
            .provider
            .test_member_connection(self.pair.consumer.address().id)
            .await
            .unwrap();
        use miopunch_native_probe::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport};
        let port = self
            .pair
            .consumer
            .address()
            .addrs
            .iter()
            .find_map(|route| match route {
                iroh::TransportAddr::Custom(address) if address.id() == DATA_TRANSPORT_ID => {
                    Some(TcpTransport::socket_addr(address).unwrap().port())
                }
                _ => None,
            })
            .unwrap();
        let provider_port = self
            .pair
            .provider
            .address()
            .addrs
            .iter()
            .find_map(|route| match route {
                iroh::TransportAddr::Custom(address) if address.id() == DATA_TRANSPORT_ID => {
                    Some(TcpTransport::socket_addr(address).unwrap().port())
                }
                _ => None,
            })
            .unwrap();
        let no_return = PortBlackhole::new(port);
        let no_provider = PortBlackhole::new(provider_port);
        self.broker.mute_datagrams();
        self.proxy.cancel();
        if let Some((outbound, inbound, half_close)) = data {
            async fn queue(socket: &TcpStream, mut bytes: &[u8]) {
                while !bytes.is_empty() {
                    socket.writable().await.unwrap();
                    match socket.try_write(bytes) {
                        Ok(count) => bytes = &bytes[count..],
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("queue original socket: {error}"),
                    }
                }
            }
            timeout(IO, async {
                tokio::join!(
                    queue(&self.sender, outbound),
                    queue(&self.receiver, inbound)
                );
            })
            .await
            .expect("local sockets accept bounded in-flight bytes");
            if half_close {
                socket2::SockRef::from(&self.sender)
                    .shutdown(std::net::Shutdown::Write)
                    .unwrap();
            }
        }
        // A separate probe puts transport bytes in flight while the TCP business
        // itself is quiescent, so QUIC's loss/idle termination is observable.
        let mut probe = original.open_bi().await.unwrap();
        probe.streams().0.write_all(&[0]).await.unwrap();
        let reason = timeout(Duration::from_secs(36), original.closed())
            .await
            .unwrap();
        assert!(matches!(reason, iroh::endpoint::ConnectionError::TimedOut));
        let remote_reason = timeout(Duration::from_secs(36), provider_original.closed())
            .await
            .unwrap();
        assert!(matches!(
            remote_reason,
            iroh::endpoint::ConnectionError::TimedOut
        ));
        let dropped = no_return.dropped() + no_provider.dropped();
        assert!(dropped > 0);
        eprintln!(
            "MIO170 terminal consumer={reason:?} provider={remote_reason:?} dropped={dropped}"
        );
        drop(no_return);
        drop(no_provider);
        self.broker.unmute_datagrams();
    }
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    async fn hold_interruption(&self) -> [PortBlackhole; 2] {
        let original = self.pair.consumer.test_member_connection(self.pair.target.id).await.unwrap();
        let faults = self.block_direct_tcp();
        self.broker.mute_datagrams();
        self.proxy.cancel();
        let mut probe = original.open_bi().await.unwrap();
        probe.streams().0.write_all(&[0]).await.unwrap();
        assert!(matches!(timeout(Duration::from_secs(36), original.closed()).await.unwrap(), iroh::endpoint::ConnectionError::TimedOut));
        faults
    }

    async fn learn_contact(&self, side: usize) {
        let peers = [&self.pair.consumer, &self.pair.provider];
        let reply = peers[side].ping(self.contact[side].clone()).await.unwrap();
        assert_eq!(
            reply["transport"]["connection"],
            self.before[side]["connection"]
        );
    }

    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    async fn register_repair_contacts(&self, side: usize, first: Option<iroh_base::CustomAddr>) {
        // Teach the original only after the fault is armed so the fixture can
        // observe the first repair dial from its actual start.
        let peers = [&self.pair.consumer, &self.pair.provider];
        let connection = peers[side]
            .test_member_connection(peers[1 - side].address().id)
            .await
            .unwrap();
        assert_eq!(
            connection.stable_id() as u64,
            self.before[side]["connection"].as_u64().unwrap()
        );
        let iroh::TransportAddr::Custom(live) = self.contact[side].addrs.first().unwrap() else {
            unreachable!("fixture uses an MQTT contact");
        };
        connection.learn_repair_contacts(first.into_iter().chain([live.clone()]).collect());
    }

    fn independent_dials(&self, side: usize) -> usize {
        let Some(iroh::TransportAddr::Custom(route)) = self.contact[side].addrs.first() else {
            unreachable!("fixture uses a restricted MQTT address");
        };
        self.broker.initial_dials_to(route)
    }

    fn status(&self) -> [serde_json::Value; 2] {
        [&self.pair.consumer, &self.pair.provider]
            .map(|node| flow(node, Protocol::Tcp)["transport"].clone())
    }

    async fn wait_for_replacement_paths(&self) -> [serde_json::Value; 2] {
        wait_until(|| {
            self.status().iter().zip(&self.before).all(|(now, before)| {
                selected_path(now)
                    .is_some_and(|new| new["id"] != before["paths"][0]["id"])
            })
        })
        .await;
        self.status()
    }

    fn listener_stats(&self) -> serde_json::Value {
        self.pair.consumer.forwarding_status()["listeners"]
            .as_array()
            .unwrap()
            .iter()
            .find(|listener| listener["id"] == self.listener_id)
            .unwrap()["counters"]
            .clone()
    }

    async fn close(self) {
        self.pair.close().await;
        self.broker.close().await;
    }
}

async fn sequence_reply(sender: &mut TcpStream, receiver: &mut TcpStream, sequence: u64) {
    timeout(IO, async {
        let mut bytes = [0; 8];
        sender.write_all(&sequence.to_be_bytes()).await.unwrap();
        receiver.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, sequence.to_be_bytes());
        receiver.write_all(&bytes).await.unwrap();
        sender.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, sequence.to_be_bytes());
    })
    .await
    .expect("a sequence reply within the original five-second business deadline");
}

fn selected_path(transport: &serde_json::Value) -> Option<&serde_json::Value> {
    transport["paths"]
        .as_array()?
        .iter()
        .find(|path| path["selected"] == true)
}

#[tokio::test]
async fn restricted_contact_repairs_the_live_native_forwarding_stream() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace("restricted_contact_repairs_the_live_native_forwarding_stream") {
        return;
    }
    native_forwarding_repair(0).await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace to hold the direct TCP backup"]
async fn accepting_peer_alone_can_contact_and_repair_the_original_native_stream() {
    native_forwarding_repair(1).await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace to hold the direct TCP backup"]
async fn a_silent_repair_contact_leaves_time_for_the_live_alternative() {
    use miopunch_native_probe::mqtt_datagram::address_for;

    let mut cut = NativeStreamCut::new().await;
    let Some(iroh::TransportAddr::Custom(live)) = cut.contact[0].addrs.first() else {
        unreachable!("fixture uses a configured MQTT address");
    };
    let stale = address_for(Some(live.data()[..16].try_into().unwrap()), [0; 16]);
    assert!(stale < *live);
    assert!(!cut.broker.datagram_routes().contains(&hex::encode([0; 16])));
    let first_dials = cut.broker.initial_dials_to(&stale);
    let backup_dials = cut.independent_dials(0);
    let direct = cut.block_direct_tcp();
    let started = Instant::now();
    cut.proxy.cancel();
    cut.register_repair_contacts(0, Some(stale.clone())).await;
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    wait_until(|| cut.broker.initial_dials_to(&stale) == first_dials + 1).await;
    assert_eq!(
        cut.independent_dials(0),
        backup_dials,
        "the first route is given a chance"
    );
    tokio::time::timeout_at(started + IO, async {
        wait_until(|| cut.independent_dials(0) > backup_dials).await;
        drop(direct);
        let mut bytes = [0; 8];
        cut.receiver.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, 2u64.to_be_bytes());
        cut.receiver.write_all(&bytes).await.unwrap();
        cut.sender.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, 2u64.to_be_bytes());
    })
    .await
    .expect("the live alternative repairs the original flow within its business deadline");
    let first_reply = started.elapsed();
    assert_eq!(cut.broker.initial_dials_to(&stale), first_dials + 1);
    assert_eq!(cut.independent_dials(0), backup_dials + 1);
    let repaired = cut.wait_for_replacement_paths().await;
    sequence_reply(&mut cut.sender, &mut cut.receiver, 3).await;
    for ((side, current), repaired) in cut.status().iter().enumerate().zip(&repaired) {
        assert_eq!(current["connection"], cut.before[side]["connection"]);
        assert_eq!(current["stream"], cut.before[side]["stream"]);
        let path = selected_path(current).unwrap();
        assert_ne!(path["id"], cut.before[side]["paths"][0]["id"]);
        assert!(path["last_ack_age_ms"].is_u64());
        assert!(
            path["rx_stream_frames"].as_u64().unwrap()
                > selected_path(repaired).unwrap()["rx_stream_frames"]
                    .as_u64()
                    .unwrap()
        );
    }
    eprintln!("MIO154 silent-first backup_dials=1 original_reply={first_reply:?}");
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "support/irc_wire_proxy.rs"]
mod irc_wire_proxy;

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "owned IRCd and disposable network namespace required"]
async fn silent_mqtt_repair_reaches_real_irc_on_the_original_native_stream() {
    native_irc_repair(false).await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "owned IRCd and disposable network namespace required"]
async fn single_slow_irc_repair_keeps_the_original_remaining_deadline() {
    native_irc_repair(true).await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn native_irc_repair(slow_only: bool) {
    use miopunch_native_probe::irc_transport::TRANSPORT_ID;
    let server = std::env::var("MIOPUNCH_IRC_SERVER").expect("owned Ergo server required");
    let irc = irc_wire_proxy::Proxy::new(server.parse().unwrap()).await;
    let mut cut = NativeStreamCut::new_configured(false, Default::default(), |resources| {
        resources.defaults.resources.push(Resource {
            url: format!("irc://{}/", irc.address),
            uses: [ResourceUse::Signaling].into(),
            limitation: "owned Ergo wire boundary for original-member repair".into(),
        });
    })
    .await;
    let invitation = cut.pair.provider.invitation().await.unwrap();
    let route = invitation
        .address()
        .addrs
        .iter()
        .find_map(|route| match route {
            iroh::TransportAddr::Custom(route) if route.id() == TRANSPORT_ID => Some(route.clone()),
            _ => None,
        })
        .expect("the real IRC binding is ready");
    let iroh::TransportAddr::Custom(mqtt) = cut.contact[0].addrs.first().unwrap() else {
        unreachable!()
    };
    let mqtt_before = cut.independent_dials(0);
    let irc_before = irc.frames();
    let original = cut
        .pair
        .consumer
        .test_member_connection(cut.pair.target.id)
        .await
        .unwrap();
    let direct = cut.block_direct_tcp();
    if slow_only {
        irc.hold();
    } else {
        cut.broker.mute_datagrams();
    }
    let fault_at = irc_wire_proxy::now_ms();
    cut.proxy.cancel();
    // Deliberately learn these contacts after the original has lost its path:
    // an in-band attempt must observe the new contact in this same round.
    original.learn_repair_contacts(if slow_only {
        vec![route]
    } else {
        vec![mqtt.clone(), route]
    });
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    if !slow_only {
        wait_until(|| cut.independent_dials(0) > mqtt_before).await;
    }
    let started = Instant::now();
    let contact_observed_at = irc_wire_proxy::now_ms();
    if slow_only {
        wait_until(|| irc.frames() > irc_before).await;
        sleep(Duration::from_millis(3300)).await;
        assert!(original.close_reason().is_none());
        irc.release();
    }
    timeout(IO, async {
        wait_until(|| irc.frames() > irc_before).await;
        assert!(direct.iter().any(|fault| fault.dropped() > 0));
        drop(direct);
        let mut bytes = [0; 8];
        cut.receiver.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, 2u64.to_be_bytes());
        cut.receiver.write_all(&bytes).await.unwrap();
        cut.sender.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, 2u64.to_be_bytes());
    }).await.expect("the real IRC opportunity restores the original stream within the original remaining lifetime");
    let first_reply = started.elapsed();
    if slow_only {
        assert!(first_reply >= Duration::from_millis(3300));
    } else {
        assert_eq!(cut.independent_dials(0), mqtt_before + 1);
    }
    wait_until(|| {
        cut.status()
            .iter()
            .zip(&cut.before)
            .all(|(now, before)| replacement_on_selected_binding(now, before).is_some())
    })
    .await;
    let repaired = cut.status();
    sequence_reply(&mut cut.sender, &mut cut.receiver, 3).await;
    for (side, current) in cut.status().iter().enumerate() {
        assert_eq!(current["connection"], cut.before[side]["connection"]);
        assert_eq!(current["stream"], cut.before[side]["stream"]);
        assert!(selected_path(current).unwrap()["last_ack_age_ms"].is_u64());
        let selected = selected_path(&repaired[side]).unwrap();
        assert!(same_tcp_binding(selected_path(current).unwrap(), selected));
        assert!(
            current["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|candidate| {
                    let previous = repaired[side]["paths"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|path| path["id"] == candidate["id"])
                        .map_or(0, |path| path["rx_stream_frames"].as_u64().unwrap());
                    same_tcp_binding(candidate, selected)
                        && candidate["rx_stream_frames"].as_u64().unwrap() > previous
                })
        );
    }
    eprintln!(
        "REPAIR_IRC slow_only={slow_only} original_reply={first_reply:?} irc_frames={} fault_unix_ms={fault_at} contact_observed_unix_ms={contact_observed_at} hold_unix_ms={:?} sequences=[2,3] before={:?} after={:?}",
        irc.frames() - irc_before,
        irc.hold_times_ms(),
        cut.before,
        cut.status()
    );
    cut.close().await;
    irc.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace to hold the direct TCP backup"]
async fn crossed_repair_contacts_install_one_path_on_the_original_connection() {
    let mut cut = NativeStreamCut::new().await;
    cut.broker.mute_datagrams();
    let before = [cut.independent_dials(0), cut.independent_dials(1)];
    let direct = cut.block_direct_tcp();
    let started = Instant::now();
    cut.proxy.cancel();
    cut.register_repair_contacts(0, None).await;
    cut.register_repair_contacts(1, None).await;
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    cut.receiver.write_all(&3u64.to_be_bytes()).await.unwrap();
    wait_until(|| (0..2).all(|side| cut.independent_dials(side) > before[side])).await;
    drop(direct);
    cut.broker.unmute_datagrams();
    tokio::time::timeout_at(started + IO, async {
        let mut received = [0; 8];
        cut.receiver.read_exact(&mut received).await.unwrap();
        assert_eq!(received, 2u64.to_be_bytes());
        cut.sender.read_exact(&mut received).await.unwrap();
        assert_eq!(received, 3u64.to_be_bytes());
    })
    .await
    .expect("both queued sequences cross the same original stream");
    cut.wait_for_replacement_paths().await;
    sequence_reply(&mut cut.sender, &mut cut.receiver, 4).await;
    for (side, current) in cut.status().iter().enumerate() {
        let original = &cut.before[side];
        assert_eq!(current["connection"], original["connection"]);
        assert_eq!(current["stream"], original["stream"]);
        assert_eq!(cut.independent_dials(side), before[side] + 1);
        let original_id = &original["paths"][0]["id"];
        let candidates: Vec<_> = current["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|path| path["id"] != *original_id)
            .collect();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["selected"], true);
        assert!(candidates[0]["last_ack_age_ms"].is_u64());
    }
    eprintln!(
        "MIO154 crossed_contact one_candidate_both_ends seq4_after={:?}",
        started.elapsed()
    );
    cut.close().await;
}

async fn native_forwarding_repair(contact_side: usize) {
    let mut cut = NativeStreamCut::new().await;
    let mqtt_before = cut.broker.datagram_publishes();
    let dials_before = cut.independent_dials(contact_side);
    let reverse_dials_before = cut.independent_dials(1 - contact_side);
    if contact_side == 0 {
        cut.learn_contact(0).await;
    }
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let mut direct_fault = Some(cut.block_direct_tcp());
    let started = Instant::now();
    cut.proxy.cancel();
    if contact_side == 0 {
        #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
        let iroh::TransportAddr::Custom(route) = cut.contact[contact_side].addrs.first().unwrap()
        else {
            unreachable!("fixture uses an MQTT contact");
        };
        #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
        let release = async {
            let direct = direct_fault.take().expect("controlled TCP fault");
            wait_until(|| cut.broker.initial_dials_to(route) > dials_before).await;
            assert!(
                direct.iter().any(|filter| filter.dropped() > 0),
                "the original and direct TCP paths must actually be blocked"
            );
            drop(direct);
        };
        #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
        tokio::join!(
            sequence_reply(&mut cut.sender, &mut cut.receiver, 2),
            release
        );
        #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
        sequence_reply(&mut cut.sender, &mut cut.receiver, 2).await;
    }
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if contact_side == 1 {
        let direct = direct_fault.take().expect("controlled TCP fault");
        cut.register_repair_contacts(contact_side, None).await;
        let iroh::TransportAddr::Custom(route) = cut.contact[contact_side].addrs.first().unwrap()
        else {
            unreachable!("fixture uses an MQTT contact");
        };
        tokio::join!(
            sequence_reply(&mut cut.receiver, &mut cut.sender, 2),
            async {
                wait_until(|| cut.broker.initial_dials_to(route) > dials_before).await;
                assert!(direct.iter().any(|filter| filter.dropped() > 0));
                drop(direct);
            },
        );
    }
    let first_reply = started.elapsed();
    assert!(cut.broker.datagram_publishes() > mqtt_before);
    assert_eq!(cut.independent_dials(contact_side), dials_before + 1);
    assert_eq!(cut.independent_dials(1 - contact_side), reverse_dials_before);
    let repaired = timeout(IO, async {
        loop {
            let status = cut.status();
            if status.iter().zip(&cut.before).all(|(now, before)| {
                replacement_on_selected_binding(now, before).is_some()
            }) {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ends validate a replacement on their selected TCP binding");
    let repaired_at = started.elapsed();
    assert_ne!(
        selected_path(&repaired[0]).unwrap()["remote"],
        cut.before[0]["paths"][0]["remote"],
        "the consumer must leave the failed TCP proxy"
    );
    for sequence in 3..=8 {
        sequence_reply(&mut cut.sender, &mut cut.receiver, sequence).await;
    }
    for ((now, repaired), before) in cut.status().iter().zip(&repaired).zip(&cut.before) {
        assert_eq!(now["peer"], before["peer"]);
        assert_eq!(now["connection"], before["connection"]);
        assert_eq!(now["stream"], before["stream"]);
        let path = selected_path(now).unwrap();
        let selected = selected_path(repaired).unwrap();
        assert!(same_tcp_binding(path, selected));
        let proof = replacement_on_selected_binding(repaired, before).unwrap();
        assert!(u128::from(proof["last_ack_age_ms"].as_u64().unwrap()) < repaired_at.as_millis());
        let previous = repaired["paths"].as_array().unwrap();
        let sent_on_repaired_binding = now["paths"].as_array().unwrap().iter().any(|candidate| {
            let previous_frames = previous
                .iter()
                .find(|path| path["id"] == candidate["id"])
                .map_or(0, |path| path["tx_stream_frames"].as_u64().unwrap());
            same_tcp_binding(candidate, selected)
                && candidate["tx_stream_frames"].as_u64().unwrap() > previous_frames
        });
        assert!(sent_on_repaired_binding, "the original sends on the repaired binding");
        eprintln!(
            "MIO154 contact_side={contact_side} first_original_reply={first_reply:?} repair_selected={} repair_confirmed={} before={before} after={now}",
            selected["id"], proof["id"]
        );
    }
    cut.close().await;
}

fn same_tcp_binding(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    left["local"] == right["local"] && left["remote"] == right["remote"]
}

fn replacement_on_selected_binding<'a>(
    current: &'a serde_json::Value,
    before: &serde_json::Value,
) -> Option<&'a serde_json::Value> {
    let selected = selected_path(current)?;
    // Two QUIC path IDs can share the server's TCP binding. The selector may
    // keep the existing ID while the replacement confirms that exact binding.
    current["paths"].as_array()?.iter().find(|candidate| {
        candidate["id"] != before["paths"][0]["id"]
            && same_tcp_binding(candidate, selected)
            && candidate["last_ack_age_ms"].is_u64()
    })
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn native_tcp_channel_keeps_both_sockets_after_member_replacement() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let channel = flow(&cut.pair.consumer, Protocol::Tcp)["channel"].clone();
    assert!(channel.is_string());
    let listen: SocketAddr = serde_json::from_value(
        cut.pair.consumer.forwarding_status()["listeners"][0]["listen"].clone(),
    )
    .unwrap();
    let mut others = Vec::new();
    for index in 1..16 {
        let mut sender = TcpStream::connect(listen).await.unwrap();
        let (mut receiver, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
        sequence_reply(&mut sender, &mut receiver, 100 + index).await;
        others.push((sender, receiver));
    }
    assert_eq!(cut.pair.provider.forwarding_status()["active_flows"], 16);
    cut.interrupt_member().await;
    sequence_reply(&mut cut.sender, &mut cut.receiver, 2).await;
    sequence_reply(&mut cut.receiver, &mut cut.sender, 3).await;
    for (index, (sender, receiver)) in others.iter_mut().enumerate() {
        sequence_reply(sender, receiver, 200 + index as u64).await;
        sequence_reply(receiver, sender, 300 + index as u64).await;
    }
    let after = cut.status();
    for (before, after) in cut.before.iter().zip(&after) {
        assert_eq!(before["peer"], after["peer"]);
        assert_ne!(before["connection"], after["connection"]);
    }
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err(),
        "original target is accepted exactly once"
    );
    assert_eq!(cut.listener_stats()["accepted"], 16);
    assert_eq!(cut.listener_stats()["failed"], 0);
    for node in [&cut.pair.consumer, &cut.pair.provider] {
        assert_eq!(flow(node, Protocol::Tcp)["channel"], channel);
    }
    eprintln!(
        "MIO170 channel={channel} old={:?} replacement={after:?}",
        cut.before
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn original_tcp_sockets_replay_bidirectional_inflight_bytes_once() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let outbound: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    let inbound: Vec<u8> = (0..256 * 1024).map(|i| (250 - i % 251) as u8).collect();
    cut.interrupt_with_inflight(Some((&outbound, &inbound, false)))
        .await;
    timeout(Duration::from_secs(10), async {
        let mut received = vec![0; outbound.len()];
        cut.receiver.read_exact(&mut received).await.unwrap();
        assert_eq!(received, outbound);
        cut.sender.read_exact(&mut received).await.unwrap();
        assert_eq!(received, inbound);
    })
    .await
    .expect("all original bytes arrive once after replacement");
    sequence_reply(&mut cut.sender, &mut cut.receiver, 909).await;
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err()
    );
    let after = cut.status();
    for (old, new) in cut.before.iter().zip(&after) {
        assert_ne!(old["connection"], new["connection"]);
    }
    eprintln!("MIO171 duplex 262144 bytes each direction, exact sequence and tail, one target");
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn lost_channel_ack_and_interrupted_half_close_preserve_exact_tail() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let old = cut
        .pair
        .consumer
        .test_member_connection(cut.pair.target.id)
        .await
        .unwrap();
    let old_provider = cut
        .pair
        .provider
        .test_member_connection(cut.pair.consumer.address().id)
        .await
        .unwrap();
    let suppressed = cut.pair.provider.test_pause_channel_progress(true);
    let prefix = vec![71; 4096];
    cut.sender.write_all(&prefix).await.unwrap();
    let mut received = vec![0; prefix.len()];
    timeout(IO, cut.receiver.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        received, prefix,
        "target independently received bytes whose channel ACK will be lost"
    );
    wait_until(|| cut.pair.provider.test_pause_channel_progress(true) > suppressed).await;
    assert_eq!(cut.pair.consumer.forwarding_status()["channel_buffers"]["send_bytes"], prefix.len(),
        "sender retains the independently delivered prefix until acceptance is acknowledged");
    let tail: Vec<u8> = (0..128 * 1024).map(|i| (i % 239) as u8).collect();
    let response = vec![29; 128 * 1024];
    cut.interrupt_with_inflight(Some((&tail, &response, true)))
        .await;
    cut.pair.provider.test_pause_channel_progress(false);
    received.clear();
    timeout(
        Duration::from_secs(10),
        cut.receiver.read_to_end(&mut received),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        received, tail,
        "accepted prefix is not repeated and FIN follows the complete tail"
    );
    let after = cut.status();
    for (before, after) in cut.before.iter().zip(&after) {
        assert_ne!(before["connection"], after["connection"]);
    }
    // Delayed close/stream operations from the retired carriers cannot reach
    // the new carry, which is the only owner of the channel's IO and progress.
    old.test_close(0, b"late old carrier close");
    old_provider.test_close(0, b"late old carrier close");
    assert!(old.open_bi().await.is_err());
    cut.receiver
        .write_all(b"response after original half-close")
        .await
        .unwrap();
    cut.receiver.shutdown().await.unwrap();
    received.clear();
    timeout(
        Duration::from_secs(10),
        cut.sender.read_to_end(&mut received),
    )
    .await
    .unwrap()
    .unwrap();
    let mut expected = response;
    expected.extend_from_slice(b"response after original half-close");
    assert_eq!(received, expected);
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err()
    );
    assert_eq!(cut.listener_stats()["failed"], 0);
    eprintln!(
        "MIO171 ACK lost after 4096 independently received bytes; 131072-byte tails, interrupted FIN, late retired carrier close, exact final response"
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn complete_tcp_bytes_without_fin_stay_open_after_member_replacement() {
    replace_after_complete_tcp_bytes(false).await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn accepted_tcp_fin_is_not_replayed_when_its_final_confirmation_is_lost() {
    replace_after_complete_tcp_bytes(true).await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn replace_after_complete_tcp_bytes(fin: bool) {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let nodes = [&cut.pair.consumer, &cut.pair.provider];
    wait_until(|| nodes.iter().all(|node| node.test_channel_buffers()["send_bytes"] == 0)).await;
    let suppressed = nodes.map(|node| node.test_pause_channel_progress(true));
    let upload: Vec<_> = (0..4096).map(|i| (i % 251) as u8).collect();
    let download: Vec<_> = (0..8192).map(|i| (i % 239) as u8).collect();
    cut.sender.write_all(&upload).await.unwrap();
    cut.receiver.write_all(&download).await.unwrap();
    if fin {
        cut.sender.shutdown().await.unwrap();
        let mut received = Vec::new();
        timeout(IO, cut.receiver.read_to_end(&mut received)).await.unwrap().unwrap();
        assert_eq!(received, upload, "the original target independently read the bytes and FIN before the cut");
    } else {
        let mut received = vec![0; upload.len()];
        timeout(IO, cut.receiver.read_exact(&mut received)).await.unwrap().unwrap();
        assert_eq!(received, upload);
        assert!(timeout(Duration::from_millis(100), cut.receiver.read_u8()).await.is_err(),
            "all original bytes do not imply a write half-close");
    }
    let mut received = vec![0; download.len()];
    timeout(IO, cut.sender.read_exact(&mut received)).await.unwrap().unwrap();
    assert_eq!(received, download);
    wait_until(|| nodes.iter().zip(suppressed).all(|(node, before)| node.test_pause_channel_progress(true) > before)).await;
    let unconfirmed = || nodes.map(|node| node.test_channel_buffers()["send_bytes"].as_u64().unwrap());
    assert_eq!(unconfirmed(), [upload.len() as u64, download.len() as u64]);
    cut.pair.provider.test_pause_forward_ready(true);
    cut.interrupt_member().await;
    wait_until(|| cut.status()[0]["connection"] != cut.before[0]["connection"]).await;
    assert_eq!(unconfirmed(), [upload.len() as u64, download.len() as u64],
        "neither retained tail can be freed before replacement reconciliation");
    for node in nodes { node.test_pause_channel_progress(false); }
    cut.pair.provider.test_pause_forward_ready(false);
    wait_until(|| unconfirmed() == [0, 0]).await;
    for (before, after) in cut.before.iter().zip(cut.status()) {
        assert_ne!(before["connection"], after["connection"]);
    }
    if !fin {
        assert!(timeout(Duration::from_millis(100), cut.receiver.read_u8()).await.is_err(),
            "reconciling all bytes without FIN must not end the write half");
        cut.sender.write_all(b"new bytes before the actual FIN").await.unwrap();
        cut.sender.shutdown().await.unwrap();
        let mut received = Vec::new();
        timeout(IO, cut.receiver.read_to_end(&mut received)).await.unwrap().unwrap();
        assert_eq!(received, b"new bytes before the actual FIN");
    }
    cut.receiver.write_all(b"reverse direction after the original FIN").await.unwrap();
    cut.receiver.shutdown().await.unwrap();
    let mut received = Vec::new();
    timeout(IO, cut.sender.read_to_end(&mut received)).await.unwrap().unwrap();
    assert_eq!(received, b"reverse direction after the original FIN");
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    assert_eq!(cut.listener_stats()["accepted"], 1);
    assert_eq!(cut.listener_stats()["failed"], 0);
    eprintln!("MIO245 before cut the original target had taken {} bytes, FIN={fin}; reverse had taken {} bytes. Reconciliation released both retained tails; original TCP half-close sequence and final reply were exact.", upload.len(), download.len());
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable namespace for the old TCP return-path filter"]
async fn ended_tcp_target_is_never_opened_again_after_member_replacement() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    cut.interrupt_member().await;
    socket2::SockRef::from(&cut.receiver)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(cut.receiver);
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_secs(65), cut.sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    cut.sender.shutdown().await.unwrap();
    wait_until(|| cut.pair.consumer.forwarding_status()["listeners"][0]["counters"]["failed"] == 1)
        .await;
    assert_eq!(
        cut.pair.consumer.forwarding_status()["listeners"][0]["counters"]["completed"],
        0
    );
    assert!(
        timeout(Duration::from_millis(200), cut.target.accept())
            .await
            .is_err()
    );
    wait_until(|| cut.pair.provider.forwarding_status()["active_flows"] == 0).await;
    cut.pair.close().await;
    cut.broker.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
fn native_cut_namespace(case: &str) -> bool {
    const CHILD: &str = "MIOPUNCH_NATIVE_CUT_NETNS";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let output = std::process::Command::new("unshare")
        .args([
            "-Urn",
            "--fork",
            "sh",
            "-c",
            "ip link set lo up && exec \"$@\"",
            "native-cut-fixture",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([case, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("disposable native path fault namespace");
    assert!(
        output.status.success(),
        "isolated {case} failed\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    true
}

#[cfg(target_os = "linux")]
struct PortBlackhole(String, &'static str);

#[cfg(target_os = "linux")]
impl PortBlackhole {
    fn new(port: u16) -> Self {
        let filter = Self(port.to_string(), "tcp");
        filter.apply("-I");
        filter
    }

    fn apply(&self, action: &str) {
        for port in ["--sport", "--dport"] {
            assert!(
                std::process::Command::new("iptables")
                    .args([
                        "-w", action, "OUTPUT", "-o", "lo", "-p", self.1, port, &self.0, "-j",
                        "DROP",
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn dropped(&self) -> u64 {
        let stats = std::process::Command::new("iptables")
            .args(["-w", "-nvx", "-L", "OUTPUT"])
            .output()
            .unwrap();
        assert!(stats.status.success());
        let source = format!("spt:{}", self.0);
        let destination = format!("dpt:{}", self.0);
        String::from_utf8(stats.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let packets = fields.next()?.parse::<u64>().ok()?;
                fields
                    .any(|field| field == source || field == destination)
                    .then_some(packets)
            })
            .sum()
    }
}

#[cfg(target_os = "linux")]
impl Drop for PortBlackhole {
    fn drop(&mut self) {
        self.apply("-D");
    }
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace to hold the direct TCP backup"]
async fn cancelling_the_last_native_flow_stops_independent_repair() {
    let mut cut = NativeStreamCut::new().await;
    cut.broker.mute_datagrams();
    let initial_dials = cut.independent_dials(0);
    let _direct = cut.block_direct_tcp();
    cut.proxy.cancel();
    cut.register_repair_contacts(0, None).await;
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    wait_until(|| cut.independent_dials(0) > initial_dials).await;
    assert_eq!(cut.independent_dials(0), initial_dials + 1);
    let id = flow(&cut.pair.consumer, Protocol::Tcp)["id"]
        .as_str()
        .unwrap()
        .to_owned();
    cut.pair.consumer.cancel_forwarding_flow(&id).await.unwrap();
    assert!(cut.status()[0].is_null());
    assert!(!cut.status()[1].is_null());
    // MQTT's already queued packet and QUIC's cancellation close can reach
    // the broker after the flow disappears. Keep them behind the fault.
    sleep(Duration::from_millis(150)).await;
    cut.broker.unmute_datagrams();
    let stopped = cut.broker.datagram_publishes();
    let mut bytes = [0; 8];
    assert!(
        timeout(
            Duration::from_millis(1350),
            cut.receiver.read_exact(&mut bytes)
        )
        .await
        .is_err()
    );
    assert_eq!(cut.broker.datagram_publishes(), stopped);
    assert_eq!(cut.independent_dials(0), initial_dials + 1);
    assert_ne!(
        cut.listener_stats()["last_error"],
        "member_connection_terminated"
    );
    cut.close().await;
}

#[tokio::test]
async fn membership_revocation_closes_the_original_even_when_path_repair_has_started() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace(
        "membership_revocation_closes_the_original_even_when_path_repair_has_started",
    ) {
        return;
    }
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    cut.broker.mute_datagrams();
    let initial = cut.broker.datagram_publishes();
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let direct = cut.block_direct_tcp();
    cut.proxy.cancel();
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    wait_until(|| cut.broker.datagram_publishes() > initial).await;
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    assert!(
        direct.iter().any(|filter| filter.dropped() > 0),
        "revocation must happen during a genuine blocked-path repair"
    );
    let proposal = cut
        .pair
        .provider
        .propose_device_operation(
            DeviceAction::RemoveMember,
            cut.pair.consumer.status().await.node.node_id,
        )
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    assert_eq!(
        cut.pair
            .provider
            .execute_device_operation(operation.id)
            .await
            .unwrap()["effective_locally"],
        true
    );
    cut.broker.unmute_datagrams();
    let mut bytes = [0; 8];
    assert_eq!(
        timeout(IO, cut.receiver.read(&mut bytes))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    wait_until(|| cut.status()[1].is_null()).await;
    assert!(
        timeout(IO, cut.pair.consumer.ping(cut.pair.target.clone()))
            .await
            .unwrap()
            .is_err()
    );
    assert!(cut.status()[1].is_null());
    cut.close().await;
}

#[tokio::test]
async fn silent_relay_race_starts_mqtt_before_the_relays_finish() {
    let broker = relay_contact_broker::Broker::new().await;
    let (root, provider, consumer, mut contact) = restricted_service_pair(
        format!("mqtt://{}/", broker.address),
        miopunch_native_probe::mqtt_transport::TRANSPORT_ID,
        true,
    )
    .await;
    consumer.close().await.unwrap();
    let backend = relay().await;
    let mut silent = Vec::new();
    for _ in 0..4 {
        silent.push(
            delayed_relay::delay_relay(backend.http_addr().unwrap(), Duration::from_secs(10)).await,
        );
    }
    let consumer = reopen_with_resources(&root.path().join("consumer"), |resources| {
        resources.maintenance.standby_member_limit = Some(0);
        resources
            .defaults
            .resources
            .extend(silent.iter().map(|(url, _)| relay_resource(url)));
    })
    .await;
    contact.addrs.extend(
        silent
            .iter()
            .map(|(url, _)| iroh::TransportAddr::Relay(url.clone())),
    );
    let started = Instant::now();
    timeout(
        Duration::from_secs(4),
        verify_first_forward_reply(&provider, &consumer, contact),
    )
    .await
    .expect("four silent relays leave time for the first MQTT business reply");
    println!("first reply after {:?}", started.elapsed());
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    for (_, stop) in silent {
        stop.cancel();
    }
    backend.shutdown().await.unwrap();
    broker.close().await;
}

#[tokio::test]
async fn verified_cache_and_mqtt_both_start_when_data_relays_are_disabled() {
    let broker = relay_contact_broker::Broker::new().await;
    let (root, provider, consumer, _) = restricted_service_pair(
        format!("mqtt://{}/", broker.address),
        miopunch_native_probe::mqtt_transport::TRANSPORT_ID,
        true,
    )
    .await;
    let consumer_path = root.path().join("consumer");
    let provider_path = root.path().join("provider");
    let peer = provider.address().id;
    let cached = *provider
        .address()
        .ip_addrs()
        .find(|addr| addr.is_ipv4())
        .unwrap();
    let direct = iroh::EndpointAddr::new(peer).with_ip_addr(cached);
    first_pong(&consumer, direct, iroh::TransportAddr::Ip(cached)).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    assert!(
        read_member_routes(&consumer_path, peer)
            .iter()
            .any(|route| {
                route["verified"] == true && route["address"]["Ip"] == cached.to_string()
            })
    );
    let previous = UdpSocket::bind(cached).await.unwrap();
    let provider = NativeClient::open(provider_path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let consumer = NativeClient::open(consumer_path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let invitation = provider.invitation().await.unwrap();
    let mut contact = invitation.address().clone();
    contact.addrs.retain(|route| {
        matches!(route, iroh::TransportAddr::Custom(address)
        if address.id() == miopunch_native_probe::mqtt_transport::TRANSPORT_ID)
    });
    assert_eq!(contact.addrs.len(), 1);
    let mqtt_before = broker.datagram_publishes();
    let started = Instant::now();
    let (reply, cached_initial) = timeout(IO, async {
        tokio::join!(consumer.ping(contact), async {
            let mut packet = [0; 2048];
            let (len, caller) = previous.recv_from(&mut packet).await.unwrap();
            (Instant::now(), len, caller)
        })
    })
    .await
    .unwrap();
    let reply = reply.unwrap();
    assert_eq!(reply["reply"], "PONG");
    assert_eq!(reply["transport"]["peer"], peer.to_string());
    assert_ne!(
        reply["transport"]["initial_data_path"]["Ip"],
        cached.to_string()
    );
    assert!(reply["transport"]["initial_data_path"]["Ip"].is_string());
    assert!(cached_initial.1 >= 1200);
    assert!(cached_initial.0 - started < Duration::from_millis(250));
    let mqtt_packets = broker.datagram_publishes() - mqtt_before;
    assert!(mqtt_packets > 0);
    println!(
        "MIO149 zero-data-relays cached_initial={cached_initial:?} mqtt_packets={mqtt_packets} reply_after={:?} {reply}",
        started.elapsed()
    );
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    broker.close().await;
}

#[tokio::test]
async fn mqtt_member_rejection_ends_the_restricted_first_dial() {
    let broker = relay_contact_broker::Broker::new().await;
    let (_root, provider, consumer, contact) = restricted_service_pair(
        format!("mqtt://{}/", broker.address),
        miopunch_native_probe::mqtt_transport::TRANSPORT_ID,
        true,
    )
    .await;
    let proposal = provider
        .propose_device_operation(
            DeviceAction::RemoveMember,
            consumer.status().await.node.node_id,
        )
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    assert_eq!(
        provider
            .execute_device_operation(operation.id)
            .await
            .unwrap()["effective_locally"],
        true
    );
    assert!(!consumer.status().await.membership_ended);
    verify_no_forward_release(
        &provider,
        &consumer,
        contact,
        std::io::ErrorKind::PermissionDenied,
    )
    .await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    broker.close().await;
}

#[tokio::test]
#[ignore = "requires the owned real IRCd supplied by MIOPUNCH_IRC_SERVER"]
async fn only_configured_irc_contact_qualifies_the_first_native_member_path() {
    let (_root, provider, consumer, contact) = restricted_service_pair(
        owned_irc_url(),
        miopunch_native_probe::irc_transport::TRANSPORT_ID,
        true,
    )
    .await;
    verify_first_forward_reply(&provider, &consumer, contact).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires the owned real IRCd supplied by MIOPUNCH_IRC_SERVER"]
async fn public_contact_selection_preserves_the_confirmed_irc_reply_deadline() {
    use miopunch_native_probe::{irc_transport, mqtt_transport};

    const REPLY_DEADLINE: Duration = Duration::from_secs(35);
    let other_broker = relay_contact_broker::Broker::new().await;
    let irc = owned_irc_url();
    let wrong_origin = format!("mqtt://{}/", other_broker.address);
    let backend = relay().await;
    let (silent_relay, stop) =
        delayed_relay::delay_relay(backend.http_addr().unwrap(), Duration::from_secs(45)).await;

    for label in [
        "irc-only",
        "both-ready",
        "other-mqtt-origin",
        "withdrawn-mqtt",
        "silent-mqtt-first",
    ] {
        let broker = relay_contact_broker::Broker::new().await;
        let mqtt = format!("mqtt://{}/", broker.address);
        let resources = ResourceConfig {
            tcp_direct_disabled: true,
            member_data_relay_disabled: true,
            replacement: Some(
                [&irc, &mqtt]
                    .into_iter()
                    .filter(|url| label != "irc-only" || *url == &irc)
                    .map(|url| Resource {
                        url: url.clone(),
                        uses: [ResourceUse::Signaling].into(),
                        limitation: "owned public contact facility".into(),
                    })
                    .collect(),
            ),
            ..ResourceConfig::default()
        };
        let Pair {
            root,
            provider,
            consumer,
            ..
        } = Pair::admit_with_resources(resources).await;
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        let provider = NativeClient::open(root.path().join("provider"), Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let consumer = reopen_with_resources(&root.path().join("consumer"), |resources| {
            let records = resources.replacement.as_mut().unwrap();
            if label == "other-mqtt-origin" {
                records
                    .iter_mut()
                    .find(|resource| resource.url == mqtt)
                    .unwrap()
                    .url = wrong_origin.clone();
            } else if label == "silent-mqtt-first" {
                records.push(relay_resource(&silent_relay));
            }
        })
        .await;
        let target = provider.invitation().await.unwrap().address().clone();
        let mut contact = iroh::EndpointAddr::new(target.id);
        contact.addrs.extend(target.addrs.into_iter().filter(|addr| {
            matches!(addr, iroh::TransportAddr::Custom(address)
                if [irc_transport::TRANSPORT_ID, mqtt_transport::TRANSPORT_ID].contains(&address.id()))
        }));
        assert_eq!(contact.addrs.len(), if label == "irc-only" { 1 } else { 2 });
        assert!(provider.address().relay_urls().next().is_none());
        if label == "silent-mqtt-first" {
            contact
                .addrs
                .insert(iroh::TransportAddr::Relay(silent_relay.clone()));
        }
        if matches!(label, "withdrawn-mqtt" | "silent-mqtt-first") {
            broker.mute_datagrams();
        }
        let before = broker.datagram_publishes();
        let started = Instant::now();
        println!("MIO149 public {label} start deadline={REPLY_DEADLINE:?}");
        let (reply, ()) = timeout(REPLY_DEADLINE, async {
            tokio::join!(consumer.ping(contact), async {
                if label == "withdrawn-mqtt" {
                    wait_until(|| broker.datagram_publishes() > before).await;
                    broker.disconnect();
                }
            })
        })
        .await
        .expect("the preselected standalone IRC deadline also bounds signal fallback");
        let reply = reply.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(reply["reply"], "PONG");
        assert_eq!(reply["transport"]["peer"], target.id.to_string());
        assert!(
            reply["transport"]["initial_data_path"]["Ip"].is_string(),
            "{reply}"
        );
        let mqtt_packets = broker.datagram_publishes() - before;
        if matches!(label, "both-ready" | "withdrawn-mqtt" | "silent-mqtt-first") {
            assert!(
                mqtt_packets > 0,
                "the first MQTT entry actually sent packets"
            );
        } else {
            assert_eq!(mqtt_packets, 0, "this route should only use IRC");
        }
        if label == "withdrawn-mqtt" {
            assert!(
                elapsed < IO,
                "known unavailability leaves the IRC opportunity immediately"
            );
        }
        assert_eq!(
            other_broker.datagram_publishes(),
            0,
            "the other MQTT origin cannot contact this peer"
        );
        println!(
            "MIO149 public {label} elapsed={elapsed:?} mqtt_packets={mqtt_packets} reply={reply}"
        );
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        broker.close().await;
    }
    stop.cancel();
    backend.shutdown().await.unwrap();
    other_broker.close().await;
}

#[tokio::test]
#[ignore = "requires the owned real IRCd supplied by MIOPUNCH_IRC_SERVER"]
async fn only_configured_irc_contact_cannot_release_business_without_udp() {
    let (_root, provider, consumer, contact) = restricted_service_pair(
        owned_irc_url(),
        miopunch_native_probe::irc_transport::TRANSPORT_ID,
        false,
    )
    .await;
    verify_no_forward_release(
        &provider,
        &consumer,
        contact,
        std::io::ErrorKind::NotConnected,
    )
    .await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

fn owned_irc_url() -> String {
    format!(
        "irc://{}/",
        std::env::var("MIOPUNCH_IRC_SERVER").expect("owned real IRCd required")
    )
}

async fn restricted_service_pair(
    url: String,
    carrier: u64,
    receiver_udp: bool,
) -> (
    tempfile::TempDir,
    NativeClient,
    NativeClient,
    iroh::EndpointAddr,
) {
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url,
            uses: [ResourceUse::Signaling].into(),
            limitation: "owned restricted contact; payload requires a qualified UDP path".into(),
        }],
    });
    resources.tcp_direct_disabled = true;
    resources.member_data_relay_disabled = true;
    let Pair {
        root,
        provider,
        consumer,
        ..
    } = Pair::admit_with_resources(resources).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    let provider = reopen_with_resources(&root.path().join("provider"), |resources| {
        resources.udp_direct_disabled = !receiver_udp;
    })
    .await;
    let consumer = NativeClient::open(root.path().join("consumer"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let mut contact = provider.invitation().await.unwrap().address().clone();
    contact.addrs.retain(|addr| {
        matches!(addr, iroh::TransportAddr::Custom(address)
        if address.id() == carrier)
    });
    assert_eq!(
        contact.addrs.len(),
        1,
        "only the approved restricted contact is supplied"
    );
    assert!(consumer.address().relay_urls().next().is_none());
    assert!(provider.address().relay_urls().next().is_none());
    (root, provider, consumer, contact)
}

async fn verify_first_forward_reply(
    provider: &NativeClient,
    consumer: &NativeClient,
    contact: iroh::EndpointAddr,
) {
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target_address = target.local_addr().unwrap();
    provider
        .enable_forwarding(Protocol::Tcp, vec![target_address])
        .await
        .unwrap();
    let (reply, ()) = timeout(Duration::from_secs(20), async {
        tokio::join!(
            async {
                consumer
                    .forward_exchange(
                        contact,
                        Protocol::Tcp,
                        target_address,
                        b"contact-only request",
                        b"qualified data reply".len(),
                    )
                    .await
                    .expect("restricted call must deliver the qualified native reply")
            },
            async {
                let (mut socket, _) = target.accept().await.unwrap();
                let mut request = [0; 20];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"contact-only request");
                for (side, endpoint, peer) in [
                    ("consumer", consumer, provider),
                    ("provider", provider, consumer),
                ] {
                    let status = flow(endpoint, Protocol::Tcp);
                    let transport = &status["transport"];
                    assert_eq!(
                        transport["peer"],
                        peer.address().id.to_string(),
                        "{side}: {status}"
                    );
                    assert!(transport["stream"].is_string(), "{side}: {status}");
                    assert!(
                        transport["initial_data_path"]["Ip"].is_string(),
                        "{side}: {status}"
                    );
                    assert!(
                        transport["paths"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|path| path["selected"] == true
                                && path["remote"] == transport["initial_data_path"]),
                        "{side}: {status}"
                    );
                    eprintln!("MIO148 {side} {transport}");
                }
                socket.write_all(b"qualified data reply").await.unwrap();
            },
        )
    })
    .await
    .expect("restricted contact qualifies and releases the first native member data path");
    assert_eq!(reply, b"qualified data reply");
}

async fn verify_no_forward_release(
    provider: &NativeClient,
    consumer: &NativeClient,
    contact: iroh::EndpointAddr,
    kind: std::io::ErrorKind,
) {
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = target.local_addr().unwrap();
    provider
        .enable_forwarding(Protocol::Tcp, vec![address])
        .await
        .unwrap();
    let started = Instant::now();
    let error = timeout(
        Duration::from_secs(20),
        consumer.forward_exchange(
            contact,
            Protocol::Tcp,
            address,
            b"must not reach the target",
            1,
        ),
    )
    .await
    .expect("the restricted first dial settles within its original budget")
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        kind,
        "{error}"
    );
    if kind == std::io::ErrorKind::NotConnected {
        assert!(
            error.to_string().contains("no permitted member data path"),
            "{error}"
        );
    }
    assert!(
        timeout(Duration::from_millis(150), target.accept())
            .await
            .is_err()
    );
    eprintln!("MIO148 data stayed closed {:?}: {error}", started.elapsed());
}

#[tokio::test]
async fn member_file_does_not_fall_back_to_the_dedicated_service_protocol() {
    use miopunch_native_probe::file_transfer::FileState;

    let relay = relay().await;
    let Pair { root, provider, consumer, target } = Pair::admit(relay.http_url().unwrap()).await;
    provider.enable_files(root.path().join("receive")).await.unwrap();
    consumer.sync_services(target.clone()).await.unwrap();
    provider.close().await.unwrap();
    let node = NativeNetwork::open(root.path().join("provider")).await.unwrap();
    node.admission_gate().register_protocol(FILE_ALPN, ProtocolScope::Member);
    let endpoint = node.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    endpoint.endpoint().set_alpns(vec![FILE_ALPN.to_vec()]);
    let path = root.path().join("not-sent.bin");
    std::fs::write(&path, b"members require a paired file channel").unwrap();
    let task = consumer.send_file(target, path).await.unwrap();
    timeout(Duration::from_secs(70), async {
        let old_protocol = async {
            while let Some(incoming) = endpoint.endpoint().accept().await {
                if let Ok(connection) = incoming.await {
                    panic!("member fell back to dedicated ALPN {:?}", connection.alpn());
                }
            }
        };
        let task_outcome = async {
            loop {
                if let Some(status) = consumer.file_tasks().into_iter().find(|s| s.id == task)
                    && status.state.terminal()
                {
                    assert_eq!(status.state, FileState::NotSent);
                    assert_eq!(status.attempts, 0);
                    assert!(status.receipt.is_none());
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! { biased; _ = old_protocol => panic!("test endpoint closed"), _ = task_outcome => {} }
    }).await.unwrap();
    consumer.close().await.unwrap();
    endpoint.close().await;
    node.close().await;
    relay.shutdown().await.unwrap();
}

fn received_file_status(client: &NativeClient, task: &str) -> Option<FileTaskStatus> {
    client
        .file_tasks()
        .into_iter()
        .find(|status| status.id == task && status.direction == "receive")
}

async fn timed_ping(pair: &Pair) -> serde_json::Value {
    let started = Instant::now();
    let reply = timeout(IO, pair.consumer.ping(pair.target.clone()))
        .await
        .expect("same five-second small-request deadline for both runs")
        .unwrap();
    assert_eq!(reply["reply"], "PONG");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "configured relay delay reached the real business bytes"
    );
    assert!(
        reply["transport"]["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path["selected"] == true && path["remote"].get("Relay").is_some()),
        "selected path is the delayed relay: {reply}"
    );
    reply
}

#[tokio::test]
async fn small_reply_meets_its_original_deadline_during_large_relay_stream_progress() {
    const RELAY_BYTES_PER_SECOND: usize = 1024 * 1024;
    let relay = relay().await;
    // A 64 KiB file chunk takes over 50 ms on this downstream leg, so the
    // receiver can expose separate progress samples even if QUIC sends a burst.
    let (url, stop) = delayed_relay::delay_relay_with_rate(
        relay.http_addr().unwrap(),
        Duration::from_millis(350),
        std::num::NonZeroUsize::new(RELAY_BYTES_PER_SECOND),
    )
    .await;
    let pair = Pair::admit(url).await;
    pair.provider
        .enable_files(pair.root.path().join("inbox"))
        .await
        .unwrap();
    pair.consumer
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    // Warm the shared connection. Both timed requests reuse this same admitted
    // connection and observe the native ping's original five-second request budget.
    assert_eq!(
        pair.consumer.ping(pair.target.clone()).await.unwrap()["reply"],
        "PONG"
    );
    let solo = timed_ping(&pair).await;

    const LARGE: u64 = 64 * 1024 * 1024;
    let path = pair.root.path().join("concurrent.bin");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(LARGE)
        .unwrap();
    let task = pair
        .consumer
        .send_file(pair.target.clone(), path)
        .await
        .unwrap();
    let before = timeout(Duration::from_secs(30), async {
        loop {
            if let Some(status) = received_file_status(&pair.provider, &task)
                && status.bytes >= 512 * 1024
            {
                break status;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("actual receiver progress before loading the small request");
    assert!(before.bytes < LARGE && !before.state.terminal());
    let mut peak = before.bytes;
    let mut advancements = 0;
    let mut sample = || {
        let status = received_file_status(&pair.provider, &task).unwrap();
        if status.bytes > peak {
            peak = status.bytes;
            advancements += 1;
        }
    };
    let reply = {
        let ping = timed_ping(&pair);
        tokio::pin!(ping);
        loop {
            tokio::select! {
                reply = &mut ping => {
                    // Include progress since the last poll without waiting past PONG.
                    sample();
                    break reply;
                }
                _ = sleep(Duration::from_millis(50)) => sample(),
            }
        }
    };
    assert!(
        advancements >= 2,
        "the receiving endpoint observed ongoing large-stream progress during the small reply, bytes {} to {peak}",
        before.bytes
    );
    assert_eq!(
        solo["transport"]["connection"],
        reply["transport"]["connection"]
    );
    let sender = pair
        .consumer
        .file_tasks()
        .into_iter()
        .find(|s| s.id == task)
        .unwrap();
    assert_eq!(
        sender.transport.unwrap()["connection"],
        reply["transport"]["connection"]
    );
    eprintln!(
        "MIO145 high_rtt relay_leg_ms=350 relay_bytes_per_second={RELAY_BYTES_PER_SECOND} deadline_ms=5000 solo={} loaded={} progress_start={} progress_end={} samples={advancements}",
        solo["timing"], reply["timing"], before.bytes, peak
    );
    pair.close().await;
    stop.cancel();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace and real tmux"]
async fn expired_first_ready_is_unknown_for_the_tcp_listener_and_terminal_attach() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 1500, ..Default::default()
    };
    let cut = NativeStreamCut::new_policy(true, policy).await;
    let (_, workspace) = terminal_workspace(&cut).await;
    cut.pair.provider.test_pause_terminal_ready(true);
    let opening = cut.pair.consumer.attach_terminal(cut.pair.provider.address(), workspace, 80, 24);
    let interrupt = async {
        wait_until(|| cut.pair.provider.terminal_status()["attachment_process_owners"] == 1).await;
        cut.hold_interruption().await
    };
    let (result, faults) = tokio::join!(opening, interrupt);
    assert_eq!(result.unwrap_err().to_string(), "open_outcome_unknown");
    wait_until(|| cut.listener_stats()["failed"] == 1).await;
    assert_eq!(cut.listener_stats()["last_error"], "open_outcome_unknown");
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    drop(faults);
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn lost_initial_ready_rejoins_the_once_accepted_tcp_target() {
    let mut cut = NativeStreamCut::new_open(true).await;
    let channel = flow(&cut.pair.consumer, Protocol::Tcp)["channel"].clone();
    cut.interrupt_member().await;
    cut.pair.provider.test_pause_forward_ready(false);
    sequence_reply(&mut cut.sender, &mut cut.receiver, 172).await;
    sequence_reply(&mut cut.receiver, &mut cut.sender, 173).await;
    assert!(timeout(Duration::from_millis(150), cut.target.accept()).await.is_err(), "first open has one target accept");
    assert_eq!(cut.listener_stats()["accepted"], 1);
    assert_eq!(cut.listener_stats()["failed"], 0);
    assert_eq!(flow(&cut.pair.consumer, Protocol::Tcp)["channel"], channel);
    for (old, new) in cut.before.iter().zip(cut.status()) {
        assert_ne!(old["connection"], new["connection"]);
    }
    eprintln!("MIO172 first Ready lost after independent target accept, original sockets and channel={channel} on new QUIC");
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn original_open_request(cut: &NativeStreamCut) -> miopunch_native_probe::forwarding::ChannelRequest {
    use miopunch_native_probe::forwarding::{ChannelOrigin, ChannelRequest};
    let connection = cut.pair.consumer.test_member_connection(cut.pair.target.id).await.unwrap();
    let mut origin = [0; 32];
    connection.export_keying_material(&mut origin, b"miopunch-forward-open", &[]).unwrap();
    let displayed = cut.before[0]["stream"].as_str().unwrap();
    let initiator = if displayed.starts_with("client ") { noq_proto::Side::Client } else { noq_proto::Side::Server };
    let index = displayed.rsplit(' ').next().unwrap().parse().unwrap();
    let stream = noq_proto::StreamId::new(initiator, noq_proto::Dir::Bi, index).into();
    ChannelRequest {
        id: flow(&cut.pair.consumer, Protocol::Tcp)["channel"].as_str().unwrap().to_owned(),
        origin: ChannelOrigin { connection: origin, stream },
        resume: false,
        generation: 0,
    }
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn duplicate_open_result(cut: &NativeStreamCut, request: miopunch_native_probe::forwarding::ChannelRequest) -> miopunch_native_probe::forwarding::ChannelReady {
    use miopunch_native_probe::forwarding::{ChannelReady, Open};
    let connection = cut.pair.consumer.test_member_connection(cut.pair.target.id).await.unwrap();
    let mut data = connection.open_bi().await.unwrap();
    let mut control = connection.open_business_control().await.unwrap();
    write_tcp_half(&mut data, &request).await;
    write_tcp_half(&mut control, &request).await;
    let (send, recv) = control.streams();
    let request = serde_json::to_vec(&Open {
        target: cut.target.local_addr().unwrap(), channel: Some(request),
    }).unwrap();
    channel_wire_write(send, &request).await;
    let result = serde_json::from_slice::<ChannelReady>(&channel_wire_read(recv).await).unwrap();
    let mut byte = [0];
    assert!(timeout(IO, recv.read(&mut byte)).await.unwrap().unwrap().is_none(), "a duplicate never becomes a second IO carrier");
    send.finish().unwrap();
    result
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn duplicate_and_delayed_open_leave_one_effective_channel() {
    let mut cut = NativeStreamCut::new_open(true).await;
    // Repeat the first request while its Ready is still paused. The result
    // refers to the same accepted object and cannot grant another IO carrier.
    let request = original_open_request(&cut).await;
    assert!(matches!(duplicate_open_result(&cut, request.clone()).await, miopunch_native_probe::forwarding::ChannelReady::Connected { attached: false }));
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    cut.interrupt_member().await;
    cut.pair.provider.test_pause_forward_ready(false);
    sequence_reply(&mut cut.sender, &mut cut.receiver, 1721).await;
    // A delayed copy of generation zero arrives after the replacement took over.
    assert!(matches!(duplicate_open_result(&cut, request.clone()).await, miopunch_native_probe::forwarding::ChannelReady::Connected { attached: false }));
    let mut resumed = request;
    resumed.generation = 1;
    resumed.resume = true;
    assert!(matches!(duplicate_open_result(&cut, resumed).await, miopunch_native_probe::forwarding::ChannelReady::Connected { attached: false }));
    sequence_reply(&mut cut.receiver, &mut cut.sender, 1722).await;
    assert!(timeout(Duration::from_millis(150), cut.target.accept()).await.is_err());
    assert_eq!(cut.pair.provider.forwarding_status()["active_flows"], 1);
    assert_eq!(cut.listener_stats()["accepted"], 1);
    assert_eq!(cut.listener_stats()["failed"], 0);
    eprintln!("MIO172 duplicate first Open before Ready and delayed generations after replacement return same connected result; one IO owner and one target");
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn lost_open_record_reports_unknown_without_opening_another_target() {
    let mut cut = NativeStreamCut::new_open(true).await;
    let id = flow(&cut.pair.consumer, Protocol::Tcp)["channel"].as_str().unwrap().to_owned();
    let original = original_open_request(&cut).await;
    cut.pair.provider.test_forget_forward_open(&id);
    assert!(matches!(duplicate_open_result(&cut, original).await, miopunch_native_probe::forwarding::ChannelReady::OpenOutcomeUnknown), "a late original Open cannot recreate a lost target record even on the original QUIC");
    assert!(timeout(Duration::from_millis(150), cut.target.accept()).await.is_err());
    cut.interrupt_member().await;
    cut.pair.provider.test_pause_forward_ready(false);
    timeout(Duration::from_secs(60), async {
        while cut.listener_stats()["failed"] != 1 {
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("opening result settles within the node's existing reconnect budget");
    assert_eq!(cut.listener_stats()["last_error"], "open_outcome_unknown");
    let mut byte = [0];
    assert_eq!(timeout(IO, cut.sender.read(&mut byte)).await.unwrap().unwrap(), 0);
    assert!(timeout(Duration::from_millis(150), cut.target.accept()).await.is_err());
    assert_eq!(cut.listener_stats()["accepted"], 1);
    eprintln!("MIO172 lost opening record => public listener.last_error=open_outcome_unknown, original socket EOF, target accept=1");
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn disconnected_channel_accepts_bounded_bytes_while_application_wait_can_cancel() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let faults = cut.hold_interruption().await;
    cut.sender.write_all(&[173; 4096]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = cut.pair.consumer.forwarding_status();
    assert_eq!(
        status["channel_buffers"]["send_bytes"], 4096,
        "the channel accepts application bytes during carrier recovery"
    );
    let mut byte = [0];
    assert!(
        timeout(Duration::from_millis(100), cut.sender.read(&mut byte))
            .await
            .is_err()
    );
    drop(faults);
    cut.broker.unmute_datagrams();
    let mut bytes = [0; 4096];
    timeout(Duration::from_secs(15), cut.receiver.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, [173; 4096]);
    sequence_reply(&mut cut.sender, &mut cut.receiver, 174).await;
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn recovery_expiry_delivers_accepted_unread_tail_before_interruption() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 1200,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    cut.pair.consumer.test_limit_channel_delivery(68);
    cut.receiver.write_all(&[173; 100]).await.unwrap();
    let mut prefix = [0; 60];
    timeout(IO, cut.sender.read_exact(&mut prefix))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prefix, [173; 60]);
    wait_until(|| cut.pair.consumer.forwarding_status()["channel_buffers"]["receive_bytes"] == 40)
        .await;
    let faults = cut.hold_interruption().await;
    let started = Instant::now();
    let mut tail = [0; 40];
    timeout(IO, cut.sender.read_exact(&mut tail))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail, [173; 40]);
    let mut byte = [0];
    assert_eq!(
        timeout(IO, cut.sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    wait_until(|| cut.listener_stats()["failed"] == 1).await;
    assert_eq!(
        cut.listener_stats()["last_error"],
        "business_channel_recovery_expired"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err()
    );
    eprintln!(
        "MIO173 accepted=100 application_before_expiry=60 tail_after_expiry=40 EOF=true elapsed={:?} buffers={}",
        started.elapsed(),
        cut.pair.consumer.forwarding_status()["channel_buffers"]
    );
    drop(faults);
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn healthy_quiet_and_one_way_channels_do_not_spend_recovery_time() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 100,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    sequence_reply(&mut cut.sender, &mut cut.receiver, 173).await;
    for number in 0..5u8 {
        cut.receiver.write_all(&[number; 100]).await.unwrap();
        let mut bytes = [0; 100];
        timeout(IO, cut.sender.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, [number; 100]);
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(cut.status()[0]["connection"], cut.before[0]["connection"]);
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn node_and_channel_limits_backpressure_both_directions_and_release_after_resume() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        channel_bytes: 64 * 1024,
        node_bytes_per_direction: 96 * 1024,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    let listener = cut.pair.consumer.forwarding_status()["listeners"][0]["listen"].clone();
    let address: SocketAddr = serde_json::from_value(listener).unwrap();
    let mut second_sender = TcpStream::connect(address).await.unwrap();
    let (mut second_receiver, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut second_sender, &mut second_receiver, 1).await;
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["send_bytes"] == 0)
    })
    .await;
    let faults = cut.hold_interruption().await;
    cut.sender.write_all(&vec![1; 128 * 1024]).await.unwrap();
    cut.receiver.write_all(&vec![2; 128 * 1024]).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    eprintln!(
        "MIO173 first quota consumer={} provider={}",
        cut.pair.consumer.forwarding_status()["channel_buffers"],
        cut.pair.provider.forwarding_status()["channel_buffers"]
    );
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider].iter().all(|node| {
            node.forwarding_status()["channel_buffers"]["send_bytes"]
                .as_u64()
                .is_some_and(|bytes| (65520..=65552).contains(&bytes))
        })
    })
    .await;
    second_sender.write_all(&[3; 16 * 1024]).await.unwrap();
    second_receiver.write_all(&[4; 16 * 1024]).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    eprintln!(
        "MIO173 spare quota consumer={} provider={}",
        cut.pair.consumer.forwarding_status()["channel_buffers"],
        cut.pair.provider.forwarding_status()["channel_buffers"]
    );
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider].iter().all(|node| {
            node.forwarding_status()["channel_buffers"]["send_bytes"]
                .as_u64()
                .is_some_and(|bytes| (81904..=81936).contains(&bytes))
        })
    })
    .await;
    second_sender.write_all(&[5; 32 * 1024]).await.unwrap();
    second_receiver.write_all(&[6; 32 * 1024]).await.unwrap();
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["send_bytes"] == 98304)
    })
    .await;
    socket2::SockRef::from(&cut.sender)
        .set_send_buffer_size(4096)
        .unwrap();
    let fill = vec![7; 4 * 1024 * 1024];
    assert!(
        timeout(Duration::from_millis(150), cut.sender.write_all(&fill))
            .await
            .is_err(),
        "full channel eventually backpressures the application socket"
    );
    // The cancelled write may have enqueued a prefix in the OS. Verify the
    // independent second channel exactly, and consume the first's known prefix.
    drop(faults);
    cut.broker.unmute_datagrams();
    let started = Instant::now();
    let mut first_out = vec![0; 128 * 1024];
    let mut first_in = vec![0; 128 * 1024];
    let mut second_out = vec![0; 48 * 1024];
    let mut second_in = vec![0; 48 * 1024];
    timeout(Duration::from_secs(20), async {
        tokio::try_join!(
            cut.receiver.read_exact(&mut first_out),
            cut.sender.read_exact(&mut first_in),
            second_receiver.read_exact(&mut second_out),
            second_sender.read_exact(&mut second_in)
        )
        .unwrap();
    })
    .await
    .unwrap();
    assert_eq!(first_out, vec![1; 128 * 1024]);
    assert_eq!(first_in, vec![2; 128 * 1024]);
    assert_eq!(&second_out[..16 * 1024], &[3; 16 * 1024]);
    assert_eq!(&second_out[16 * 1024..], &[5; 32 * 1024]);
    assert_eq!(&second_in[..16 * 1024], &[4; 16 * 1024]);
    assert_eq!(&second_in[16 * 1024..], &[6; 32 * 1024]);
    sequence_reply(&mut second_sender, &mut second_receiver, 173).await;
    for node in [&cut.pair.consumer, &cut.pair.provider] {
        let stats = node.forwarding_status();
        assert!(
            stats["channel_buffers"]["peak_send_bytes"]
                .as_u64()
                .unwrap()
                <= 98304
        );
        assert!(
            stats["channel_buffers"]["peak_receive_bytes"]
                .as_u64()
                .unwrap()
                <= 98304
        );
        assert_eq!(
            flow(node, Protocol::Tcp)["transport"]["connection"],
            stats["flows"][1]["transport"]["connection"],
            "both channels reuse the one admitted member connection"
        );
    }
    eprintln!(
        "MIO173 two-way channel=65536 node=98304 spare=16384 full-write-cancel=true resumed_bytes={} elapsed={:?} budgets={} {}",
        352 * 1024,
        started.elapsed(),
        cut.pair.consumer.forwarding_status()["channel_buffers"],
        cut.pair.provider.forwarding_status()["channel_buffers"]
    );
    drop(second_sender);
    drop(second_receiver);
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn recovery_cancellation_and_target_removal_do_not_revive_original_objects() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let other_target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let other_address = other_target.local_addr().unwrap();
    cut.pair
        .provider
        .enable_forwarding(
            Protocol::Tcp,
            vec![cut.target.local_addr().unwrap(), other_address],
        )
        .await
        .unwrap();
    let listener = cut
        .pair
        .consumer
        .start_forwarding(
            cut.pair.target.clone(),
            Protocol::Tcp,
            other_address,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let mut other_sender = TcpStream::connect(
        serde_json::from_value::<SocketAddr>(listener["listen"].clone()).unwrap(),
    )
    .await
    .unwrap();
    let (mut other_receiver, _) = timeout(IO, other_target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut other_sender, &mut other_receiver, 1).await;
    let faults = cut.hold_interruption().await;
    cut.pair
        .provider
        .enable_forwarding(Protocol::Tcp, vec![other_address])
        .await
        .unwrap();
    wait_until(|| cut.pair.provider.forwarding_status()["active_flows"] == 1).await;
    drop(faults);
    cut.broker.unmute_datagrams();
    timeout(Duration::from_secs(20), async {
        let mut byte = [0];
        assert_eq!(cut.sender.read(&mut byte).await.unwrap(), 0);
        assert_eq!(cut.receiver.read(&mut byte).await.unwrap(), 0);
        sequence_reply(&mut other_sender, &mut other_receiver, 173).await;
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(150), cut.target.accept())
            .await
            .is_err()
    );
    let id = cut.pair.consumer.forwarding_status()["flows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["target"] == serde_json::to_value(other_address).unwrap())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    cut.pair.consumer.cancel_forwarding_flow(&id).await.unwrap();
    let mut byte = [0];
    assert_eq!(
        timeout(IO, other_sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        timeout(IO, other_receiver.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(
        timeout(Duration::from_millis(150), other_target.accept())
            .await
            .is_err()
    );
    eprintln!(
        "MIO173 removed target ends while unaffected target resumes; explicit cancel closes both original sockets with no late accept"
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn unsuccessful_redial_does_not_close_the_original_tcp_channel() {
    use miopunch_native_probe::forwarding::ChannelPolicy;

    let policy = ChannelPolicy { recovery_ms: 12_000, ..Default::default() };
    let mut cut = NativeStreamCut::new_configured(false, policy, |resources| {
        resources.maintenance.standby_member_limit = Some(0);
        resources.maintenance.contact_timeout_ms = 2500;
    }).await;
    cut.learn_contact(0).await;
    let channel = flow(&cut.pair.consumer, Protocol::Tcp)["channel"].clone();
    let faults = cut.hold_interruption().await;
    let started = Instant::now();
    let dialing = || cut.pair.consumer.test_member_dial_pending(cut.pair.target.id);
    wait_until(dialing).await;
    wait_until(|| !dialing()).await;
    assert_eq!(cut.status()[0]["connection"], cut.before[0]["connection"],
        "the first bounded dial completed without acquiring a replacement");
    assert!(timeout(Duration::from_millis(100), cut.sender.read_u8()).await.is_err(),
        "an unsuccessful dial must neither end the original socket nor fabricate data");
    drop(faults);
    cut.broker.unmute_datagrams();
    sequence_reply(&mut cut.sender, &mut cut.receiver, 245).await;
    assert!(started.elapsed() < Duration::from_secs(12));
    assert_eq!(flow(&cut.pair.consumer, Protocol::Tcp)["channel"], channel);
    assert_ne!(cut.status()[0]["connection"], cut.before[0]["connection"]);
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    assert_eq!(cut.listener_stats()["accepted"], 1);
    assert_eq!(cut.listener_stats()["failed"], 0);
    eprintln!("MIO245 one redial completed without a carrier; recovery retained the original socket and succeeded in {:?}", started.elapsed());
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn replacement_ready_handshake_cannot_restart_the_recovery_deadline() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 12000,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    cut.pair.provider.test_pause_forward_ready(true);
    let faults = cut.hold_interruption().await;
    let started = Instant::now();
    drop(faults);
    cut.broker.unmute_datagrams();
    wait_until(|| cut.status()[0]["connection"] != cut.before[0]["connection"]).await;
    let replaced = started.elapsed();
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_secs(14), cut.sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(
        started.elapsed() < Duration::from_secs(14),
        "replacement before Ready keeps the same recovery cutoff"
    );
    wait_until(|| cut.listener_stats()["failed"] == 1).await;
    assert_eq!(
        cut.listener_stats()["last_error"],
        "business_channel_recovery_expired"
    );
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err()
    );
    eprintln!(
        "MIO173 new QUIC after={replaced:?}, paused Ready expired once at={:?}, original target accepts=1",
        started.elapsed()
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn one_sided_reconciliation_cannot_reset_the_recovery_window() {
    use miopunch_native_probe::forwarding::ChannelPolicy;

    let policy = ChannelPolicy { recovery_ms: 12_000, ..Default::default() };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    let consumer = &cut.pair.consumer;
    let forward = flow(consumer, Protocol::Tcp);
    let id = forward["id"].as_str().unwrap();
    let policy_start = consumer.test_forward_reconciliation();
    cut.pair.provider.test_pause_forward_reconciliation(true);
    let faults = cut.hold_interruption().await;
    let started = Instant::now();
    drop(faults);
    cut.broker.unmute_datagrams();
    wait_until(|| consumer.test_forward_reconciliation().0 > policy_start.0).await;
    let first = cut.status()[0].clone();
    assert_ne!(first["connection"], cut.before[0]["connection"]);
    assert_eq!(consumer.test_forward_reconciliation().1, policy_start.1 + 1);
    assert!(consumer.test_interrupt_forward_control(id));
    wait_until(|| consumer.test_forward_reconciliation().0 >= policy_start.0 + 2).await;
    let second = cut.status()[0].clone();
    assert_eq!(second["connection"], first["connection"], "the second fault only cuts control");
    assert_ne!(second["control_stream"], first["control_stream"]);
    assert_eq!(consumer.test_forward_reconciliation().1, policy_start.1 + 1,
        "receiving a snapshot while the other endpoint cannot apply ours must retain the original deadline");
    assert_eq!(timeout(Duration::from_secs(14), cut.sender.read(&mut [0])).await.unwrap().unwrap(), 0);
    assert!((Duration::from_secs(10)..Duration::from_secs(14)).contains(&started.elapsed()));
    wait_until(|| cut.listener_stats()["failed"] == 1).await;
    assert_eq!(cut.listener_stats()["last_error"], "business_channel_recovery_expired");
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    eprintln!("MIO245 both replacement data/control pairs arrived on one healthy QUIC; two one-sided snapshots used one recovery window ({:?})", started.elapsed());
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn old_unreported_progress_cannot_reach_the_new_tcp_carrier() {
    let mut cut = NativeStreamCut::new().await;
    let consumer = &cut.pair.consumer;
    let provider = &cut.pair.provider;
    let forward = flow(consumer, Protocol::Tcp);
    let id = forward["id"].as_str().unwrap();
    wait_until(|| consumer.test_channel_buffers()["send_bytes"] == 0).await;
    let suppressed = provider.test_pause_channel_progress(true);
    let prefix = [0x6a; 4096];
    let mut received = [0; 4096];
    cut.sender.write_all(&prefix).await.unwrap();
    timeout(IO, cut.receiver.read_exact(&mut received)).await.unwrap().unwrap();
    assert_eq!(received, prefix);
    wait_until(|| provider.test_pause_channel_progress(true) > suppressed).await;
    assert_eq!(consumer.test_channel_buffers()["send_bytes"], prefix.len());
    assert!(consumer.test_interrupt_forward_control(id));
    wait_until(|| cut.status()[0]["control_stream"] != cut.before[0]["control_stream"]
        && consumer.test_channel_buffers()["send_bytes"] == 0).await;
    for (before, after) in cut.before.iter().zip(cut.status()) {
        assert_eq!(before["connection"], after["connection"]);
        assert_ne!(before["control_stream"], after["control_stream"]);
    }
    provider.test_pause_channel_progress(false);
    sequence_reply(&mut cut.sender, &mut cut.receiver, 245).await;
    sequence_reply(&mut cut.receiver, &mut cut.sender, 246).await;
    assert!(timeout(Duration::from_millis(100), cut.target.accept()).await.is_err());
    assert_eq!(cut.listener_stats()["accepted"], 1);
    assert_eq!(cut.listener_stats()["failed"], 0);
    eprintln!("MIO245 old control had a parked ACK for 4096 independently read bytes; only the replacement reconciled it, and unpausing delivered exact next input and output");
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn service_revocation_during_recovery_cancels_only_the_denied_service() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let faults = cut.hold_interruption().await;
    let provider_id = cut.pair.provider.status().await.node.node_id;
    cut.pair
        .provider
        .set_service_rule(
            provider_id,
            Service::TcpForward,
            None,
            ServiceRule {
                members: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_until(|| cut.pair.provider.forwarding_status()["active_flows"] == 0).await;
    let mut byte = [0];
    assert_eq!(
        timeout(IO, cut.receiver.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    drop(faults);
    cut.broker.unmute_datagrams();
    assert_eq!(
        timeout(Duration::from_secs(20), cut.sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err()
    );
    let pong = timeout(
        Duration::from_secs(20),
        cut.pair.consumer.ping(cut.pair.provider.address()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(pong["transport"]["connection"].is_u64());
    eprintln!(
        "MIO173 revoked TCP during recovery ends both sockets, no late target accept, authorized ping still works"
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace and real guest expiry"]
async fn scoped_guest_expiry_during_outage_retires_its_original_target() {
    let relay = relay().await;
    let url = relay.http_url().unwrap();
    let pair = Pair::admit(url.clone()).await;
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider
        .enable_forwarding(Protocol::Tcp, vec![destination])
        .await
        .unwrap();
    let expires = service_policy::now() + 20;
    let invitation = pair
        .provider
        .issue_service_guest(pair.target.clone(), Service::TcpForward, expires)
        .await
        .unwrap();
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&url)],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    let guest = NativeClient::join_guest_with_resources(
        pair.root.path().join("guest"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    assert_eq!(guest.redeem_guest().await.unwrap()["stage"], "GuestActive");
    let listener = guest
        .start_forwarding(
            pair.target.clone(),
            Protocol::Tcp,
            destination,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let mut sender = TcpStream::connect(
        serde_json::from_value::<SocketAddr>(listener["listen"].clone()).unwrap(),
    )
    .await
    .unwrap();
    let (mut receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut sender, &mut receiver, 173).await;
    assert!(service_policy::now() < expires);
    let fault = PortBlackhole::new(url.port_or_known_default().unwrap());
    while service_policy::now() <= expires {
        sleep(Duration::from_millis(100)).await;
    }
    wait_until(|| pair.provider.forwarding_status()["active_flows"] == 0).await;
    let mut byte = [0];
    assert_eq!(
        timeout(IO, receiver.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    drop(fault);
    assert!(
        guest
            .start_forwarding(
                pair.target.clone(),
                Protocol::Tcp,
                destination,
                (Ipv4Addr::LOCALHOST, 0).into()
            )
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(150), target.accept())
            .await
            .is_err()
    );
    assert!(
        timeout(
            Duration::from_secs(20),
            pair.consumer.ping(pair.target.clone())
        )
        .await
        .unwrap()
        .is_ok()
    );
    eprintln!(
        "MIO173 guest actual expiry={expires}, target closed during relay blackout, no late accept, member ping allowed"
    );
    guest.close().await.unwrap();
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn reliable_channel_defaults_have_measured_bidirectional_progress_and_bounded_memory() {
    let mut cut = NativeStreamCut::new().await;
    let before = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let before_rss = before
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .unwrap_or("RSS unavailable");
    let count = 4 * 1024 * 1024;
    let outgoing: Vec<_> = (0..count).map(|n| (n % 251) as u8).collect();
    let incoming: Vec<_> = (0..count).map(|n| (n % 239) as u8).collect();
    let mut out_read = vec![0; count];
    let mut in_read = vec![0; count];
    let started = Instant::now();
    {
        let (mut consumer_read, mut consumer_write) = cut.sender.split();
        let (mut provider_read, mut provider_write) = cut.receiver.split();
        timeout(Duration::from_secs(30), async {
            tokio::try_join!(
                consumer_write.write_all(&outgoing),
                provider_write.write_all(&incoming),
                consumer_read.read_exact(&mut in_read),
                provider_read.read_exact(&mut out_read)
            )
            .unwrap();
        })
        .await
        .unwrap();
    }
    assert_eq!(out_read, outgoing);
    assert_eq!(in_read, incoming);
    let elapsed = started.elapsed();
    let after = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let after_rss = after
        .lines()
        .filter(|line| line.starts_with("VmRSS:") || line.starts_with("VmHWM:"))
        .collect::<Vec<_>>();
    eprintln!(
        "MIO173 measured duplex bytes={} elapsed={elapsed:?} bytes_per_second={} RSS_before={before_rss} RSS_after={after_rss:?} budget_consumer={} budget_provider={}",
        2 * count,
        (2 * count) as f64 / elapsed.as_secs_f64(),
        cut.pair.consumer.forwarding_status()["channel_buffers"],
        cut.pair.provider.forwarding_status()["channel_buffers"]
    );
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn receive_node_quota_is_shared_and_released_by_application_delivery() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        channel_bytes: 64 * 1024,
        node_bytes_per_direction: 96 * 1024,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    let address: SocketAddr = serde_json::from_value(
        cut.pair.consumer.forwarding_status()["listeners"][0]["listen"].clone(),
    )
    .unwrap();
    let mut sender2 = TcpStream::connect(address).await.unwrap();
    let (mut receiver2, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut sender2, &mut receiver2, 1).await;
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["send_bytes"] == 0)
    })
    .await;
    cut.pair.consumer.test_limit_channel_delivery(8);
    cut.pair.provider.test_limit_channel_delivery(8);
    cut.sender.write_all(&vec![1; 64 * 1024]).await.unwrap();
    cut.receiver.write_all(&vec![2; 64 * 1024]).await.unwrap();
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["receive_bytes"] == 65536)
    })
    .await;
    sender2.write_all(&vec![3; 48 * 1024]).await.unwrap();
    receiver2.write_all(&vec![4; 48 * 1024]).await.unwrap();
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["receive_bytes"] == 98304)
    })
    .await;
    cut.pair.consumer.test_limit_channel_delivery(0);
    cut.pair.provider.test_limit_channel_delivery(0);
    let mut a = vec![0; 64 * 1024];
    let mut b = vec![0; 64 * 1024];
    let mut c = vec![0; 48 * 1024];
    let mut d = vec![0; 48 * 1024];
    timeout(IO, async {
        tokio::try_join!(
            cut.receiver.read_exact(&mut a),
            cut.sender.read_exact(&mut b),
            receiver2.read_exact(&mut c),
            sender2.read_exact(&mut d)
        )
        .unwrap();
    })
    .await
    .unwrap();
    assert_eq!(a, vec![1; 64 * 1024]);
    assert_eq!(b, vec![2; 64 * 1024]);
    assert_eq!(c, vec![3; 48 * 1024]);
    assert_eq!(d, vec![4; 48 * 1024]);
    wait_until(|| {
        [&cut.pair.consumer, &cut.pair.provider]
            .iter()
            .all(|node| node.forwarding_status()["channel_buffers"]["receive_bytes"] == 0)
    })
    .await;
    sequence_reply(&mut sender2, &mut receiver2, 173).await;
    eprintln!(
        "MIO173 receive pool at capacity=98304 both directions; application release drained exact bytes and next sequence"
    );
    drop(sender2);
    drop(receiver2);
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
#[ignore = "explicit eight-flow default quota measurement with real tmux"]
async fn terminal_uses_its_shared_reserve_while_eight_forwarding_channels_hold_the_base_pool() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalProvider, TerminalRequest};
    let relay = relay().await;
    let pair = Box::pin(Pair::admit(relay.http_url().unwrap())).await;
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider
        .enable_forwarding(Protocol::Tcp, vec![destination])
        .await
        .unwrap();
    let directory = pair.root.path().join("quota-terminal");
    pair.provider
        .enable_terminal(TerminalProvider {
            directory: directory.to_str().unwrap().into(),
            distribution: None,
        })
        .await
        .unwrap();
    pair.consumer
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    let workspace = pair
        .consumer
        .request_terminal(pair.target.clone(), TerminalRequest::Create)
        .await
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let listener = pair
        .consumer
        .start_forwarding(
            pair.target.clone(),
            Protocol::Tcp,
            destination,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let mut idle = Vec::new();
    for index in 0..4 {
        let workspace = if index == 0 {
            workspace.clone()
        } else {
            pair.consumer
                .request_terminal(pair.target.clone(), TerminalRequest::Create)
                .await.unwrap()["workspace"].as_str().unwrap().to_owned()
        };
        let attached = pair.consumer
            .attach_terminal(pair.provider.address(), workspace.clone(), 80, 24)
            .await.unwrap();
        idle.push((attached["id"].as_str().unwrap().to_owned(), workspace));
    }
    let (id, workspace) = &idle[3];
    let id = id.as_str();
    let address: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
    let mut peers = Vec::new();
    for index in 0..8 {
        let mut sender = TcpStream::connect(address).await.unwrap();
        let (mut receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
        sequence_reply(&mut sender, &mut receiver, index).await;
        peers.push((sender, receiver));
    }
    let directions = [&pair.consumer, &pair.provider];
    let quota = NativeClient::test_channel_buffers;
    let snapshot = || directions.map(|node| {
        let status = node.forwarding_status();
        let connections = status["flows"].as_array().unwrap().iter()
            .map(|flow| flow["transport"]["connection"].clone()).collect::<Vec<_>>();
        serde_json::json!({"connections": connections, "buffers": status["channel_buffers"]})
    });
    let wait = |phase: &'static str, check: fn(&serde_json::Value, &serde_json::Value) -> bool| {
        let snapshot = &snapshot;
        async move {
            timeout(IO, async {
                loop {
                    let [consumer, provider] = directions.map(quota);
                    if check(&consumer, &provider) { break; }
                    sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap_or_else(|_| panic!("{phase}: {:?}", snapshot()));
        }
    };
    // Each warmup writes eight bytes in both directions. Free both pending
    // tails before freezing their ACKs, or those setup bytes occupy the pool.
    wait("both warmup send tails acknowledged", |consumer, provider| {
        [consumer, provider].into_iter().all(|buffers| buffers["send_bytes"] == 0)
    }).await;
    for node in directions {
        assert_eq!(quota(node)["terminal_receive_reserved_bytes"], 0,
            "opening four idle terminals must not reserve terminal credit");
    }
    pair.consumer.test_limit_channel_delivery(8);
    pair.consumer.test_pause_channel_progress(true);
    pair.provider.test_limit_channel_delivery(8);
    pair.provider.test_pause_channel_progress(true);
    let payload = vec![0x55; 256 * 1024];
    let reverse_payload = vec![0x77; payload.len()];
    for (sender, receiver) in &mut peers {
        sender.write_all(&payload).await.unwrap();
        receiver.write_all(&reverse_payload).await.unwrap();
    }
    wait("eight forwarding channels fill both base pools", |consumer, provider| {
        [consumer, provider].into_iter().all(|buffers| {
            buffers["forwarding_send_bytes"] == 2 * 1024 * 1024
                && buffers["forwarding_receive_reserved_bytes"] == 2 * 1024 * 1024
                && buffers["receive_bytes"] == 2 * 1024 * 1024
        })
    }).await;
    let effect = directory.join(&workspace).join("quota-effect");
    let start = Instant::now();
    pair.consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: b"printf released > quota-effect; printf 'QUOTA_'; printf 'EXECUTED\n'\n"
                    .to_vec(),
            },
        )
        .await
        .unwrap();
    timeout(Duration::from_millis(1000), async {
        while !effect.exists() {
            sleep(Duration::from_millis(5)).await;
        }
        terminal_literal(&pair.consumer, id, b"QUOTA_EXECUTED").await;
    })
    .await
    .expect("terminal command and echo proceed while forwarding remains full");
    assert_eq!(std::fs::read(&effect).unwrap(), b"released");
    wait("first echo leaves a reusable window in both directions", |consumer, provider| {
        [consumer, provider].into_iter().all(|buffers| {
            matches!(buffers["terminal_receive_reserved_bytes"].as_u64(), Some(3073..=4096))
        })
    }).await;
    let primed = directions.map(quota);
    assert_eq!(primed[0]["terminal_receive_need_frames"], 0,
        "the first real command must carry enough return credit for the reply");
    for index in 0..6 {
        let command = format!("printf 'REUSE_'; printf '{index}\\n'\n");
        pair.consumer.send_terminal(id, TerminalInput::Bytes { data: command.into_bytes() })
            .await.unwrap();
        let echo = format!("REUSE_{index}");
        timeout(IO, terminal_literal(&pair.consumer, id, echo.as_bytes())).await.unwrap();
    }
    for (node, before) in directions.into_iter().zip(primed) {
        let after = quota(node);
        assert!(after["terminal_quic_arrived_offset"].as_u64().unwrap()
            > before["terminal_quic_arrived_offset"].as_u64().unwrap());
        assert_eq!(after["terminal_receive_need_frames"], before["terminal_receive_need_frames"]);
        assert_eq!(after["terminal_send_grant_frames"], before["terminal_send_grant_frames"]);
    }
    for node in [&pair.consumer, &pair.provider] {
        let buffers = node.forwarding_status()["channel_buffers"].clone();
        assert_eq!(buffers["forwarding_send_bytes"], 2 * 1024 * 1024);
        assert_eq!(
            buffers["forwarding_receive_reserved_bytes"],
            2 * 1024 * 1024
        );
        assert!(buffers["peak_send_bytes"].as_u64().unwrap() > 2 * 1024 * 1024);
        assert!(buffers["peak_send_bytes"].as_u64().unwrap() <= 2 * 1024 * 1024 + 4096);
        assert!(buffers["peak_receive_reserved_bytes"].as_u64().unwrap() <= 2 * 1024 * 1024 + 4096);
    }
    eprintln!(
        "DEFAULT_QUOTA base_bytes=2097152 extra_terminal_bytes=4096 eight_duplex_forwardings_stalled=true command_and_echo_ms={}",
        start.elapsed().as_millis()
    );
    for node in [&pair.consumer, &pair.provider] {
        node.test_pause_channel_progress(false);
        node.test_limit_channel_delivery(0);
    }
    let mut observed = vec![0; payload.len()];
    for (sender, receiver) in &mut peers {
        receiver.read_exact(&mut observed).await.unwrap();
        assert_eq!(observed, payload);
        sender.read_exact(&mut observed).await.unwrap();
        assert_eq!(observed, reverse_payload);
    }
    for (id, workspace) in idle {
        pair.consumer.detach_terminal(&id).await.unwrap();
        pair.consumer
            .request_terminal(pair.provider.address(), TerminalRequest::End { workspace })
            .await
            .unwrap();
    }
    drop(peers);
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn bounded_exchange_fin_reaches_a_blocked_target_after_its_early_reply() {
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    socket2::SockRef::from(&target).set_recv_buffer_size(2048).unwrap();
    pair.provider.test_forwarding_target_send_buffer(2048);
    let destination = target.local_addr().unwrap();
    pair.provider.enable_forwarding(Protocol::Tcp, vec![destination]).await.unwrap();
    let payload: Vec<_> = (0..60 * 1024).map(|offset| (offset % 251) as u8).collect();
    let run = pair.consumer.forward_exchange(pair.target.clone(), Protocol::Tcp, destination, &payload, 5);
    let target_io = async {
        let (mut socket, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
        socket.write_all(b"early").await.unwrap();
        wait_until(|| pair.provider.test_forwarding_target_write_waits() > 0).await;
        // A succeeding exchange before the target resumes would cancel bytes.
        sleep(Duration::from_millis(150)).await;
        let mut observed = vec![0; payload.len()];
        timeout(IO, socket.read_exact(&mut observed)).await.unwrap().unwrap();
        assert_eq!(observed, payload);
        assert_eq!(timeout(IO, socket.read(&mut [0])).await.unwrap().unwrap(), 0);
        socket
    };
    {
        tokio::pin!(run, target_io);
        let socket = tokio::select! {
            biased;
            socket = &mut target_io => socket,
            result = &mut run => panic!("exchange finished before delivering the request tail and EOF: {result:?}"),
        };
        // Do not close the target's response half to complete a bounded exchange.
        assert_eq!(timeout(IO, run).await.unwrap().unwrap(), b"early");
        drop(socket);
    }
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn full_receive_quota_does_not_block_the_reading_reverse_direction() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        channel_bytes: 64 * 1024,
        node_bytes_per_direction: 96 * 1024,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    let address: SocketAddr = serde_json::from_value(
        cut.pair.consumer.forwarding_status()["listeners"][0]["listen"].clone(),
    ).unwrap();
    let mut sender2 = TcpStream::connect(address).await.unwrap();
    let (mut receiver2, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut sender2, &mut receiver2, 1).await;
    let mut active_sender = TcpStream::connect(address).await.unwrap();
    let (mut active_receiver, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut active_sender, &mut active_receiver, 1).await;
    cut.pair.consumer.test_limit_channel_delivery(8);
    cut.receiver.write_all(&vec![1; 64 * 1024]).await.unwrap();
    receiver2.write_all(&vec![2; 32 * 1024]).await.unwrap();
    wait_until(|| cut.pair.consumer.forwarding_status()["channel_buffers"]["receive_bytes"] == 98304).await;
    active_receiver.write_all(b"blocked download").await.unwrap();
    // Let this DATA reach the quota wait before its later reverse ACKs.
    sleep(Duration::from_millis(100)).await;
    let outgoing: Vec<_> = (0..192 * 1024).map(|n| (n % 251) as u8).collect();
    let mut observed = vec![0; outgoing.len()];
    let blocked_payload = vec![0x46; 8 * 1024 * 1024];
    socket2::SockRef::from(&active_receiver).set_send_buffer_size(8192).unwrap();
    let mut first = vec![0; 64 * 1024];
    let mut second = vec![0; 32 * 1024];
    let mut tail = vec![0; b"blocked download".len() + blocked_payload.len()];
    {
        let (mut active_read, mut active_write) = active_receiver.split();
        let blocked = active_write.write_all(&blocked_payload);
        tokio::pin!(blocked);
        assert!(timeout(Duration::from_millis(150), &mut blocked).await.is_err(),
            "a real TCP writer waits while its application peer is stopped");
        let reverse = timeout(Duration::from_secs(3), async {
            tokio::try_join!(
                active_sender.write_all(&outgoing),
                active_read.read_exact(&mut observed)
            ).unwrap();
        }).await;
        if reverse.is_err() {
            eprintln!("reverse quota diagnostic consumer={} provider={} received_prefix={}",
                cut.pair.consumer.forwarding_status(), cut.pair.provider.forwarding_status(),
                observed.iter().rposition(|byte| *byte != 0).map_or(0, |index| index + 1));
        }
        reverse.expect("reverse DATA stalled behind the full receive quota despite a reading application");
        assert_eq!(observed, outgoing);

        let ids = |node: &NativeClient| {
            node.forwarding_status()["flows"].as_array().unwrap().iter()
                .map(|flow| flow["id"].as_str().unwrap().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = ids(&cut.pair.consumer);
        let mut independent = TcpStream::connect(address).await.unwrap();
        let (mut independent_target, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
        let payload = b"another business flow is not waiting for the parked direction";
        independent.write_all(payload).await.unwrap();
        let mut independent_observed = vec![0; payload.len()];
        timeout(IO, independent_target.read_exact(&mut independent_observed)).await.unwrap().unwrap();
        assert_eq!(independent_observed, payload);
        let after = ids(&cut.pair.consumer);
        let mut added = after.difference(&before);
        let cancel = added.next().unwrap();
        assert!(added.next().is_none());
        cut.pair.consumer.cancel_forwarding_flow(cancel).await.unwrap();
        let mut end = [0];
        assert_eq!(timeout(IO, independent_target.read(&mut end)).await.unwrap().unwrap(), 0);
        assert_eq!(cut.pair.consumer.forwarding_status()["channel_buffers"]["receive_bytes"], 98304);

        cut.pair.consumer.test_limit_channel_delivery(0);
        let drain = async {
            timeout(IO, async {
                tokio::try_join!(
                    cut.sender.read_exact(&mut first), sender2.read_exact(&mut second),
                    active_sender.read_exact(&mut tail[..16]),
                ).unwrap();
            }).await.unwrap();
            active_sender.read_exact(&mut tail[16..]).await
        };
        timeout(Duration::from_secs(20), async {
            tokio::try_join!(drain, &mut blocked).unwrap();
        }).await.unwrap();
    }
    assert_eq!(first, vec![1; 64 * 1024]);
    assert_eq!(second, vec![2; 32 * 1024]);
    assert_eq!(&tail[..16], b"blocked download");
    assert_eq!(&tail[16..], blocked_payload);
    sequence_reply(&mut active_sender, &mut active_receiver, 15).await;
    eprintln!("architecture #15: consumer receive quota held at 98304 while provider continuously read 196608 reverse bytes; retained download drained exactly once");
    drop((sender2, receiver2, active_sender, active_receiver));
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
#[ignore = "explicit cross-connection credit measurement with real tmux"]
async fn two_member_connections_share_and_reassign_actual_receive_credit() {
    const WINDOW: usize = 64 * 1024;
    let relay = relay().await;
    let relay_url = relay.http_url().unwrap();
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&relay_url)],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    resources.business_channel = miopunch_native_probe::forwarding::ChannelPolicy {
        channel_bytes: WINDOW,
        node_bytes_per_direction: WINDOW,
        ..Default::default()
    };
    let pair = Pair::admit_with_resources(resources.clone()).await;
    let invitation = pair.provider.issue_precode(service_policy::now() + 300, Some(1)).await.unwrap();
    let other = NativeClient::join_with_resources(
        pair.root.path().join("another-consumer"), &invitation, Ipv4Addr::LOCALHOST, resources,
    ).await.unwrap();
    assert_eq!(other.request_admission(&invitation).await.unwrap(), AdmissionStage::Complete);
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider.enable_forwarding(Protocol::Tcp, vec![destination]).await.unwrap();
    let provider = iroh::EndpointAddr::new(pair.provider.address().id).with_relay_url(relay_url);
    let mut connected = Vec::new();
    for consumer in [&pair.consumer, &other] {
        let listener = consumer.start_forwarding(
            provider.clone(), Protocol::Tcp, destination, (Ipv4Addr::LOCALHOST, 0).into(),
        ).await.unwrap();
        let listen: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
        let sender = TcpStream::connect(listen).await.unwrap();
        let (receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
        connected.push((sender, receiver));
    }
    let ((mut first, mut first_target), (mut second, mut second_target)) =
        (connected.remove(0), connected.remove(0));
    let before = pair.provider.forwarding_status();
    let flows = before["flows"].as_array().unwrap();
    assert_eq!(flows.len(), 2);
    assert_ne!(flows[0]["transport"]["connection"], flows[1]["transport"]["connection"]);
    assert_eq!(before["channel_buffers"]["receive_reserved_bytes"], 0);
    let channel_for = |consumer: &NativeClient| flows.iter().find(|f| f["peer"] == consumer.address().id.to_string())
        .unwrap()["channel"].as_str().unwrap().to_owned();
    let first_channel = channel_for(&pair.consumer);
    let second_channel = channel_for(&other);
    let initial = pair.provider.test_forwarding_receive_windows();

    // One byte activates a warm QUIC lease. After the application reads that
    // byte, the other 65,535 have been granted but have never reached QUIC.
    first.write_all(&[0x91]).await.unwrap();
    let mut sample = [0];
    timeout(IO, first_target.read_exact(&mut sample)).await.unwrap().unwrap();
    assert_eq!(sample, [0x91]);
    wait_until(|| {
        let quota = &pair.provider.forwarding_status()["channel_buffers"];
        quota["receive_bytes"] == 0
            && quota["receive_promised_not_arrived_bytes"] == WINDOW - 1
            && quota["receive_quic_accounted_bytes"] == 0
    }).await;

    // The other QUIC cannot borrow those same bytes until the idle first
    // sender has fenced its lease. It neither ends nor rebuilds that flow.
    let payload: Vec<_> = (0..WINDOW).map(|offset| (offset % 251) as u8).collect();
    let mut observed = vec![0; WINDOW];
    timeout(IO, async {
        tokio::try_join!(second.write_all(&payload), second_target.read_exact(&mut observed)).unwrap();
    }).await.unwrap();
    assert_eq!(observed, payload);
    let quota = &pair.provider.forwarding_status()["channel_buffers"];
    assert_eq!(quota["peak_receive_reserved_bytes"], WINDOW);
    // Reading the final byte releases the retained data, not credit that
    // QUIC still permits on the active stream. Reconcile the real offsets.
    wait_until(|| {
        let quota = pair.provider.test_channel_buffers();
        let windows = pair.provider.test_forwarding_receive_windows();
        let first = &windows[&first_channel];
        let second = &windows[&second_channel];
        let unspent = second.granted - second.arrived;
        first.granted == first.arrived && first.arrived - initial[&first_channel].arrived == 1
            && second.arrived - initial[&second_channel].arrived == WINDOW as u64
            && quota["receive_bytes"] == 0 && quota["receive_quic_accounted_bytes"] == 0
            && quota["receive_promised_not_arrived_bytes"] == unspent
            && quota["receive_reserved_bytes"] == unspent
    }).await;
    // A drained, active QUIC stream should have room for the next burst
    // before its sender writes again. No additional application data is
    // offered until we see that credit on the receiver's real stream.
    wait_until(|| {
        let windows = pair.provider.test_forwarding_receive_windows();
        let stream = &windows[&second_channel];
        stream.granted - stream.arrived >= WINDOW as u64 / 2
    }).await;
    sequence_reply(&mut second, &mut second_target, 243).await;
    eprintln!("MIO244 distinct_connections=true idle_forward_credit=65535 peer_readback=65536 peak_node_commitment=65536");
    sequence_reply(&mut first, &mut first_target, 244).await;
    let after = pair.provider.forwarding_status();
    for flow in flows {
        assert!(after["flows"].as_array().unwrap().iter().any(|next| {
            flow["channel"] == next["channel"] && flow["transport"]["connection"] == next["transport"]["connection"]
        }));
    }
    use miopunch_native_probe::terminal::{TerminalInput, TerminalProvider, TerminalRequest};
    let directory = pair.root.path().join("two-connection-terminal");
    pair.provider.enable_terminal(TerminalProvider {
        directory: directory.to_str().unwrap().into(), distribution: None,
    }).await.unwrap();
    pair.provider.test_limit_channel_delivery(1);
    first.write_all(&vec![0x42; WINDOW]).await.unwrap();
    wait_until(|| {
        let buffers = &pair.provider.forwarding_status()["channel_buffers"];
        buffers["forwarding_receive_reserved_bytes"] == WINDOW && buffers["receive_bytes"] == WINDOW
    }).await;
    let mut attachments = Vec::new();
    for consumer in [&pair.consumer, &other] {
        let workspace = consumer.request_terminal(provider.clone(), TerminalRequest::Create)
            .await.unwrap()["workspace"].as_str().unwrap().to_owned();
        let attachment = consumer.attach_terminal(provider.clone(), workspace.clone(), 80, 24)
            .await.unwrap();
        attachments.push((consumer, attachment["id"].as_str().unwrap().to_owned(), workspace));
    }
    assert_eq!(pair.provider.forwarding_status()["channel_buffers"]["terminal_receive_reserved_bytes"], 0);
    // A real forwarding writer also wants the full base pool. It cannot
    // borrow terminal-only bytes or force each short command to renegotiate them.
    let pending = b"pending ordinary bytes";
    second.write_all(pending).await.unwrap();
    wait_until(|| pair.provider.test_channel_buffers()["forwarding_receive_waiters"] == 1).await;
    let (consumer, id, _) = &attachments[0];
    consumer.send_terminal(id, TerminalInput::Bytes {
        data: b"printf 'LEASE_'; printf 'PRIMED\\n'\n".to_vec(),
    }).await.unwrap();
    terminal_literal(consumer, id, b"LEASE_PRIMED").await;
    let buffers = || pair.provider.test_channel_buffers();
    wait_until(|| matches!(buffers()["terminal_receive_reserved_bytes"].as_u64(), Some(3073..=4096))).await;
    let before = buffers();
    assert_eq!(before["forwarding_receive_waiters"], 1);
    timeout(IO, async {
        let command = |index: usize| {
            let (consumer, id, workspace) = &attachments[index];
            let directory = &directory;
            async move {
                // The second connection must cross the remaining <1 KiB of
                // unreserved space while the first connection is still open.
                let mut data = if index == 1 { vec![b' '; 2048] } else { Vec::new() };
                data.extend_from_slice(b"printf credited > credit-effect; printf 'CREDIT_'; printf 'RETURNED\\n'\n");
                consumer.send_terminal(id, TerminalInput::Bytes { data }).await.unwrap();
                terminal_literal(consumer, id, b"CREDIT_RETURNED").await;
                assert_eq!(std::fs::read(directory.join(workspace).join("credit-effect")).unwrap(), b"credited");
            }
        };
        tokio::join!(command(0), command(1));
    }).await.unwrap();
    let quota = &buffers();
    assert!(quota["terminal_settled_epochs"].as_u64().unwrap()
        > before["terminal_settled_epochs"].as_u64().unwrap(),
        "the provider must see a fenced old epoch before reusing its credit: {before} -> {quota}");
    eprintln!("MIO244 cross-connection terminal credit before={before} after={quota}");
    assert_eq!(quota["forwarding_receive_reserved_bytes"], WINDOW);
    assert!(quota["peak_receive_reserved_bytes"].as_u64().unwrap() > WINDOW as u64);
    assert!(quota["peak_receive_reserved_bytes"].as_u64().unwrap() <= (WINDOW + 4096) as u64);
    pair.provider.test_limit_channel_delivery(0);
    let mut held = vec![0; WINDOW];
    timeout(IO, first_target.read_exact(&mut held)).await.unwrap().unwrap();
    assert_eq!(held, vec![0x42; WINDOW]);
    let mut released = vec![0; pending.len()];
    timeout(IO, second_target.read_exact(&mut released)).await.unwrap().unwrap();
    assert_eq!(released, pending);
    for (consumer, id, workspace) in attachments {
        consumer.detach_terminal(&id).await.unwrap();
        consumer.request_terminal(provider.clone(), TerminalRequest::End { workspace }).await.unwrap();
    }
    drop((first, first_target, second, second_target));
    wait_until(|| pair.provider.test_channel_buffers()["receive_reserved_bytes"] == 0).await;
    other.close().await.unwrap();
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn channel_wire_read(recv: &mut iroh::endpoint::RecvStream) -> Vec<u8> {
    let mut length = [0; 4];
    timeout(IO, recv.read_exact(&mut length)).await.unwrap().unwrap();
    let mut record = vec![0; u32::from_be_bytes(length) as usize];
    timeout(IO, recv.read_exact(&mut record)).await.unwrap().unwrap();
    record
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn channel_wire_write(send: &mut iroh::endpoint::SendStream, record: &[u8]) {
    send.write_all(&(record.len() as u32).to_be_bytes()).await.unwrap();
    send.write_all(record).await.unwrap();
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn write_tcp_half(
    stream: &mut iroh::endpoint::MemberStream,
    request: &miopunch_native_probe::forwarding::ChannelRequest,
) {
    let mut header = vec![9]; // Paired TCP service tag.
    header.extend(hex::decode(&request.id).unwrap());
    header.extend(request.generation.to_be_bytes());
    header.push(u8::from(request.resume));
    stream.streams().0.write_all(&header).await.unwrap();
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn full_provider_declines_new_tcp_pair_without_rejecting_a_live_flow() {
    use miopunch_native_probe::forwarding::{ChannelOrigin, ChannelReady, ChannelRequest, Open};
    let mut cut = NativeStreamCut::new().await;
    let listener = serde_json::from_value::<SocketAddr>(
        cut.pair.consumer.forwarding_status()["listeners"][0]["listen"].clone(),
    ).unwrap();
    let mut held = Vec::new();
    for _ in 1..16 {
        let sender = TcpStream::connect(listener).await.unwrap();
        let receiver = timeout(IO, cut.target.accept()).await.unwrap().unwrap().0;
        held.push((sender, receiver));
    }
    assert_eq!(cut.pair.provider.forwarding_status()["active_flows"], 16);
    let connection = cut.pair.consumer.test_member_connection(cut.pair.target.id).await.unwrap();
    let mut data = connection.open_bi().await.unwrap();
    let mut control = connection.open_business_control().await.unwrap();
    let mut origin = [0; 32];
    connection.export_keying_material(&mut origin, b"miopunch-forward-open", &[]).unwrap();
    let request = ChannelRequest {
        origin: ChannelOrigin { connection: origin, stream: data.streams().0.id().into() },
        id: hex::encode(rand::random::<[u8; 16]>()), resume: false, generation: 0,
    };
    write_tcp_half(&mut data, &request).await;
    write_tcp_half(&mut control, &request).await;
    let open = serde_json::to_vec(&Open {target: cut.target.local_addr().unwrap(), channel: Some(request)}).unwrap();
    channel_wire_write(control.streams().0, &open).await;
    let ready = serde_json::from_slice::<ChannelReady>(&channel_wire_read(control.streams().1).await).unwrap();
    assert!(matches!(ready, ChannelReady::Busy));
    assert!(timeout(Duration::from_millis(120), cut.target.accept()).await.is_err());
    sequence_reply(&mut cut.sender, &mut cut.receiver, 244).await;
    drop((data, control, held));
    cut.close().await;
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn tcp_ready_waits_for_matching_halves_in_either_order() {
    use miopunch_native_probe::forwarding::{ChannelOrigin, ChannelReady, ChannelRequest, Open};

    let mut cut = NativeStreamCut::new().await;
    let connection = cut.pair.consumer.test_member_connection(cut.pair.target.id).await.unwrap();
    let mut origin = [0; 32];
    connection.export_keying_material(&mut origin, b"miopunch-forward-open", &[]).unwrap();

    for control_first in [true, false] {
        let mut data = connection.open_bi().await.unwrap();
        // One activity byte, service byte and 25-byte attempt header.
        let data_control = data.control();
        data_control.configure_member_credit(27, 0, false).unwrap();
        let mut control = connection.open_business_control().await.unwrap();
        let request = ChannelRequest {
            origin: ChannelOrigin { connection: origin, stream: data.streams().0.id().into() },
            id: hex::encode(rand::random::<[u8; 16]>()),
            resume: false,
            generation: 0,
        };
        let open = serde_json::to_vec(&Open {
            target: cut.target.local_addr().unwrap(),
            channel: Some(request.clone()),
        }).unwrap();
        let mut stale_data = connection.open_bi().await.unwrap();
        let mut stale = request.clone();
        stale.resume = true;
        stale.generation = 1;
        write_tcp_half(&mut stale_data, &stale).await;
        let mut duplicate_half = connection.open_bi().await.unwrap();
        write_tcp_half(&mut duplicate_half, &stale).await;
        let mut a = [0];
        let mut b = [0];
        let rejected = timeout(IO, async {
            tokio::select! {
                result = stale_data.streams().1.read(&mut a) => result,
                result = duplicate_half.streams().1.read(&mut b) => result,
            }
        }).await.unwrap();
        assert!(matches!(rejected, Err(iroh::endpoint::ReadError::Reset(_))),
            "an abandoned opening half must reset, not report a normal FIN: {rejected:?}");

        let mut byte = [0];
        let quiet = Duration::from_millis(120);
        if control_first {
            write_tcp_half(&mut control, &request).await;
            channel_wire_write(control.streams().0, &open).await;
            assert!(timeout(quiet, control.streams().1.read(&mut byte)).await.is_err(), "a different generation cannot complete the pair");
            assert!(timeout(quiet, cut.target.accept()).await.is_err());
            write_tcp_half(&mut data, &request).await;
        } else {
            write_tcp_half(&mut data, &request).await;
            assert!(timeout(quiet, cut.target.accept()).await.is_err());
            write_tcp_half(&mut control, &request).await;
            channel_wire_write(control.streams().0, &open).await;
        }
        let ready: ChannelReady = serde_json::from_slice(&channel_wire_read(control.streams().1).await).unwrap();
        assert!(matches!(ready, ChannelReady::Connected { attached: true }));
        let (mut target, _) = timeout(IO, cut.target.accept()).await.unwrap().unwrap();
        assert_eq!(connection.stable_id(), cut.pair.consumer.test_member_connection(cut.pair.target.id).await.unwrap().stable_id());

        // No business-level request for credit: an entire raw burst arrives
        // before any progress record is consumed by this peer.
        let outgoing: Vec<_> = (0..64 * 1024).map(|n| (n % 251) as u8).collect();
        let mut received = vec![0; outgoing.len()];
        let (send, recv) = data.streams();
        timeout(IO, async {
            tokio::try_join!(
                async { send.write_all(&outgoing).await.unwrap(); send.finish().unwrap(); Ok::<_, std::io::Error>(()) },
                target.read_exact(&mut received)
            ).unwrap();
        }).await.unwrap();
        assert_eq!(received, outgoing);
        assert_eq!(timeout(IO, target.read(&mut byte)).await.unwrap().unwrap(), 0);
        data_control.grant_member_receive(64);
        target.write_all(b"reverse after FIN").await.unwrap();
        target.shutdown().await.unwrap();
        assert_eq!(timeout(IO, recv.read_to_end(64)).await.unwrap().unwrap(), b"reverse after FIN");
        assert!(timeout(quiet, cut.target.accept()).await.is_err());
        drop((data, control, stale_data, target));
    }
    sequence_reply(&mut cut.sender, &mut cut.receiver, 1515).await;
    cut.close().await;
}

#[tokio::test]
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[ignore = "requires a disposable network namespace"]
async fn cancelling_while_disconnected_ends_local_io_and_retained_peer_expires() {
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 1200,
        ..Default::default()
    };
    let mut cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    let id = flow(&cut.pair.consumer, Protocol::Tcp)["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let faults = cut.hold_interruption().await;
    let started = Instant::now();
    cut.pair.consumer.cancel_forwarding_flow(&id).await.unwrap();
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_millis(300), cut.sender.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(cut.pair.consumer.forwarding_status()["active_flows"], 0);
    assert_eq!(
        timeout(Duration::from_secs(3), cut.receiver.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    drop(faults);
    cut.broker.unmute_datagrams();
    sleep(Duration::from_millis(300)).await;
    assert!(
        timeout(Duration::from_millis(150), cut.target.accept())
            .await
            .is_err()
    );
    eprintln!(
        "MIO173 explicit cancellation during outage closes local IO immediately; unreachable retained peer bounded by recovery window; no target reopens; elapsed={:?}",
        started.elapsed()
    );
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires real tmux and a local relay"]
async fn terminal_control_failure_recovers_only_the_affected_attachment() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalProvider, TerminalRequest};

    let relay = relay().await;
    let pair = Box::pin(Pair::admit(relay.http_url().unwrap())).await;
    let directory = pair.root.path().join("terminal");
    pair.provider.enable_terminal(TerminalProvider {
        directory: directory.to_str().unwrap().into(),
        distribution: None,
    }).await.unwrap();
    pair.provider.sync_services(pair.consumer.address()).await.unwrap();
    let mut shells = Vec::new();
    for _ in 0..2 {
        let workspace = pair.consumer.request_terminal(pair.target.clone(), TerminalRequest::Create)
            .await.unwrap()["workspace"].as_str().unwrap().to_owned();
        let id = pair.consumer.attach_terminal(pair.target.clone(), workspace.clone(), 80, 24)
            .await.unwrap()["id"].as_str().unwrap().to_owned();
        pair.consumer.send_terminal(&id, TerminalInput::Bytes {
            data: b"stty -echo; printf '%s\\n' $$ > shell; printf 'before\\n' >> observed; printf 'MIO245_'; printf 'READY\\n'\n".to_vec(),
        }).await.unwrap();
        terminal_literal(&pair.consumer, &id, b"MIO245_READY").await;
        let shell = std::fs::read(directory.join(&workspace).join("shell")).unwrap();
        shells.push((id, workspace, shell));
    }
    let transport = |id: &str| {
        pair.consumer.terminal_status()["operations"].as_array().unwrap().iter()
            .find(|operation| operation["id"] == id).unwrap()["transport"].clone()
    };
    let [(a, workspace_a, _), (b, _, _)] = shells.as_slice() else { unreachable!() };
    let before_a = transport(a);
    let before_b = transport(b);
    assert_eq!(before_a["connection"], before_b["connection"]);
    let channel = pair.consumer.terminal_status()["operations"].as_array().unwrap().iter()
        .find(|operation| operation["id"] == a.as_str()).unwrap()["channel"].as_str().unwrap().to_owned();
    let provider_carrier = || {
        pair.provider.terminal_status()["operations"].as_array().unwrap().iter()
            .find(|operation| operation["channel"] == channel).unwrap()["transport"].clone()
    };
    let before_provider = provider_carrier();
    assert!(pair.provider.test_delay_terminal_resume_data(&channel));
    assert!(pair.consumer.test_interrupt_terminal_control(a));
    let send = async |id, step| {
        let command = format!("printf '%s\\n' $$ >> shell-after; printf '%s\\n' {step} >> observed; printf 'MIO245_'; printf 'STEP_{step}\\n'\n");
        pair.consumer.send_terminal(id, TerminalInput::Bytes { data: command.into_bytes() })
            .await.unwrap();
    };
    let echo = async |id, step| {
        terminal_literal(&pair.consumer, id, format!("MIO245_STEP_{step}").as_bytes()).await;
    };
    send(a, 1).await;
    wait_until(|| pair.provider.test_terminal_resume_halves(1) == Some((true, true, false))).await;
    send(b, 1).await;
    echo(b, 1).await;
    assert!(pair.provider.test_interrupt_first_terminal_resume_control());
    wait_until(|| pair.provider.test_terminal_resume_halves(2) == Some((true, true, false))).await;
    send(b, 2).await;
    echo(b, 2).await;
    assert!(pair.provider.test_release_terminal_resume_data(1));
    wait_until(|| pair.provider.test_terminal_resume_halves(1) == Some((true, true, true))).await;
    send(b, 3).await;
    echo(b, 3).await;
    assert_eq!(provider_carrier()["control_stream"], before_provider["control_stream"],
        "old data half cannot publish a replacement for the newer control half");
    assert_eq!(std::fs::read(directory.join(workspace_a).join("observed")).unwrap(), b"before\n",
        "a parked replacement cannot execute the queued input");
    assert!(pair.provider.test_release_terminal_resume_data(2));
    timeout(IO, async { tokio::join!(echo(a, 1), async { send(b, 4).await; echo(b, 4).await; }); })
        .await.expect("both original terminal handles keep executing");
    let after_a = transport(a);
    let after_b = transport(b);
    assert_eq!(after_a["connection"], before_a["connection"]);
    assert_ne!(after_a["control_stream"], before_a["control_stream"]);
    assert_ne!(after_a["stream"], before_a["stream"]);
    assert_eq!(after_b["connection"], before_b["connection"]);
    assert_eq!(after_b["control_stream"], before_b["control_stream"]);
    assert_eq!(after_b["stream"], before_b["stream"]);
    assert_eq!(pair.provider.terminal_status()["attachment_process_owners"], 2);
    for (index, (id, workspace, shell)) in shells.into_iter().enumerate() {
        let path = directory.join(&workspace);
        assert_eq!(std::fs::read(path.join("shell-after")).unwrap(), shell.repeat(if index == 0 { 1 } else { 4 }));
        let expected = if index == 0 { &b"before\n1\n"[..] } else { &b"before\n1\n2\n3\n4\n"[..] };
        assert_eq!(std::fs::read(path.join("observed")).unwrap(), expected);
        assert_eq!(pair.consumer.detach_terminal(&id).await.unwrap()["failed"], false);
        pair.consumer.request_terminal(pair.target.clone(), TerminalRequest::End { workspace })
            .await.unwrap();
    }
    eprintln!("MIO245 terminal A data/control {}/{} -> {}/{} on member {}; B kept both streams",
        before_a["stream"], before_a["control_stream"], after_a["stream"], after_a["control_stream"], after_a["connection"]);
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires real tmux and a local direct path"]
async fn one_live_terminal_does_not_probe_a_second_path_during_overlapping_carriers() {
    use miopunch_native_probe::{resources::LanDiscovery, terminal::{TerminalInput, TerminalProvider, TerminalRequest}};

    let relay = relay().await;
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![relay_resource(&relay.http_url().unwrap())],
    });
    resources.lan_discovery = LanDiscovery::Disabled;
    resources.tcp_direct_disabled = true;
    let pair = Box::pin(Pair::admit_with_resources(resources)).await;
    let directory = pair.root.path().join("terminal");
    pair.provider.enable_terminal(TerminalProvider {
        directory: directory.to_str().unwrap().into(), distribution: None,
    }).await.unwrap();
    pair.provider.sync_services(pair.consumer.address()).await.unwrap();
    let workspace = pair.consumer.request_terminal(pair.target.clone(), TerminalRequest::Create)
        .await.unwrap()["workspace"].as_str().unwrap().to_owned();
    let attachment = pair.consumer.attach_terminal(pair.target.clone(), workspace.clone(), 80, 24)
        .await.unwrap()["id"].as_str().unwrap().to_owned();
    pair.consumer.send_terminal(&attachment, TerminalInput::Bytes {
        data: b"stty -echo; printf '%s\\n' $$ > shell; printf 'MIO246_'; printf 'ORIGINAL\\n'\n".to_vec(),
    }).await.unwrap();
    terminal_literal(&pair.consumer, &attachment, b"MIO246_ORIGINAL").await;
    let consumer = pair.consumer.test_member_connection(pair.target.id).await.unwrap();
    let provider = pair.provider.test_member_connection(pair.consumer.address().id).await.unwrap();
    for connection in [&consumer, &provider] {
        wait_until(|| connection.test_business_holders() == (1, 1)
            && connection.paths().iter().filter(|path| path.is_ip()).count() == 1
            && connection.paths().iter().any(|path| {
                path.is_ip() && path.is_selected() && path.stats().acknowledgment.is_some()
            })).await;
    }
    let alternate = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).await.unwrap();
    let alternate_address = alternate.local_addr().unwrap();
    let (client, remote, client_stable) = if consumer.side().is_client() {
        (&pair.consumer, pair.provider.address().id, consumer.stable_id())
    } else {
        (&pair.provider, pair.consumer.address().id, provider.stable_id())
    };
    client.test_learn_member_ip_candidates(
        iroh::EndpointAddr::new(remote).with_ip_addr(alternate_address)
    ).await.unwrap();

    let status = pair.consumer.terminal_status();
    let old = &status["operations"][0];
    let channel = old["channel"].as_str().unwrap();
    let provider_status = pair.provider.terminal_status();
    let old_provider = provider_status["operations"].as_array().unwrap().iter()
        .find(|operation| operation["channel"].as_str() == Some(channel))
        .expect("original provider terminal operation");
    assert!(pair.provider.test_delay_terminal_resume_data(channel));
    assert!(pair.consumer.test_interrupt_terminal_control(&attachment));
    pair.consumer.send_terminal(&attachment, TerminalInput::Bytes {
        data: b"printf '%s\\n' $$ > shell-after; printf 'MIO246_'; printf 'RESUMED\\n'\n".to_vec(),
    }).await.unwrap();
    wait_until(|| pair.provider.test_terminal_resume_halves(1) == Some((true, true, false))).await;
    assert_eq!(consumer.test_business_holders(), (1, 2), "old and new data carriers overlap");
    assert_eq!(provider.test_business_holders(), (1, 1));
    let mut probe = [0; 1200];
    eprintln!("MIO246 terminal negative probe interval starts stable={client_stable} target={alternate_address}");
    assert!(timeout(Duration::from_millis(1250), alternate.recv_from(&mut probe)).await.is_err(),
        "one live terminal must not trigger QNT on the independent candidate socket");
    eprintln!("MIO246 terminal negative probe interval ends");
    assert_eq!(consumer.test_business_holders(), (1, 2));
    assert!(pair.provider.test_release_terminal_resume_data(1));
    terminal_literal(&pair.consumer, &attachment, b"MIO246_RESUMED").await;
    let settled = timeout(IO, async {
        while consumer.test_business_holders() != (1, 1)
            || provider.test_business_holders() != (1, 1)
        {
            sleep(Duration::from_millis(10)).await;
        }
    }).await;
    if settled.is_err() {
        let carriers = |status: serde_json::Value| {
            status["operations"].as_array().unwrap().iter()
                .map(|operation| (
                    operation["channel"].clone(),
                    operation["transport"]["connection"].clone(),
                    operation["transport"]["stream"].clone(),
                    operation["transport"]["control_stream"].clone(),
                )).collect::<Vec<_>>()
        };
        panic!(
            "resumed terminal {channel} did not release its old carriers: consumer {:?} original {}/{} on {} now {:?}; provider {:?} original {}/{} on {} now {:?}; pairing 1 {:?}, 2 {:?}",
            consumer.test_business_holders(),
            old["transport"]["stream"], old["transport"]["control_stream"], old["transport"]["connection"],
            carriers(pair.consumer.terminal_status()),
            provider.test_business_holders(),
            old_provider["transport"]["stream"], old_provider["transport"]["control_stream"],
            old_provider["transport"]["connection"], carriers(pair.provider.terminal_status()),
            pair.provider.test_terminal_resume_halves(1), pair.provider.test_terminal_resume_halves(2),
        );
    }
    let status = pair.consumer.terminal_status();
    let resumed = &status["operations"][0];
    assert_eq!(resumed["id"], old["id"]);
    assert_eq!(resumed["channel"], old["channel"]);
    assert_eq!(resumed["transport"]["connection"], old["transport"]["connection"]);
    assert_ne!(resumed["transport"]["stream"], old["transport"]["stream"]);
    let workspace_dir = directory.join(&workspace);
    assert_eq!(std::fs::read(workspace_dir.join("shell-after")).unwrap(),
        std::fs::read(workspace_dir.join("shell")).unwrap());
    // Positive control: this exact hinted socket must see a real probe once
    // an independent TCP business starts on the same original connection.
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let destination = target.local_addr().unwrap();
    pair.provider.enable_forwarding(Protocol::Tcp, vec![destination]).await.unwrap();
    pair.consumer.sync_services(pair.provider.address()).await.unwrap();
    let listener = pair.consumer.start_forwarding(
        pair.target.clone(), Protocol::Tcp, destination, (Ipv4Addr::LOCALHOST, 0).into(),
    ).await.unwrap();
    let address: SocketAddr = serde_json::from_value(listener["listen"].clone()).unwrap();
    let mut sender = TcpStream::connect(address).await.unwrap();
    let (mut receiver, _) = timeout(IO, target.accept()).await.unwrap().unwrap();
    sequence_reply(&mut sender, &mut receiver, 246).await;
    assert_eq!(pair.consumer.test_member_connection(pair.target.id).await.unwrap().stable_id(),
        consumer.stable_id());
    let (bytes, source) = timeout(IO, alternate.recv_from(&mut probe)).await
        .expect("the same original actively probes the observed UDP candidate with two businesses")
        .unwrap();
    assert!(bytes > 0);
    eprintln!("MIO246 terminal positive probe received stable={client_stable} target={alternate_address} source={source} bytes={bytes}");
    drop((sender, receiver));
    pair.consumer.stop_forwarding(listener["id"].as_str().unwrap()).await.unwrap();
    assert_eq!(pair.consumer.detach_terminal(&attachment).await.unwrap()["failed"], false);
    pair.consumer.request_terminal(pair.target.clone(), TerminalRequest::End { workspace })
        .await.unwrap();
    eprintln!("MIO246 one terminal: two carrier leases, single business, no second-route UDP, same shell and member QUIC");
    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires a disposable network namespace and real tmux"]
async fn terminal_keeps_original_attachment_and_shell_after_member_replacement() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalProvider, TerminalRequest};
    let cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let directory = cut.pair.root.path().join("terminal");
    cut.pair
        .provider
        .enable_terminal(TerminalProvider {
            directory: directory.to_str().unwrap().into(),
            distribution: None,
        })
        .await
        .unwrap();
    cut.pair
        .provider
        .sync_services(cut.pair.consumer.address())
        .await
        .unwrap();
    let workspace = cut
        .pair
        .consumer
        .request_terminal(cut.pair.provider.address(), TerminalRequest::Create)
        .await
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = cut
        .pair
        .consumer
        .attach_terminal(cut.pair.provider.address(), workspace.clone(), 80, 24)
        .await
        .unwrap();
    let id = attached["id"].as_str().unwrap();
    let command = "stty -echo; MIO174_STATE=original; printf '%s\\n' $$ > shell; printf 'BEFORE\\n' >> observed; printf 'MIO174_'; printf 'READY\\n'\n";
    cut.pair
        .consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: command.as_bytes().to_vec(),
            },
        )
        .await
        .unwrap();
    terminal_literal(&cut.pair.consumer, id, b"MIO174_READY").await;
    let shell = std::fs::read(directory.join(&workspace).join("shell")).unwrap();
    cut.interrupt_member().await;
    cut.pair.consumer.send_terminal(id, TerminalInput::Bytes {data:b"printf '%s\\n' $$ > shell-after; printf '%s\\n' \"$MIO174_STATE\" >> observed; printf 'MIO174_'; printf 'RESUMED\\n'\n".to_vec()}).await.unwrap();
    terminal_literal(&cut.pair.consumer, id, b"MIO174_RESUMED").await;
    assert_eq!(
        std::fs::read(directory.join(&workspace).join("shell-after")).unwrap(),
        shell
    );
    assert_eq!(
        std::fs::read(directory.join(&workspace).join("observed")).unwrap(),
        b"BEFORE\noriginal\n"
    );
    assert_eq!(
        cut.pair.consumer.detach_terminal(id).await.unwrap()["failed"],
        false
    );
    cut.pair
        .consumer
        .request_terminal(
            cut.pair.provider.address(),
            TerminalRequest::End { workspace },
        )
        .await
        .unwrap();
    eprintln!(
        "MIO174 original attachment={} shell={} survived actual QUIC TimedOut",
        id,
        String::from_utf8_lossy(&shell)
    );
    cut.close().await;
}

#[tokio::test]
#[ignore = "observes a healthy retained channel beyond the former sixty-second IO deadline"]
async fn healthy_retained_channel_survives_more_than_sixty_seconds_of_application_silence() {
    let mut cut = NativeStreamCut::new().await;
    sleep(Duration::from_secs(62)).await;
    sequence_reply(&mut cut.sender, &mut cut.receiver, 174).await;
    for (old, new) in cut.before.iter().zip(cut.status()) {
        assert_eq!(old["connection"], new["connection"]);
        assert_eq!(old["stream"], new["stream"]);
    }
    eprintln!(
        "MIO174 healthy original channel accepted new IO after 62 seconds of application silence"
    );
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn terminal_literal(node: &NativeClient, id: &str, literal: &[u8]) {
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(15), async {
        loop {
            let reply = node
                .read_terminal(id, Duration::from_millis(100))
                .await
                .unwrap();
            assert_eq!(reply["attached"], true, "{reply}");
            if reply["message"]["type"] == "bytes" {
                bytes.extend(
                    serde_json::from_value::<Vec<u8>>(reply["message"]["data"].clone()).unwrap(),
                );
                if bytes.windows(literal.len()).any(|s| s == literal) {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
async fn terminal_workspace(cut: &NativeStreamCut) -> (std::path::PathBuf, String) {
    use miopunch_native_probe::terminal::{TerminalProvider, TerminalRequest};
    let directory = cut.pair.root.path().join("terminal");
    cut.pair
        .provider
        .enable_terminal(TerminalProvider {
            directory: directory.to_str().unwrap().into(),
            distribution: None,
        })
        .await
        .unwrap();
    cut.pair
        .provider
        .sync_services(cut.pair.consumer.address())
        .await
        .unwrap();
    let workspace = cut
        .pair
        .consumer
        .request_terminal(cut.pair.provider.address(), TerminalRequest::Create)
        .await
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    (directory, workspace)
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires disposable network namespace and real tmux"]
async fn terminal_lost_initial_ready_recovers_the_original_control_process() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalRequest};
    let cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let (_, workspace) = terminal_workspace(&cut).await;
    cut.pair.provider.test_pause_terminal_ready(true);
    let opening =
        cut.pair
            .consumer
            .attach_terminal(cut.pair.provider.address(), workspace.clone(), 80, 24);
    let fault = async {
        wait_until(|| cut.pair.provider.terminal_status()["attachment_process_owners"] == 1).await;
        let original = cut.pair.provider.terminal_status()["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| !o["channel"].is_null())
            .unwrap()["transport"]["connection"]
            .clone();
        cut.interrupt_member().await;
        timeout(Duration::from_secs(15), async {
            loop {
                let changed = cut.pair.provider.terminal_status()["operations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| !o["channel"].is_null() && o["transport"]["connection"] != original);
                if changed {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // The first replacement also loses Ready. A fresh generation must
        // resume within the same original recovery deadline.
        cut.interrupt_member().await;
        cut.pair.provider.test_pause_terminal_ready(false);
    };
    let (attached, ()) = tokio::join!(opening, fault);
    let attached = attached.unwrap();
    let id = attached["id"].as_str().unwrap();
    assert_eq!(
        cut.pair.provider.terminal_status()["attachment_process_owners"],
        1
    );
    cut.pair
        .consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: b"stty -echo; printf 'MIO174_'; printf 'INITIAL\\n'\n".to_vec(),
            },
        )
        .await
        .unwrap();
    terminal_literal(&cut.pair.consumer, id, b"MIO174_INITIAL").await;
    assert_eq!(
        cut.pair.consumer.detach_terminal(id).await.unwrap()["failed"],
        false
    );
    wait_until(|| cut.pair.provider.terminal_status()["attachment_process_owners"] == 0).await;
    cut.pair
        .consumer
        .request_terminal(
            cut.pair.provider.address(),
            TerminalRequest::End { workspace },
        )
        .await
        .unwrap();
    eprintln!(
        "MIO174 lost first and replacement Ready, original single tmux control process and channel recovered"
    );
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires disposable network namespace and real tmux"]
async fn terminal_expiry_delivers_queued_confirmed_output_before_failure() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalRequest};
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 1200,
        ..Default::default()
    };
    let cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    let (directory, workspace) = terminal_workspace(&cut).await;
    let attached = cut
        .pair
        .consumer
        .attach_terminal(cut.pair.provider.address(), workspace.clone(), 80, 24)
        .await
        .unwrap();
    let id = attached["id"].as_str().unwrap();
    cut.pair
        .consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: b"stty -echo; printf 'MIO174_'; printf 'PREPARED\\n'\n".to_vec(),
            },
        )
        .await
        .unwrap();
    terminal_literal(&cut.pair.consumer, id, b"MIO174_PREPARED").await;
    let arrived = || cut.pair.consumer.test_channel_buffers()["terminal_quic_arrived_offset"].as_u64().unwrap();
    let before = arrived();
    cut.pair.consumer.send_terminal(id, TerminalInput::Bytes {
        data: b"printf 'MIO174_'; printf 'UNREAD\\n'; printf '%1024s\\n' ''; printf done > unread-produced\n".to_vec(),
    }).await.unwrap();
    let produced = directory.join(&workspace).join("unread-produced");
    wait_until(|| {
        // The large output comes after the marker. Crossing 1 KiB on the
        // actual terminal stream cannot be the prompt or initial input echo.
        std::fs::read(&produced).is_ok_and(|bytes| bytes == b"done")
            && arrived() >= before + 1024
            && cut.pair.provider.test_channel_buffers()["terminal_send_bytes"] == 0
            && cut.pair.consumer.terminal_status()["queued_output_records"].as_u64().unwrap() > 0
    }).await;
    let faults = cut.hold_interruption().await;
    sleep(Duration::from_millis(1600)).await;
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(6), async {
        loop {
            let reply = cut
                .pair
                .consumer
                .read_terminal(id, Duration::from_millis(100))
                .await
                .unwrap();
            if reply["message"]["type"] == "bytes" {
                bytes.extend(
                    serde_json::from_value::<Vec<u8>>(reply["message"]["data"].clone()).unwrap(),
                );
            }
            if reply["attached"] == false {
                assert_eq!(reply["failed"], true);
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        bytes
            .windows(b"MIO174_UNREAD".len())
            .any(|x| x == b"MIO174_UNREAD"),
        "confirmed queued output {bytes:?}"
    );
    drop(faults);
    cut.broker.unmute_datagrams();
    cut.pair.consumer.cancel_terminal(id).await.unwrap();
    cut.pair
        .consumer
        .request_terminal(
            cut.pair.provider.address(),
            TerminalRequest::End { workspace },
        )
        .await
        .unwrap();
    eprintln!("MIO174 confirmed unread terminal output drained before expiry failure");
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires disposable network namespace and sixteen real tmux control clients"]
async fn terminal_full_attachment_capacity_recovers_on_one_member_connection() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalRequest};
    let cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    let (_, workspace) = terminal_workspace(&cut).await;
    let mut attachments = Vec::new();
    for _ in 0..16 {
        let a = cut
            .pair
            .consumer
            .attach_terminal(cut.pair.provider.address(), workspace.clone(), 80, 24)
            .await
            .unwrap();
        attachments.push(a["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        cut.pair.provider.terminal_status()["attachment_process_owners"],
        16
    );
    cut.interrupt_member().await;
    for (n, id) in attachments.iter().enumerate() {
        let marker = format!("MIO174_CAP_{n}");
        let command = format!("printf 'MIO174_'; printf 'CAP_{n}\\n'\n");
        cut.pair
            .consumer
            .send_terminal(
                id,
                TerminalInput::Bytes {
                    data: command.into_bytes(),
                },
            )
            .await
            .unwrap();
        terminal_literal(&cut.pair.consumer, id, marker.as_bytes()).await;
    }
    assert_eq!(
        cut.pair.provider.terminal_status()["attachment_process_owners"],
        16
    );
    let operations = cut.pair.consumer.terminal_status()["operations"]
        .as_array()
        .unwrap()
        .clone();
    let connections: std::collections::BTreeSet<_> = operations
        .iter()
        .filter_map(|o| o["transport"]["connection"].as_u64())
        .collect();
    assert_eq!(connections.len(), 1);
    for id in attachments {
        loop {
            let reply = cut
                .pair
                .consumer
                .read_terminal(&id, Duration::from_millis(20))
                .await
                .unwrap();
            if reply["pending"] == true {
                break;
            }
            assert_eq!(reply["attached"], true, "{reply}");
        }
        assert_eq!(
            cut.pair.consumer.detach_terminal(&id).await.unwrap()["failed"],
            false
        );
    }
    cut.pair
        .consumer
        .request_terminal(
            cut.pair.provider.address(),
            TerminalRequest::End { workspace },
        )
        .await
        .unwrap();
    eprintln!("MIO174 sixteen original attachments recovered on one shared new QUIC");
    cut.close().await;
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
#[ignore = "requires disposable network namespace and real tmux"]
async fn terminal_provider_expiry_delivers_confirmed_input_before_ending_control_client() {
    use miopunch_native_probe::terminal::{TerminalInput, TerminalRequest};
    let policy = miopunch_native_probe::forwarding::ChannelPolicy {
        recovery_ms: 1200,
        ..Default::default()
    };
    let cut = NativeStreamCut::new_policy(false, policy).await;
    cut.learn_contact(0).await;
    let (directory, workspace) = terminal_workspace(&cut).await;
    let attached = cut
        .pair
        .consumer
        .attach_terminal(cut.pair.provider.address(), workspace.clone(), 80, 24)
        .await
        .unwrap();
    let id = attached["id"].as_str().unwrap();
    cut.pair
        .consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: b"stty -echo; printf 'MIO174_'; printf 'INPUT_READY\\n'\n".to_vec(),
            },
        )
        .await
        .unwrap();
    terminal_literal(&cut.pair.consumer, id, b"MIO174_INPUT_READY").await;
    cut.pair.provider.test_pause_terminal_input(true);
    cut.pair
        .consumer
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: b"printf 'confirmed-input' > expiry-input\n".to_vec(),
            },
        )
        .await
        .unwrap();
    wait_until(|| cut.pair.provider.test_terminal_input_waiting()).await;
    let faults = cut.hold_interruption().await;
    sleep(Duration::from_millis(1600)).await;
    assert!(!directory.join(&workspace).join("expiry-input").exists());
    cut.pair.provider.test_pause_terminal_input(false);
    wait_until(|| {
        std::fs::read(directory.join(&workspace).join("expiry-input"))
            .ok()
            .as_deref()
            == Some(b"confirmed-input")
    })
    .await;
    wait_until(|| cut.pair.provider.terminal_status()["attachment_process_owners"] == 0).await;
    drop(faults);
    cut.broker.unmute_datagrams();
    cut.pair.consumer.cancel_terminal(id).await.unwrap();
    cut.pair
        .consumer
        .request_terminal(
            cut.pair.provider.address(),
            TerminalRequest::End { workspace },
        )
        .await
        .unwrap();
    eprintln!(
        "MIO174 provider drains confirmed original input before expiry closes the tmux control client"
    );
    cut.close().await;
}

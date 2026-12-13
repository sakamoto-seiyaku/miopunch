//! Cross-service native stream isolation and recovery on the original connection.

#[path = "../support/delayed_relay.rs"]
mod delayed_relay;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/native_service_backup.rs"]
mod native_service_backup;
#[path = "native_service_nat.rs"]
mod native_service_nat;
#[path = "native_service_parallel.rs"]
mod native_service_parallel;
#[path = "native_service_recovery.rs"]
mod native_service_recovery;
#[path = "native_service_tcp_nat.rs"]
mod native_service_tcp_nat;
#[path = "../support/relay_gate.rs"]
mod relay_gate;

use crate::common::{grant_member_forward, grant_member_service};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use miocube_native::{
    device_operation::{DeviceAction, DeviceOperation},
    file_transfer::FileTaskStatus,
    forwarding::{Exchange, MAX_EXCHANGE, Protocol},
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
            .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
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

async fn update_saved_resources(path: &std::path::Path, update: impl FnOnce(&mut ResourceConfig)) {
    let node = NativeNetwork::open(path).await.unwrap();
    let mut resources = node.resource_configuration().unwrap();
    update(&mut resources);
    node.save_resource_configuration(&resources).unwrap();
    node.close().await;
}

async fn reopen_with_resources(
    path: &std::path::Path,
    update: impl FnOnce(&mut ResourceConfig),
) -> NativeClient {
    update_saved_resources(path, update).await;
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
    grant_member_service(
        &provider,
        Service::Files,
        [consumer.status().await.node.node_id],
    )
    .await
    .unwrap();
    provider.enable_files(&inbox).await.unwrap();
    consumer.sync_services(target.clone()).await.unwrap();
    let source = root.path().join("member-file.bin");
    let bytes = b"independent member file\0\xff";
    std::fs::write(&source, bytes).unwrap();
    let selection = miocube_native::native_client::FileSelection::open(&source)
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

async fn enable_member_target(
    provider: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    peer: p2panda_core::VerifyingKey,
) -> Result<p2panda_core::Hash, miocube_native::native_client::ClientError> {
    let revision = grant_member_forward(provider, protocol, target, peer).await?;
    provider.enable_forwarding(protocol, vec![target]).await?;
    Ok(revision)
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
async fn paired_tcp_keeps_one_socket_until_service_revocation_and_leaves_ping_alive() {
    let relay = relay().await;
    let pair = Pair::admit(relay.http_url().unwrap()).await;
    let Pair {
        provider,
        consumer,
        target,
        ..
    } = &pair;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let rule = enable_member_target(
        provider,
        Protocol::Tcp,
        address,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    consumer.sync_services(target.clone()).await.unwrap();
    let forward = consumer
        .start_forwarding(
            target.clone(),
            Protocol::Tcp,
            address,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await
        .unwrap();
    let local: SocketAddr = serde_json::from_value(forward["listen"].clone()).unwrap();
    let mut sender = TcpStream::connect(local).await.unwrap();
    let (mut receiver, _) = timeout(IO, listener.accept()).await.unwrap().unwrap();
    let nodes = [consumer, provider];
    // Both sockets receive sequence 1, but neither side can report progress
    // before the control-only cut. Reconciliation must prevent a replay.
    #[cfg(feature = "nat-lab-test-hooks")]
    for node in nodes {
        node.test_pause_channel_progress(true);
    }
    sequence_reply(&mut sender, &mut receiver, 1).await;

    let before = nodes.map(|node| flow(node, Protocol::Tcp));
    assert!(before[0]["channel"].is_string());
    assert_eq!(before[0]["channel"], before[1]["channel"]);
    for side in &before {
        assert!(side["transport"]["connection"].is_u64());
        assert!(side["transport"]["stream"].is_string());
        assert!(side["transport"]["control_stream"].is_string());
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    {
        assert!(consumer.test_interrupt_forward_control(before[0]["id"].as_str().unwrap()));
        sequence_reply(&mut sender, &mut receiver, 2).await;
        wait_until(|| {
            nodes
                .iter()
                .all(|node| node.test_forward_reconciliation().0 > 0)
        })
        .await;
        for (node, old) in nodes.into_iter().zip(&before) {
            node.test_pause_channel_progress(false);
            assert_eq!(node.test_forward_reconciliation(), (1, 1));
            let current = flow(node, Protocol::Tcp);
            assert_eq!(current["id"], old["id"]);
            assert_eq!(current["channel"], old["channel"]);
            assert_eq!(
                current["transport"]["connection"],
                old["transport"]["connection"]
            );
            for key in ["stream", "control_stream"] {
                assert!(current["transport"][key].is_string());
                assert_ne!(current["transport"][key], old["transport"][key]);
            }
        }
        sequence_reply(&mut sender, &mut receiver, 3).await;
        let pong = member_pong(consumer, target.clone()).await;
        assert_eq!(
            pong["transport"]["connection"],
            before[0]["transport"]["connection"]
        );
    }

    provider
        .set_service_rule(
            provider.status().await.node.node_id,
            Service::TcpForward,
            Some(rule),
            ServiceRule {
                members: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_until(|| nodes.iter().all(|node| flow(node, Protocol::Tcp).is_null())).await;
    for socket in [&mut sender, &mut receiver] {
        let mut tail = Vec::new();
        timeout(IO, socket.read_to_end(&mut tail))
            .await
            .unwrap()
            .unwrap();
        assert!(tail.is_empty(), "unexpected replay before EOF: {tail:?}");
    }
    assert!(
        timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err()
    );
    let pong = member_pong(consumer, target.clone()).await;
    assert_eq!(
        pong["transport"]["connection"],
        before[0]["transport"]["connection"]
    );
    pair.close().await;
}

#[tokio::test]
async fn bounded_udp_waits_for_one_whole_datagram_including_empty_replies() {
    let (_root, provider, consumer, _) = direct_service_pair().await;
    // WSL2 can drop large IPv4 loopback replies before the bridge sees them.
    let target = UdpSocket::bind("[::1]:0").await.unwrap();
    let address = target.local_addr().unwrap();
    enable_member_target(
        &provider,
        Protocol::Udp,
        address,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    consumer.sync_services(provider.address()).await.unwrap();
    for size in [0, 1, 4097, MAX_EXCHANGE, MAX_EXCHANGE + 1] {
        let reply = vec![b'X'; size];
        let mut call = Box::pin(consumer.forward_exchange(
            provider.address(),
            Exchange::Udp,
            address,
            b"probe",
        ));
        let mut buf = [0; 32];
        let (n, from) = tokio::select! {
            result = &mut call => panic!("exchange finished before target reply: {result:?}"),
            request = timeout(IO, target.recv_from(&mut buf)) => request.unwrap().unwrap(),
        };
        assert_eq!(&buf[..n], b"probe");
        assert!(timeout(Duration::from_millis(50), &mut call).await.is_err());
        assert_eq!(target.send_to(&reply, from).await.unwrap(), size);
        let result = timeout(IO, call)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {size}-byte UDP reply"));
        if size > MAX_EXCHANGE {
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::InvalidData
            );
        } else {
            assert_eq!(result.unwrap(), reply);
        }
    }
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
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
    let peer = consumer.status().await.node.node_id;
    enable_member_target(provider, Protocol::Tcp, tcp_address, peer)
        .await
        .unwrap();
    let udp_rule = enable_member_target(provider, Protocol::Udp, udp_address, peer)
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
            Some(udp_rule),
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
            consumer.forward_exchange(target.clone(), Exchange::Udp, udp_address, b"denied")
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
async fn only_the_configured_direct_contact_qualifies_the_first_native_member_path() {
    let (_root, provider, consumer, contact) = direct_service_pair().await;
    verify_first_forward_reply(&provider, &consumer, contact).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

#[tokio::test]
async fn legacy_forward_enable_reopens_only_the_requested_protocol_and_targets() {
    use miocube_native::{
        client_commands::{Command, dispatch},
        protocol_types::verifying_key_id,
    };

    let (_root, provider, consumer, _) = direct_service_pair().await;
    let peer = consumer.status().await.node.node_id;
    let previous_target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let previous_address = previous_target.local_addr().unwrap();
    let address = target.local_addr().unwrap();
    enable_member_target(&provider, Protocol::Tcp, previous_address, peer)
        .await
        .unwrap();
    for protocol in [Protocol::Tcp, Protocol::Udp] {
        dispatch(&provider, Command::ForwardDisable { protocol })
            .await
            .unwrap();
    }

    let status = dispatch(
        &provider,
        Command::ForwardEnable {
            protocol: Protocol::Tcp,
            targets: vec![address],
            allowed_peers: vec![verifying_key_id(peer)],
        },
    )
    .await
    .unwrap();
    assert_eq!(status["services"][0]["master_enabled"], true);
    assert_eq!(
        status["services"][0]["targets"],
        serde_json::json!([address])
    );
    assert_eq!(status["services"][1]["master_enabled"], false);
    let whitelist = provider.serve_whitelist();
    let rule = whitelist
        .authorize_target(peer, address, Protocol::Tcp.into())
        .unwrap();
    assert_eq!(rule.allowed_peers, std::collections::BTreeSet::from([peer]));
    assert!(
        whitelist
            .authorize_target(peer, previous_address, Protocol::Tcp.into())
            .is_err()
    );
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

struct NativeStreamCut {
    pair: Pair,
    relay: iroh_relay::server::Server,
    relay_gate: relay_gate::RelayGate,
    hold_downstream: tokio::sync::watch::Sender<bool>,
    #[cfg_attr(not(feature = "nat-lab-test-hooks"), allow(dead_code))]
    target: TcpListener,
    sender: TcpStream,
    receiver: TcpStream,
    proxy: tokio_util::sync::CancellationToken,
    before: [serde_json::Value; 2],
    relay_contact: iroh::EndpointAddr,
}

impl NativeStreamCut {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    fn block_direct_tcp(&self) -> [PortBlackhole; 2] {
        use miocube_native::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport};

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
        use miocube_native::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport};
        let relay = relay().await;
        let Pair {
            root,
            provider,
            consumer,
            ..
        } = Pair::admit(relay.http_url().unwrap()).await;
        provider.close().await.unwrap();
        consumer.close().await.unwrap();
        let (hold_downstream, downstream_gate) = tokio::sync::watch::channel(false);
        let relay_gate = relay_gate::RelayGate::with_downstream_gate(
            relay.http_addr().unwrap(),
            Some(downstream_gate),
        )
        .await;
        relay_gate.hold_new();
        let url = format!("http://{}/", relay_gate.address).parse().unwrap();
        let configure = |resources: &mut ResourceConfig| {
            resources.defaults.resources = vec![relay_resource(&url)];
            resources.tcp_direct_disabled = false;
            resources.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
            // Let the forward own the first dial and supply the proxy hint.
            // A standby dial only knows the held relay and cannot learn the hint
            // from a forward that joins it.
            resources.maintenance.standby_member_limit = Some(0);
            resources.maintenance.contact_timeout_ms = 4_000;
            resources.path_selection.preference =
                miocube_native::path_selection::PathPreference::PreferDirect;
        };
        let provider_path = root.path().join("provider");
        update_saved_resources(&provider_path, configure).await;
        // Keep the proxy as the only initial direct route. The configured
        // relay stays held until the failover case releases it.
        let provider = NativeClient::test_open_without_member_direct_announcements(
            provider_path,
            Ipv4Addr::LOCALHOST,
        )
        .await
        .unwrap();
        let consumer_path = root.path().join("consumer");
        update_saved_resources(&consumer_path, configure).await;
        let consumer = NativeClient::open(consumer_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let relay_contact = iroh::EndpointAddr::new(provider.address().id).with_relay_url(url);
        let (sender, receiver, before, target, proxy) = {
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
            enable_member_target(
                &provider,
                Protocol::Tcp,
                target_address,
                consumer.status().await.node.node_id,
            )
            .await
            .unwrap();
            let dial = iroh::EndpointAddr::new(server_data.id).with_addrs([route.clone()]);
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
            let mut sender = TcpStream::connect(address).await.unwrap();
            let (mut receiver, _) = timeout(IO, target.accept())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "TCP proxy must deliver business while the relay is held; consumer={}, provider={}",
                        consumer.forwarding_status(),
                        provider.forwarding_status()
                    )
                })
                .unwrap();
            sequence_reply(&mut sender, &mut receiver, 1).await;
            let before =
                [&consumer, &provider].map(|node| flow(node, Protocol::Tcp)["transport"].clone());
            assert_eq!(
                before[0]["initial_data_path"],
                serde_json::to_value(route).unwrap()
            );
            for side in &before {
                let selected = selected_path(side).expect("the original TCP path is selected");
                assert_eq!(selected["remote"], side["initial_data_path"]);
                // iroh can list a relay candidate before the gate lets it
                // register. The original TCP path must still be the only
                // path that has carried business or received an ACK.
                for path in side["paths"].as_array().unwrap() {
                    if path["id"] != selected["id"] {
                        assert!(
                            path["remote"].get("Relay").is_some()
                                && path["last_ack_age_ms"].is_null()
                                && path["tx_stream_frames"] == 0,
                            "unexpected path before releasing the relay: {path}"
                        );
                    }
                }
            }
            (sender, receiver, before, target, proxy)
        };
        let target_address = provider.address();
        Self {
            pair: Pair {
                root,
                provider,
                consumer,
                target: target_address,
            },
            relay,
            relay_gate,
            hold_downstream,
            target,
            sender,
            receiver,
            proxy,
            before,
            relay_contact,
        }
    }

    async fn learn_contact(&self, contact: iroh::EndpointAddr) {
        let reply = self.pair.consumer.ping(contact).await.unwrap();
        assert_eq!(
            reply["transport"]["connection"],
            self.before[0]["connection"]
        );
    }

    async fn wait_for_relay_backup(&self) {
        timeout(IO, async {
            while self.status().iter().any(|side| {
                !side["paths"].as_array().unwrap().iter().any(|path| {
                    path["remote"].get("Relay").is_some() && path["last_ack_age_ms"].is_u64()
                })
            }) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both originals have a validated relay backup");
    }

    fn status(&self) -> [serde_json::Value; 2] {
        [&self.pair.consumer, &self.pair.provider]
            .map(|node| flow(node, Protocol::Tcp)["transport"].clone())
    }

    async fn close(self) {
        self.pair.close().await;
        self.relay_gate.close().await;
        self.relay.shutdown().await.unwrap();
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
async fn unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(
        iroh::EndpointAddr::new(cut.pair.target.id).with_addrs(
            cut.pair
                .target
                .addrs
                .iter()
                .filter(|route| route.is_custom())
                .cloned(),
        ),
    )
    .await;
    cut.proxy.cancel();
    sequence_reply(&mut cut.sender, &mut cut.receiver, 2).await;
    let repaired = timeout(IO, async {
        loop {
            let status = cut.status();
            if status
                .iter()
                .zip(&cut.before)
                .all(|(now, before)| replacement_on_selected_binding(now, before).is_some())
            {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ends select and confirm a replacement binding");
    for (now, before) in repaired.iter().zip(&cut.before) {
        assert_eq!(now["connection"], before["connection"]);
        assert_eq!(now["stream"], before["stream"]);
    }
    assert_ne!(
        selected_path(&repaired[0]).unwrap()["remote"],
        cut.before[0]["initial_data_path"]
    );
    sequence_reply(&mut cut.sender, &mut cut.receiver, 3).await;
    cut.close().await;
}

#[tokio::test]
async fn direct_outage_keeps_the_live_native_forwarding_stream_on_relay() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace("direct_outage_keeps_the_live_native_forwarding_stream_on_relay") {
        return;
    }
    let mut cut = NativeStreamCut::new().await;
    cut.relay_gate.release();
    cut.learn_contact(cut.relay_contact.clone()).await;
    cut.wait_for_relay_backup().await;
    let relay_bytes = cut.relay.metrics().server.bytes_recv.get();
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let direct = cut.block_direct_tcp();
    let started = Instant::now();
    cut.proxy.cancel();
    sequence_reply(&mut cut.sender, &mut cut.receiver, 2).await;
    let first_reply = started.elapsed();
    assert!(cut.relay.metrics().server.bytes_recv.get() > relay_bytes);
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    assert!(direct.iter().any(|filter| filter.dropped() > 0));
    let repaired = timeout(IO, async {
        loop {
            let status = cut.status();
            if status.iter().all(|side| {
                selected_path(side).is_some_and(|path| {
                    path["remote"].get("Relay").is_some() && path["last_ack_age_ms"].is_u64()
                })
            }) {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ends select and confirm the relay on their originals");
    let repaired_at = started.elapsed();
    assert_ne!(
        selected_path(&repaired[0]).unwrap()["remote"],
        cut.before[0]["initial_data_path"],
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
        assert!(same_path_binding(path, selected));
        let proof = selected;
        assert!(u128::from(proof["last_ack_age_ms"].as_u64().unwrap()) < repaired_at.as_millis());
        let previous = repaired["paths"].as_array().unwrap();
        let sent_on_repaired_binding = now["paths"].as_array().unwrap().iter().any(|candidate| {
            let previous_frames = previous
                .iter()
                .find(|path| path["id"] == candidate["id"])
                .map_or(0, |path| path["tx_stream_frames"].as_u64().unwrap());
            same_path_binding(candidate, selected)
                && candidate["tx_stream_frames"].as_u64().unwrap() > previous_frames
        });
        assert!(
            sent_on_repaired_binding,
            "the original sends on the repaired binding"
        );
        eprintln!(
            "MIO154 first_original_reply={first_reply:?} repair_selected={} repair_confirmed={} before={before} after={now}",
            selected["id"], proof["id"]
        );
    }
    cut.close().await;
}

fn same_path_binding(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    left["local"] == right["local"] && left["remote"] == right["remote"]
}

fn replacement_on_selected_binding<'a>(
    current: &'a serde_json::Value,
    before: &serde_json::Value,
) -> Option<&'a serde_json::Value> {
    let selected = selected_path(current)?;
    let initial = selected_path(before)?;
    // Two QUIC path IDs can share the server's TCP binding. The selector may
    // keep the existing ID while the replacement confirms that exact binding.
    current["paths"].as_array()?.iter().find(|candidate| {
        candidate["id"] != initial["id"]
            && same_path_binding(candidate, selected)
            && candidate["last_ack_age_ms"].is_u64()
    })
}

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
fn native_cut_namespace(case: &str) -> bool {
    const CHILD: &str = "MIOCUBE_NATIVE_CUT_NETNS";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    // Libtest's exact names start below the crate root.
    let (_, rel_mod) = module_path!().split_once("::").unwrap();
    let exact = format!("{rel_mod}::{case}");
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
        .args([exact.as_str(), "--exact", "--nocapture"])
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

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
struct PortBlackhole(String, &'static str);

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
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

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
impl Drop for PortBlackhole {
    fn drop(&mut self) {
        self.apply("-D");
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn membership_revocation_aborts_repair_at_its_commit_checkpoint() {
    use iroh::endpoint::PathCommitPoint;

    let mut cut = NativeStreamCut::new().await;
    let original = cut
        .pair
        .consumer
        .test_member_connection(cut.pair.target.id)
        .await
        .unwrap();
    let mut held = original.test_pause_path_commit(PathCommitPoint::BeforeConfirmation);
    cut.learn_contact(
        iroh::EndpointAddr::new(cut.pair.target.id).with_addrs(
            cut.pair
                .target
                .addrs
                .iter()
                .filter(|route| route.is_custom())
                .cloned(),
        ),
    )
    .await;
    assert!(matches!(
        held.entered.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    cut.proxy.cancel();
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    let _exchange = timeout(IO, held.entered)
        .await
        .expect("repair must reach the actual commit checkpoint")
        .expect("repair must not finish before reaching the checkpoint");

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
    let _ = held.resume.send(());
    assert!(
        timeout(IO, held.retained)
            .await
            .expect("repair must terminate")
            .is_err(),
        "revoked repair must not retain its tentative path"
    );
    let mut bytes = [0; 8];
    assert_eq!(
        timeout(IO, cut.receiver.read(&mut bytes))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    wait_until(|| cut.status()[1].is_null()).await;
    cut.close().await;
}

#[tokio::test]
async fn membership_revocation_closes_the_original_during_native_failover() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace("membership_revocation_closes_the_original_during_native_failover") {
        return;
    }
    let mut cut = NativeStreamCut::new().await;
    cut.relay_gate.release();
    cut.learn_contact(cut.relay_contact.clone()).await;
    // The downstream gate also blocks the HTTP upgrade. Reusing the TCP
    // connection for ping says nothing about either relay registration.
    cut.wait_for_relay_backup().await;
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let direct = cut.block_direct_tcp();
    // Keep failover in flight. Relay ingress is evidence of a repair attempt,
    // not a barrier: without holding egress the target can receive sequence 2
    // legitimately while the remove-member operation is still being signed.
    cut.hold_downstream.send_replace(true);
    let before_loss = cut.relay.metrics().server.bytes_recv.get();
    cut.proxy.cancel();
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    wait_until(|| cut.relay.metrics().server.bytes_recv.get() > before_loss).await;
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    assert!(direct.iter().any(|filter| filter.dropped() > 0));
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
    cut.hold_downstream.send_replace(false);
    let mut bytes = [0; 8];
    assert_eq!(
        timeout(IO, cut.receiver.read(&mut bytes))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    wait_until(|| cut.status()[1].is_null()).await;
    // The outer guard must outlast NativeClient::ping's 5-second exchange_ping budget.
    assert!(
        timeout(
            IO + Duration::from_secs(2),
            cut.pair.consumer.ping(cut.pair.target.clone())
        )
        .await
        .unwrap()
        .is_err()
    );
    assert!(cut.status()[1].is_null());
    cut.close().await;
}

#[tokio::test]
async fn known_member_rejection_ends_the_first_direct_dial() {
    let (_root, provider, consumer, contact) = direct_service_pair().await;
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
    verify_no_forward_release(&provider, &consumer, contact).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
}

async fn direct_service_pair() -> (
    tempfile::TempDir,
    NativeClient,
    NativeClient,
    iroh::EndpointAddr,
) {
    let (relay, _, config) = crate::common::spawn_local_relay_config(false).await;
    let Pair {
        root,
        provider,
        consumer,
        ..
    } = Pair::admit_with_resources(config).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    relay.shutdown().await.unwrap();

    let configure = |resources: &mut ResourceConfig| {
        *resources = crate::common::local_custom_resource_config(vec![], true);
        resources.tcp_direct_disabled = true;
        resources.member_data_relay_disabled = true;
    };
    let provider = reopen_with_resources(&root.path().join("provider"), configure).await;
    let consumer = reopen_with_resources(&root.path().join("consumer"), configure).await;
    let address = provider.address();
    let direct = *address.ip_addrs().find(|addr| addr.is_ipv4()).unwrap();
    let contact = iroh::EndpointAddr::new(address.id).with_ip_addr(direct);
    assert_eq!(
        contact.addrs.len(),
        1,
        "only the approved direct contact is supplied"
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
    enable_member_target(
        provider,
        Protocol::Tcp,
        target_address,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    let (reply, ()) =
        timeout(Duration::from_secs(20), async {
            tokio::join!(
                async {
                    consumer
                        .forward_exchange(
                            contact,
                            Exchange::Tcp {
                                response_bytes: b"qualified data reply".len(),
                            },
                            target_address,
                            b"contact-only request",
                        )
                        .await
                        .expect("the native dial must deliver the qualified native reply")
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
                        // The initial qualified path may already have handed off to a
                        // different verified UDP path by the time the stream arrives.
                        assert!(
                            transport["paths"].as_array().unwrap().iter().any(
                                |path| path["selected"] == true
                                    && path["remote"]["Ip"].is_string()
                                    && path["last_ack_age_ms"].is_number()
                            ),
                            "{side}: {status}"
                        );
                        eprintln!("MIO148 {side} {transport}");
                    }
                    socket.write_all(b"qualified data reply").await.unwrap();
                },
            )
        })
        .await
        .expect("direct contact qualifies and releases the first native member data path");
    assert_eq!(reply, b"qualified data reply");
}

async fn verify_no_forward_release(
    provider: &NativeClient,
    consumer: &NativeClient,
    contact: iroh::EndpointAddr,
) {
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = target.local_addr().unwrap();
    enable_member_target(
        provider,
        Protocol::Tcp,
        address,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    let started = Instant::now();
    let error = timeout(
        Duration::from_secs(20),
        consumer.forward_exchange(
            contact,
            Exchange::Tcp { response_bytes: 1 },
            address,
            b"must not reach the target",
        ),
    )
    .await
    .expect("the first dial settles within its original budget")
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied,
        "{error}"
    );
    assert!(
        timeout(Duration::from_millis(150), target.accept())
            .await
            .is_err()
    );
    eprintln!("MIO148 data stayed closed {:?}: {error}", started.elapsed());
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
    grant_member_service(
        &pair.provider,
        Service::Files,
        [pair.consumer.status().await.node.node_id],
    )
    .await
    .unwrap();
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
#[cfg(feature = "nat-lab-test-hooks")]
async fn healthy_tcp_does_not_wait_for_remote_application_progress() {
    let mut cut = NativeStreamCut::new().await;
    cut.pair.provider.test_pause_channel_progress(true);
    let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    let mut received = vec![0; payload.len()];
    let transfer = timeout(IO, async {
        tokio::try_join!(
            cut.sender.write_all(&payload),
            cut.receiver.read_exact(&mut received),
        )
    })
    .await;
    cut.pair.provider.test_pause_channel_progress(false);
    assert!(
        transfer.is_ok(),
        "healthy QUIC must continue while cumulative channel progress is delayed"
    );
    transfer.unwrap().unwrap();
    assert_eq!(received, payload);
    assert!(
        timeout(Duration::from_millis(100), cut.target.accept())
            .await
            .is_err(),
        "the original target socket carries the complete stream"
    );
    cut.close().await;
}

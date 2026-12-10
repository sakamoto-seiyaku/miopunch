//! Cross-service native stream isolation and recovery on the original connection.

#[path = "../support/delayed_relay.rs"]
mod delayed_relay;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/native_service_backup.rs"]
mod native_service_backup;
#[path = "../support/native_service_nat.rs"]
mod native_service_nat;
#[path = "../support/native_service_parallel.rs"]
mod native_service_parallel;
#[path = "../support/native_service_recovery.rs"]
mod native_service_recovery;
#[path = "../support/native_service_tcp_nat.rs"]
mod native_service_tcp_nat;
#[path = "../support/relay_contact_broker.rs"]
#[allow(dead_code)]
mod relay_contact_broker;

use crate::common::{grant_member_forward, grant_member_service};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use miopunch_native_probe::{
    device_operation::{DeviceAction, DeviceOperation},
    file_transfer::FileTaskStatus,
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

async fn update_saved_resources(
    path: &std::path::Path,
    update: impl FnOnce(&mut ResourceConfig),
) {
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
    let peer = consumer.status().await.node.node_id;
    grant_member_forward(provider, Protocol::Tcp, tcp_address, peer)
        .await
        .unwrap();
    let udp_rule = grant_member_forward(provider, Protocol::Udp, udp_address, peer)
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
    let (_root, provider, consumer, contact) = restricted_service_pair(&broker).await;
    verify_first_forward_reply(&provider, &consumer, contact).await;
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    broker.close().await;
}

struct NativeStreamCut {
    pair: Pair,
    broker: relay_contact_broker::Broker,
    #[cfg_attr(not(feature = "nat-lab-test-hooks"), allow(dead_code))]
    target: TcpListener,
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
            resources.tcp_direct_disabled = false;
            resources.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
        };
        let provider_path = root.path().join("provider");
        update_saved_resources(&provider_path, configure).await;
        // Keep the proxy as the only initial path without hiding the TCP
        // listener from the fixture or the restricted-contact repair.
        let provider = NativeClient::test_open_without_member_direct_announcements(
            provider_path,
            Ipv4Addr::LOCALHOST,
        )
        .await
        .unwrap();
        let [provider_route]: [String; 1] = broker.datagram_routes().try_into().unwrap();
        let consumer_path = root.path().join("consumer");
        update_saved_resources(&consumer_path, configure).await;
        let consumer = NativeClient::open(consumer_path, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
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
        let (mut sender, mut receiver, before, target, proxy) = {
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
            grant_member_forward(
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
            (sender, receiver, before, target, proxy)
        };
        sequence_reply(&mut sender, &mut receiver, 1).await;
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
            sender,
            receiver,
            proxy,
            before,
            contact,
        }
    }

    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    async fn hold_only_original_path(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let original = serde_json::from_value(self.before[0]["initial_data_path"].clone()).unwrap();
        self.pair
            .consumer
            .test_hold_member_transport_paths(
                self.pair.provider.address().id,
                vec![original],
                released.clone(),
            )
            .await
            .unwrap();
        released
    }

    async fn learn_contact(&self, side: usize) {
        let peers = [&self.pair.consumer, &self.pair.provider];
        let reply = peers[side].ping(self.contact[side].clone()).await.unwrap();
        assert_eq!(
            reply["transport"]["connection"],
            self.before[side]["connection"]
        );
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
async fn unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch() {
    let mut cut = NativeStreamCut::new().await;
    cut.learn_contact(0).await;
    cut.proxy.cancel();
    sequence_reply(&mut cut.sender, &mut cut.receiver, 2).await;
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
    .expect("both ends select and confirm a replacement binding");
    for (now, before) in repaired.iter().zip(&cut.before) {
        assert_eq!(now["connection"], before["connection"]);
        assert_eq!(now["stream"], before["stream"]);
    }
    assert_ne!(
        selected_path(&repaired[0]).unwrap()["remote"],
        cut.before[0]["paths"][0]["remote"]
    );
    sequence_reply(&mut cut.sender, &mut cut.receiver, 3).await;
    cut.close().await;
}

#[tokio::test]
async fn restricted_contact_repairs_the_live_native_forwarding_stream() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace("restricted_contact_repairs_the_live_native_forwarding_stream") {
        return;
    }
    let mut cut = NativeStreamCut::new().await;
    let mqtt_before = cut.broker.datagram_publishes();
    let dials_before = cut.independent_dials(0);
    let reverse_dials_before = cut.independent_dials(1);
    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    let release_direct = cut.hold_only_original_path().await;
    cut.learn_contact(0).await;
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let direct = cut.block_direct_tcp();
    let started = Instant::now();
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    {
        let iroh::TransportAddr::Custom(route) = cut.contact[0].addrs.first().unwrap() else {
            unreachable!("fixture uses an MQTT contact");
        };
        tokio::join!(
            sequence_reply(&mut cut.sender, &mut cut.receiver, 2),
            async {
                // The provider listener is also the proxy's backend leg.
                let [_, proxy_backend] = &direct;
                wait_until(|| proxy_backend.dropped() > 0).await;
                cut.proxy.cancel();
                wait_until(|| cut.broker.initial_dials_to(route) > dials_before).await;
                assert!(
                    direct.iter().any(|filter| filter.dropped() > 0),
                    "the original and direct TCP paths must actually be blocked"
                );
                drop(direct);
            },
        );
    }
    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    {
        cut.proxy.cancel();
        let iroh::TransportAddr::Custom(route) = cut.contact[0].addrs.first().unwrap() else {
            unreachable!("fixture uses an MQTT contact");
        };
        tokio::join!(
            sequence_reply(&mut cut.sender, &mut cut.receiver, 2),
            async {
                wait_until(|| cut.broker.initial_dials_to(route) > dials_before).await;
                release_direct.store(true, std::sync::atomic::Ordering::Release);
            },
        );
    }
    let first_reply = started.elapsed();
    assert!(cut.broker.datagram_publishes() > mqtt_before);
    assert_eq!(cut.independent_dials(0), dials_before + 1);
    assert_eq!(cut.independent_dials(1), reverse_dials_before);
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

#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
fn native_cut_namespace(case: &str) -> bool {
    const CHILD: &str = "MIOPUNCH_NATIVE_CUT_NETNS";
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

#[tokio::test]
async fn membership_revocation_closes_the_original_even_when_path_repair_has_started() {
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    if native_cut_namespace(
        "membership_revocation_closes_the_original_even_when_path_repair_has_started",
    ) {
        return;
    }
    let mut cut = NativeStreamCut::new().await;
    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    let release_direct = cut.hold_only_original_path().await;
    cut.learn_contact(0).await;
    cut.broker.mute_datagrams();
    let initial = cut.broker.datagram_publishes();
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    let direct = cut.block_direct_tcp();
    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    cut.proxy.cancel();
    cut.sender.write_all(&2u64.to_be_bytes()).await.unwrap();
    #[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
    {
        let [_, proxy_backend] = &direct;
        wait_until(|| proxy_backend.dropped() > 0).await;
        cut.proxy.cancel();
    }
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
    #[cfg(not(all(target_os = "linux", feature = "nat-lab-test-hooks")))]
    release_direct.store(true, std::sync::atomic::Ordering::Release);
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
    // The outer guard must outlast NativeClient::ping's 5-second exchange_ping budget.
    assert!(
        timeout(IO + Duration::from_secs(2), cut.pair.consumer.ping(cut.pair.target.clone()))
            .await
            .unwrap()
            .is_err()
    );
    assert!(cut.status()[1].is_null());
    cut.close().await;
}

#[tokio::test]
async fn mqtt_member_rejection_ends_the_restricted_first_dial() {
    let broker = relay_contact_broker::Broker::new().await;
    let (_root, provider, consumer, contact) = restricted_service_pair(&broker).await;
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
    broker.close().await;
}

async fn restricted_service_pair(
    broker: &relay_contact_broker::Broker,
) -> (
    tempfile::TempDir,
    NativeClient,
    NativeClient,
    iroh::EndpointAddr,
) {
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url: format!("mqtt://{}/", broker.address),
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
    let provider = NativeClient::open(root.path().join("provider"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let consumer = NativeClient::open(root.path().join("consumer"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let mut contact = provider.invitation().await.unwrap().address().clone();
    contact.addrs.retain(|addr| {
        matches!(addr, iroh::TransportAddr::Custom(address)
        if address.id() == miopunch_native_probe::mqtt_transport::TRANSPORT_ID)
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
    grant_member_forward(
        provider,
        Protocol::Tcp,
        target_address,
        consumer.status().await.node.node_id,
    )
    .await
    .unwrap();
    let (_reply, ()) =
        timeout(Duration::from_secs(20), async {
            tokio::join!(
                async {
                    consumer
                        .forward_exchange(
                            contact.clone(),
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
                    // The initial qualified path may already have handed off to a
                    // different verified UDP path by the time the stream arrives.
                    assert!(
                        transport["paths"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|path| path["selected"] == true
                                && path["remote"]["Ip"].is_string()
                                && path["last_ack_age_ms"].is_number()),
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
) {
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = target.local_addr().unwrap();
    grant_member_forward(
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

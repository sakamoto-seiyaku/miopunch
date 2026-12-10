//! Native member contact ordering and fallback through real admitted connections.
use super::member_forward_qualification::admit;
use crate::common::run_with_large_stack;
use miopunch_native_probe::control_protocol::AuthenticatedControl;
use miopunch_native_probe::{
    admission_gate::{AdmissionGate, ProtocolScope},
    connection_coordinator::{AttemptContext, MEMBER_ALPN, SessionPurpose},
    member_transport::{MemberForwarder, MemberSignalingTransport},
    native_network::NativeNetwork,
    resources::{Resource, ResourceUse},
};
use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
#[path = "../support/member_contact_observation.rs"]
mod member_contact_observation;
use member_contact_observation::{Events, ObservedMember};

#[derive(Debug, Default)]
struct Received {
    facts: serde_json::Value,
    binding: Option<[u8; 32]>,
}
#[derive(Debug)]
struct Echo {
    gate: AdmissionGate,
    expected: iroh::EndpointId,
    received: Arc<Mutex<Received>>,
}
impl iroh::protocol::ProtocolHandler for Echo {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        let mut binding = [0; 32];
        let exported = connection
            .export_keying_material(&mut binding, b"miopunch/contact-priority-test/1", &[])
            .is_ok();
        *self.received.lock().unwrap() = Received {
            facts: serde_json::json!({"identityMatched":connection.remote_id()==self.expected,
                "memberGate":self.gate.allows(&connection,ProtocolScope::Member),
                "strictV1":connection.alpn()==MEMBER_ALPN,"role":"responder",
                "selectedUdp":connection.paths().iter().any(|path|path.is_selected()&&path.is_ip()),
                "bindingExported":exported}),
            binding: exported.then_some(binding),
        };
        while let Ok((send, recv)) = connection.accept_bi().await {
            if miopunch_native_probe::member_message::serve(send, recv)
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }
}
#[derive(Debug)]
struct WarmControl {
    gate: AdmissionGate,
    expected: iroh::EndpointId,
    facts: Arc<Mutex<serde_json::Value>>,
    closed: Arc<tokio::sync::Notify>,
}
impl iroh::protocol::ControlProtocolHandler for WarmControl {
    async fn accept(
        &self,
        connection: iroh::endpoint::ControlConnection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        *self.facts.lock().unwrap() = serde_json::json!({
            "identityMatched":connection.remote_id()==self.expected,
            "bootstrapGate":self.gate.allows(&connection,ProtocolScope::Bootstrap),
            "ordinaryMemberGate":self.gate.allows(&connection,ProtocolScope::Member),
        });
        let exchange = connection.accept_control_exchange().await?;
        let format = iroh::endpoint::ControlMessageFormat::EndTerminated { maximum: 16 };
        if exchange.recv_message(format).await? != b"WARM" {
            return Err(std::io::Error::other("unexpected owned control request").into());
        }
        exchange.send_message(format, b"WARMED").await?;
        drop(exchange);
        connection.closed().await;
        self.closed.notify_one();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DataHint {
    None,
    LiveIp,
    ActiveIp,
    StaleIp,
    WarmCacheLiveIp,
}

async fn run_case(member_unavailable: bool, data_hint: DataHint) {
    const LINK_ALPN: &[u8] = b"miopunch/contact-priority-link/1";
    let directory = tempfile::tempdir().unwrap();
    let events = Events::default();
    let mut forwarder_node = NativeNetwork::create(directory.path().join("forwarder"))
        .await
        .unwrap();
    let mut config = crate::common::local_custom_resource_config(vec![], true);
    config.member_data_relay_disabled = true;
    forwarder_node.save_resource_configuration(&config).unwrap();
    let mut caller_node = admit(&mut forwarder_node, &directory.path().join("caller")).await;
    let receiver_node = admit(&mut forwarder_node, &directory.path().join("receiver")).await;
    for record in forwarder_node.management_history().await.unwrap() {
        caller_node
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let relay_url = relay.http_url().unwrap();
    let mut receiver_config = config.clone();
    receiver_config
        .replacement
        .as_mut()
        .unwrap()
        .push(Resource {
            url: relay_url.to_string(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "receiver retains a real relay outside the member contact".into(),
        });
    receiver_node
        .save_resource_configuration(&receiver_config)
        .unwrap();
    let caller_id = caller_node.status().node_id;
    let receiver_id = receiver_node.status().node_id;
    let forwarder_id = forwarder_node.status().node_id;
    assert!(caller_id != receiver_id && caller_id != forwarder_id && receiver_id != forwarder_id);
    caller_node.close().await;
    receiver_node.close().await;
    forwarder_node.close().await;
    let caller_node = NativeNetwork::open(directory.path().join("caller"))
        .await
        .unwrap();
    let receiver_node = NativeNetwork::open(directory.path().join("receiver"))
        .await
        .unwrap();
    let forwarder_node = NativeNetwork::open(directory.path().join("forwarder"))
        .await
        .unwrap();
    assert_eq!(caller_node.status().node_id, caller_id);
    assert_eq!(receiver_node.status().node_id, receiver_id);
    assert_eq!(forwarder_node.status().node_id, forwarder_id);
    // Keep the expected peer's real old endpoint bound until its maintained
    // replacement has a distinct tuple, then retire it before the attempt.
    let old_receiver = if data_hint == DataHint::StaleIp {
        Some(
            receiver_node
                .bind_endpoint(Ipv4Addr::LOCALHOST)
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let old_receiver_ip = old_receiver
        .as_ref()
        .map(|endpoint| *endpoint.addr().ip_addrs().next().unwrap());
    for node in [&caller_node, &receiver_node, &forwarder_node] {
        node.admission_gate()
            .register_protocol(LINK_ALPN, ProtocolScope::Member);
    }
    let forwarder_resources = forwarder_node
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    forwarder_resources
        .endpoint()
        .set_alpns(vec![LINK_ALPN.to_vec()]);
    let caller_transport = Arc::new(MemberSignalingTransport::new(
        forwarder_resources.endpoint().id(),
        caller_node.admission_gate(),
    ));
    let receiver_transport = Arc::new(MemberSignalingTransport::new(
        forwarder_resources.endpoint().id(),
        receiver_node.admission_gate(),
    ));
    let observed = Arc::new(ObservedMember {
        real: caller_transport.clone(),
        events: events.clone(),
    });
    let caller_resources = caller_node
        .bind_configured_endpoint_with(
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .add_custom_transport(observed),
        )
        .await
        .unwrap();
    let received = Arc::new(Mutex::new(Received::default()));
    let gate = receiver_node.admission_gate();
    let receiver_observation = received.clone();
    let expected_caller = caller_resources.endpoint().id();
    let warm_facts = Arc::new(Mutex::new(serde_json::Value::Null));
    let warm_closed = Arc::new(tokio::sync::Notify::new());
    let warm_handler = WarmControl {
        gate: gate.clone(),
        expected: expected_caller,
        facts: warm_facts.clone(),
        closed: warm_closed.clone(),
    };
    let receiver = receiver_node
        .maintain_network_with_endpoint(
            Ipv4Addr::LOCALHOST,
            |builder| builder.add_custom_transport(receiver_transport.clone()),
            |router| {
                router
                    .accept_control(
                        miopunch_native_probe::admission_gate::CONTROL_ALPN,
                        warm_handler,
                    )
                    .accept(
                        MEMBER_ALPN,
                        Echo {
                            gate,
                            expected: expected_caller,
                            received: receiver_observation,
                        },
                    )
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), receiver.endpoint().online())
        .await
        .unwrap();
    assert!(receiver.addr().relay_urls().any(|url| url == &relay_url));
    assert!(caller_resources.addr().relay_urls().next().is_none());
    let live_receiver_ip = *receiver.addr().ip_addrs().next().unwrap();
    let mut actual_stale_tuple_retired = false;
    if let Some(old) = old_receiver {
        assert_eq!(old.id(), receiver.endpoint().id());
        assert_ne!(old_receiver_ip.unwrap(), live_receiver_ip);
        old.close().await;
        drop(old);
        actual_stale_tuple_retired = tokio::net::UdpSocket::bind(old_receiver_ip.unwrap())
            .await
            .is_ok();
        assert!(
            actual_stale_tuple_retired,
            "the same peer's old tuple must actually retire"
        );
    }
    let mut active_udp_control = None;
    let mut actual_active_udp_control = false;
    if matches!(data_hint, DataHint::ActiveIp | DataHint::WarmCacheLiveIp) {
        let direct_target = iroh::EndpointAddr::new(receiver.endpoint().id())
            .with_addrs([iroh::TransportAddr::Ip(live_receiver_ip)]);
        let control = tokio::time::timeout(
            Duration::from_secs(3),
            caller_resources
                .endpoint()
                .connect(direct_target, MEMBER_ALPN),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(control.remote_id(), receiver.endpoint().id());
        assert_eq!(control.alpn(), MEMBER_ALPN);
        assert!(
            caller_node
                .admission_gate()
                .allows(&control, ProtocolScope::Member)
        );
        assert!(
            control
                .paths()
                .iter()
                .any(|path| path.is_selected() && path.is_ip())
        );
        let active = caller_resources
            .endpoint()
            .remote_info(receiver.endpoint().id())
            .await
            .expect("direct control path must publish remote info");
        assert!(active.addrs().any(|entry| {
            entry.addr() == &iroh::TransportAddr::Ip(live_receiver_ip)
                && matches!(entry.usage(), iroh::endpoint::TransportAddrUsage::Active)
        }));
        active_udp_control = Some(control);
        actual_active_udp_control = true;
    }
    let forwarder = MemberForwarder::new(forwarder_node.admission_gate());
    let mut leases = vec![];
    let mut links = vec![];
    for (endpoint, transport) in [
        (caller_resources.endpoint(), &caller_transport),
        (receiver.endpoint(), &receiver_transport),
    ] {
        let (outgoing, incoming) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                endpoint.connect(forwarder_resources.addr(), LINK_ALPN),
                async { forwarder_resources.endpoint().accept().await.unwrap().await }
            )
        })
        .await
        .unwrap();
        let outgoing = outgoing.unwrap();
        let incoming = incoming.unwrap();
        let (client_lease, server_lease) = tokio::join!(
            transport.attach(&outgoing, Duration::from_secs(30)),
            forwarder.accept_link(&incoming, Duration::from_secs(30))
        );
        leases.extend([client_lease.unwrap(), server_lease.unwrap()]);
        links.extend([outgoing, incoming]);
    }
    assert_eq!(forwarder.active_links(), 2);
    let member_published = || {
        caller_resources
            .endpoint()
            .custom_addrs()
            .iter()
            .any(|route| route.id() == miopunch_native_probe::member_transport::TRANSPORT_ID)
    };
    assert!(
        member_published(),
        "real caller member registration must begin Ready"
    );
    let member_route = receiver_transport.address().unwrap();
    if data_hint == DataHint::WarmCacheLiveIp {
        let warm_target = iroh::EndpointAddr::new(receiver.endpoint().id())
            .with_addrs([iroh::TransportAddr::Custom(member_route.clone())]);
        let warm = tokio::time::timeout(
            Duration::from_secs(3),
            caller_resources.endpoint().connect_control(
                warm_target,
                miopunch_native_probe::admission_gate::CONTROL_ALPN,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(warm.remote_id(), receiver.endpoint().id());
        assert!(
            caller_node
                .admission_gate()
                .allows(&warm, ProtocolScope::Bootstrap)
        );
        assert!(
            !caller_node
                .admission_gate()
                .allows(&warm, ProtocolScope::Member)
        );
        let exchange = warm.open_control_exchange().await.unwrap();
        let format = iroh::endpoint::ControlMessageFormat::EndTerminated { maximum: 16 };
        exchange.send_message(format, b"WARM").await.unwrap();
        assert_eq!(exchange.recv_message(format).await.unwrap(), b"WARMED");
        drop(exchange);
        warm.close(0u32.into(), b"owned restricted warm session ended");
        drop(warm);
        tokio::time::timeout(Duration::from_secs(1), warm_closed.notified())
            .await
            .unwrap();
        // Kernel-backed control M ended at both peers; only its learned route
        // remains in the actual library cache. This wait is fixture observation.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let cached = caller_resources
            .endpoint()
            .remote_info(receiver.endpoint().id())
            .await
            .is_some_and(|info| {
                info.addrs()
                    .any(|entry| entry.addr() == &iroh::TransportAddr::Custom(member_route.clone()))
            });
        assert!(
            cached,
            "the restricted session must populate the actual contact cache"
        );
        let facts = warm_facts.lock().unwrap();
        assert_eq!(facts["identityMatched"], true);
        assert_eq!(facts["bootstrapGate"], true);
        assert_eq!(facts["ordinaryMemberGate"], false);
    }
    let mut target = iroh::EndpointAddr::new(receiver.endpoint().id())
        .with_addrs([iroh::TransportAddr::Custom(member_route)]);
    if data_hint != DataHint::None || member_unavailable {
        let ip = if data_hint == DataHint::StaleIp {
            old_receiver_ip.unwrap()
        } else {
            live_receiver_ip
        };
        target.addrs.insert(iroh::TransportAddr::Ip(ip));
    }
    let coordinator = caller_resources.coordinator();
    if member_unavailable {
        links[0].close(0u32.into(), b"owned unavailable member contact");
        links[1].close(0u32.into(), b"owned unavailable member contact");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !leases[0].is_finished()
                || !leases[1].is_finished()
                || forwarder.active_links() != 1
                || member_published()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !member_published(),
            "the retired link must withdraw its contact route"
        );
    }
    let activity = receiver.business_activity();
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(12);
    let cancel = tokio_util::sync::CancellationToken::new();
    let attempt = AttemptContext::new(deadline, cancel.clone());
    events.begin();
    let connection = coordinator
        .connect(target, SessionPurpose::MemberBusiness, attempt)
        .await
        .expect("one SDK dial yields an admitted member original");
    drop(coordinator);
    assert!(!cancel.is_cancelled());
    assert_eq!(connection.remote_id(), receiver.endpoint().id());
    assert!(
        caller_node
            .admission_gate()
            .allows(&connection, ProtocolScope::Member)
    );
    assert_eq!(connection.alpn(), MEMBER_ALPN);
    assert_eq!(connection.caller_deadline(), Some(deadline));
    assert!(
        connection
            .paths()
            .iter()
            .any(|path| path.is_selected() && path.is_ip())
    );
    let mut before = [0; 32];
    let mut after = [0; 32];
    let label = b"miopunch/contact-priority-test/1";
    connection
        .export_keying_material(&mut before, label, &[])
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(b"PING").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(64).await.unwrap(), b"PONG");
    })
    .await
    .unwrap();
    connection
        .export_keying_material(&mut after, label, &[])
        .unwrap();
    assert_eq!(before, after);
    {
        let receiver = received.lock().unwrap();
        assert_eq!(receiver.binding, Some(before));
        for key in ["identityMatched", "memberGate", "strictV1", "selectedUdp"] {
            assert_eq!(receiver.facts[key], true, "responder {key}");
        }
    }
    assert!(receiver.addr().relay_urls().any(|url| url == &relay_url));
    let member_packets = events
        .snapshot()
        .iter()
        .filter(|event| event["kind"] == "memberSend")
        .count();
    match (member_unavailable, data_hint) {
        (true, _) | (_, DataHint::ActiveIp | DataHint::WarmCacheLiveIp) => {
            assert_eq!(
                member_packets, 0,
                "use the live IP instead of the member contact"
            );
        }
        _ => assert!(
            member_packets > 0,
            "the native member contact must actually be used"
        ),
    }
    connection.close(0u32.into(), b"owned contact selection case ended");
    drop(connection);
    let addresses = [
        caller_resources.endpoint(),
        receiver.endpoint(),
        forwarder_resources.endpoint(),
    ]
    .map(|endpoint| *endpoint.addr().ip_addrs().next().unwrap());
    let updates = receiver.watch_maintenance();
    if let Some(control) = active_udp_control {
        control.close(0u32.into(), b"owned active UDP priority control ended");
    }
    for link in &links {
        link.close(0u32.into(), b"owned member links ended");
    }
    drop(links);
    drop(activity);
    receiver.close().await;
    caller_resources.close().await;
    forwarder_resources.close().await;
    caller_node.close().await;
    forwarder_node.close().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while leases.iter().any(|lease| !lease.is_finished()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("closing the owners must retire the real forwarding leases");
    assert_eq!(forwarder.active_links(), 0);
    assert_eq!(
        updates.borrow().state,
        miopunch_native_probe::network_maintenance::MaintenanceState::Stopped
    );
    for address in addresses {
        assert!(
            tokio::net::UdpSocket::bind(address).await.is_ok(),
            "{address} still bound"
        );
    }
    relay.shutdown().await.unwrap();
}

#[test]
fn available_member_contact_reaches_a_peer_with_an_independent_relay() {
    run_with_large_stack("contact-priority-available", || {
        run_case(false, DataHint::None)
    });
}
#[test]
fn unavailable_member_contact_falls_back_with_original_deadline() {
    run_with_large_stack("contact-priority-unavailable", || {
        run_case(true, DataHint::None)
    });
}

#[test]
fn stale_ip_hint_still_uses_healthy_member_contact() {
    run_with_large_stack("contact-priority-stale-ip", || {
        run_case(false, DataHint::StaleIp)
    });
}
#[test]
fn announced_ip_without_live_provenance_uses_member_contact() {
    run_with_large_stack("contact-priority-announced-ip", || {
        run_case(false, DataHint::LiveIp)
    });
}

#[test]
fn active_udp_ip_data_precedes_member_contact() {
    run_with_large_stack("contact-priority-active-ip", || {
        run_case(false, DataHint::ActiveIp)
    });
}

#[test]
fn live_ip_bootstrap_precedes_cached_member_control_route() {
    run_with_large_stack("contact-priority-warm-cache", || {
        run_case(false, DataHint::WarmCacheLiveIp)
    });
}

#[test]
fn maintained_relay_business_survives_member_signaling_retirement() {
    run_with_large_stack("maintained-native-contact", || async {
        tokio::time::timeout(Duration::from_secs(30), maintained_relay_story())
            .await
            .expect("bounded native startup, application exchange, and shutdown");
    });
}

async fn maintained_relay_story() {
    use crate::common::{MemberSignalingFixture, spawn_local_relay_config, wait_for_maintenance};
    use iroh::{
        EndpointAddr, TransportAddr,
        endpoint::{ConnectOptions, ControlMessageFormat},
    };
    use miopunch_native_probe::{
        admission_gate::CONTROL_ALPN, network_maintenance::MaintenanceState,
        path_selection::PathPreference, resources::ResourceUse,
    };

    let directory = tempfile::tempdir().unwrap();
    let receiver_path = directory.path().join("receiver");
    let caller_path = directory.path().join("caller");
    let mut receiver = NativeNetwork::create(&receiver_path).await.unwrap();
    receiver
        .save_resource_configuration(&crate::common::local_custom_resource_config(vec![], true))
        .unwrap();
    let caller = admit(&mut receiver, &caller_path).await;
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    config.disabled_uses.remove(&ResourceUse::Signaling);
    config.path_selection.preference = PathPreference::PreferRelay;
    let receiver_id = receiver.status().node_id;
    let caller_id = caller.status().node_id;
    for node in [&receiver, &caller] {
        node.save_resource_configuration(&config).unwrap();
    }
    tokio::join!(receiver.close(), caller.close());

    let receiver = NativeNetwork::open(&receiver_path).await.unwrap();
    let caller = NativeNetwork::open(&caller_path).await.unwrap();
    assert_eq!(receiver.status().node_id, receiver_id);
    assert_eq!(caller.status().node_id, caller_id);
    let receiver_gate = receiver.admission_gate();
    let caller_gate = caller.admission_gate();
    let caller_id = iroh::EndpointId::from_bytes(caller_id.as_bytes()).unwrap();
    let signaling = MemberSignalingFixture::new().await;
    let [ct, rt] = signaling.transports.clone();
    let control_facts = Arc::new(Mutex::new(serde_json::Value::Null));
    let closed = Arc::new(tokio::sync::Notify::new());
    let control = WarmControl {
        gate: receiver_gate.clone(),
        expected: caller_id,
        facts: control_facts.clone(),
        closed: closed.clone(),
    };
    let received = Arc::new(Mutex::new(Received::default()));
    let echo = Echo {
        gate: receiver_gate,
        expected: caller_id,
        received: received.clone(),
    };
    let bind = |builder: iroh::endpoint::Builder,
                carrier: Arc<MemberSignalingTransport>,
                socket: std::net::UdpSocket| {
        let local = socket.local_addr().unwrap();
        drop(socket);
        builder
            .clear_ip_transports()
            .bind_addr(local)
            .unwrap()
            .add_custom_transport(carrier)
    };
    let socket = || std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (receiver_socket, caller_socket) = (socket(), socket());
    let (receiver_bind, caller_bind) = (
        receiver_socket.local_addr().unwrap(),
        caller_socket.local_addr().unwrap(),
    );
    let receiver = receiver
        .maintain_network_with_endpoint(
            Ipv4Addr::LOCALHOST,
            |builder| bind(builder, rt.clone(), receiver_socket),
            |router| {
                router
                    .accept_control(CONTROL_ALPN, control)
                    .accept(MEMBER_ALPN, echo)
            },
        )
        .await
        .unwrap();
    let caller = caller
        .maintain_network_with_endpoint(
            Ipv4Addr::LOCALHOST,
            |builder| bind(builder, ct.clone(), caller_socket),
            |router| router,
        )
        .await
        .unwrap();
    assert!(receiver.endpoint().bound_sockets().contains(&receiver_bind));
    assert!(caller.endpoint().bound_sockets().contains(&caller_bind));
    let leases = signaling.attach().await;

    let route = TransportAddr::Custom(rt.address().unwrap());
    let target = EndpointAddr::new(receiver.endpoint().id()).with_addrs([route.clone()]);
    let control = caller
        .endpoint()
        .connect_control_with_opts(
            target,
            CONTROL_ALPN,
            ConnectOptions::new().with_bootstrap_route(route),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    assert!(caller_gate.allows(&control, ProtocolScope::Bootstrap));
    assert!(!caller_gate.allows(&control, ProtocolScope::Member));
    let exchange = control.open_control_exchange().await.unwrap();
    let format = ControlMessageFormat::EndTerminated { maximum: 16 };
    exchange.send_message(format, b"WARM").await.unwrap();
    assert_eq!(exchange.recv_message(format).await.unwrap(), b"WARMED");
    drop(exchange);
    control.close(0u32.into(), b"restricted control finished");
    drop(control);
    closed.notified().await;
    assert_eq!(
        *control_facts.lock().unwrap(),
        serde_json::json!({
            "identityMatched": true, "bootstrapGate": true, "ordinaryMemberGate": false,
        })
    );

    tokio::join!(receiver.endpoint().online(), caller.endpoint().online());
    let target = EndpointAddr::new(receiver.endpoint().id()).with_relay_url(url.parse().unwrap());
    let (member, activity) = caller.connect(target.clone(), MEMBER_ALPN).await.unwrap();
    assert_eq!(member.remote_id(), receiver.endpoint().id());
    assert!(caller_gate.allows(&member, ProtocolScope::Member));
    assert_eq!(
        caller.maintenance_status().state,
        MaintenanceState::BusinessPriority
    );
    assert!(
        member
            .paths()
            .iter()
            .any(|path| path.is_selected() && path.is_relay())
    );
    let ping = async || {
        let (mut send, mut recv) = member.open_bi().await.unwrap();
        send.write_all(b"PING").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(64).await.unwrap(), b"PONG");
    };
    let original = member.stable_id();
    ping().await;
    let binding = received.lock().unwrap().binding.unwrap();
    signaling.close(leases).await;
    assert!(rt.address().is_err() && ct.address().is_err());
    ping().await;
    assert_eq!(member.stable_id(), original);
    let mut retained = [0; 32];
    member
        .export_keying_material(&mut retained, b"miopunch/contact-priority-test/1", &[])
        .unwrap();
    assert_eq!(retained, binding);

    caller.offer_contact(target).await.unwrap();
    drop(activity);
    wait_for_maintenance(&caller, |status| {
        status
            .last_sync
            .as_ref()
            .is_some_and(|sync| sync.complete())
    })
    .await;
    let updates = [caller.watch_maintenance(), receiver.watch_maintenance()];
    member.close(0u32.into(), b"maintained relay story ended");
    drop(member);
    tokio::join!(caller.close(), receiver.close());
    for updates in updates {
        assert_eq!(updates.borrow().state, MaintenanceState::Stopped);
    }
    for bound in [receiver_bind, caller_bind] {
        assert!(
            std::net::UdpSocket::bind(bound).is_ok(),
            "{bound} remains bound"
        );
    }
    relay.shutdown().await.unwrap();
    let receiver = NativeNetwork::open(&receiver_path).await.unwrap();
    assert_eq!(receiver.status().node_id, receiver_id);
    assert_eq!(receiver.resource_configuration().unwrap(), config);
    receiver.close().await;
}

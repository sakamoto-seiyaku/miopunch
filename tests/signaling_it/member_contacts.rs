//! Member address learning through the public Native SDK, including reopening.
#[path = "../support/native_connections.rs"]
mod native_connections;
use iroh::{
    EndpointAddr, TransportAddr,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use miocube_native::{
    admission_gate::ADMISSION_REQUEST_ALPN, connection_coordinator::MEMBER_ALPN,
    manual_admission::ManualExchange, native_network::NativeNetwork,
};
use std::{net::Ipv4Addr, time::Duration};
use tokio::net::UdpSocket;

use crate::common::{local_direct_resource_config, spawn_local_relay_config};

#[derive(Clone, Debug)]
struct Echo;
impl ProtocolHandler for Echo {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let Ok(bytes) = recv.read_to_end(128).await else {
                break;
            };
            if send.write_all(&bytes).await.is_err() {
                break;
            }
            send.finish()?;
        }
        Ok(())
    }
}
async fn join(admin: &mut NativeNetwork, path: &std::path::Path) -> NativeNetwork {
    let mut node = NativeNetwork::join(path, admin.manual_invitation().unwrap())
        .await
        .unwrap();
    configure(admin);
    configure(&node);
    let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let ne = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let (client, server) = native_connections::control_pair(&ne, &ae, ADMISSION_REQUEST_ALPN).await;
    let (request, served) = tokio::join!(
        node.request_manual_admission(&client),
        admin.serve_manual_admission(&server)
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = admin.manual_requests().await.unwrap().pop().unwrap();
    admin.approve_manual_admission(&request).await.unwrap();
    let receive = async {
        let ManualExchange::Materials(material) =
            node.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approval")
        };
        node.complete_manual_admission(material).await.unwrap();
    };
    let (_, served) = tokio::join!(receive, admin.serve_manual_admission(&server));
    served.unwrap();
    ne.close().await;
    ae.close().await;
    node
}
fn configure(node: &NativeNetwork) {
    let mut config = local_direct_resource_config();
    config.tcp_direct_disabled = true;
    node.save_resource_configuration(&config).unwrap();
}

// Reserve stale hint ports for the entire test so no other process can
// turn a negative fixture route into a live peer.
async fn inactive_route() -> UdpSocket {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}
async fn request(connection: &Connection, sequence: u64) {
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    let bytes = sequence.to_be_bytes();
    send.write_all(&bytes).await.unwrap();
    send.finish().unwrap();
    assert_eq!(recv.read_to_end(128).await.unwrap(), bytes);
}
#[tokio::test]
async fn member_redial_learns_active_address_and_survives_reopen() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let directory = tempfile::tempdir().unwrap();
        let client_path = directory.path().join("client");
        let mut server = NativeNetwork::create(directory.path().join("server"))
            .await
            .unwrap();
        let client = join(&mut server, &client_path).await;
        let server_endpoint = server
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let accepting = server_endpoint.endpoint().clone();
        let router = tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                tokio::spawn(async move {
                    if let Ok(c) = incoming.await {
                        let _ = Echo.accept(c).await;
                    }
                });
            }
        });
        let client_endpoint = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap()
            .with_contact_timeout(Duration::from_secs(2))
            .unwrap();
        let actual = server_endpoint.addr();
        let stale_socket = inactive_route().await;
        let stale_address = stale_socket.local_addr().unwrap();
        let old = EndpointAddr::new(actual.id).with_ip_addr(stale_address);
        let first = client_endpoint
            .connect(actual.clone(), MEMBER_ALPN)
            .await
            .unwrap();
        assert_eq!(first.remote_id(), actual.id);
        request(&first, 1).await;
        assert!(client_endpoint.remember_member_contact(&first, EndpointAddr::new(client_endpoint.endpoint().id())).is_err(), "another identity cannot be substituted for the authenticated member");
        client_endpoint.remember_member_contact(&first, actual.clone()).unwrap();
        let second = client_endpoint
            .connect(old.clone(), MEMBER_ALPN)
            .await
            .expect("known active address participates even when absent from caller target");
        assert_eq!(second.remote_id(), actual.id);
        request(&second, 2).await;
        first.close(0u32.into(), b"fixture reopen");
        second.close(0u32.into(), b"fixture reopen");
        client_endpoint.endpoint().close().await;
        drop(client_endpoint);
        client.close().await;
        let client = NativeNetwork::open(&client_path).await.unwrap();
        let client_endpoint = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap()
            .with_contact_timeout(Duration::from_secs(2))
            .unwrap();
        let restored = client_endpoint
            .connect(old.clone(), MEMBER_ALPN)
            .await
            .expect("saved member address participates after reopening");
        assert_eq!(restored.remote_id(), actual.id);
        request(&restored, 3).await;
        assert!(
            restored
                .paths()
                .iter()
                .any(|p| actual.addrs.contains(p.remote_addr()))
        );
        // Cancellation and an already expired caller deadline must win even
        // when the persistent cache contains a usable address.
        use miocube_native::connection_coordinator::{AttemptContext, SessionPurpose, ConnectError};
        let cancelled = tokio_util::sync::CancellationToken::new(); cancelled.cancel();
        assert!(matches!(client_endpoint.coordinator().connect(old.clone(), SessionPurpose::MemberBusiness,
            AttemptContext::new(n0_future::time::Instant::now()+Duration::from_secs(2),cancelled)).await, Err(ConnectError::Cancelled)));
        assert!(matches!(client_endpoint.coordinator().connect(old.clone(), SessionPurpose::MemberBusiness,
            AttemptContext::new(n0_future::time::Instant::now(),tokio_util::sync::CancellationToken::new())).await, Err(ConnectError::DeadlineExceeded)));
        restored.close(0u32.into(), b"fixture stale hint");
        client_endpoint.endpoint().close().await; drop(client_endpoint); client.close().await;
        let file = client_path.join("member.contacts.json");
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for peer in saved.as_array_mut().unwrap() {
            for route in peer["routes"].as_array_mut().unwrap() {
                route["observed_at"] = serde_json::json!(0);
                route["address"] = serde_json::json!(TransportAddr::Ip(stale_address));
            }
        }
        std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
        let mut client = NativeNetwork::open(&client_path).await.unwrap();
        let client_endpoint = client.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap().with_contact_timeout(Duration::from_secs(2)).unwrap();
        let cold = client_endpoint.connect(actual.clone(), MEMBER_ALPN).await.expect("expired wrong hint must be a cold fallback and leave the current address an opportunity");
        request(&cold, 4).await;
        let mut config = client.resource_configuration().unwrap(); config.udp_direct_disabled = true;
        client.save_resource_configuration(&config).unwrap();
        let disabled = client.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        assert!(disabled.connect(actual.clone(), MEMBER_ALPN).await.is_err(), "cached IP cannot reenable disabled UDP");
        disabled.endpoint().close().await;
        config.udp_direct_disabled = false; client.save_resource_configuration(&config).unwrap();
        let mut management = server.begin_management_session();
        let removed = server.manage(&mut management, miocube_native::daily_management::ManagementAction::RemoveMember(client.status().node_id)).await.unwrap();
        let record = server.management_record(removed.record).await.unwrap().unwrap();
        client.ingest_management_record(record.header(), record.body()).await.unwrap();
        assert!(client_endpoint.remember_member_contact(&cold, actual.clone()).is_err(), "signed removal invalidates an existing connection's right to update hints");
        assert!(client_endpoint.connect(actual.clone(), MEMBER_ALPN).await.is_err(), "saved hints cannot resurrect removed membership");
        cold.close(0u32.into(), b"fixture removed");
        client_endpoint.endpoint().close().await; drop(client_endpoint);
        server_endpoint.endpoint().close().await;
        router.await.unwrap();
        client.close().await;
        server.close().await;
    })
    .await
    .expect("bounded member-redial fixture");
}

#[tokio::test]
async fn authenticated_announcements_at_and_one_byte_over_the_snapshot_budget_reopen() {
    const LIMIT: usize = 64 * 1024;
    let (relay, origin, mut config) = spawn_local_relay_config(true).await;
    config.tcp_direct_disabled = true;
    for excess in [0, 1] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("client");
        let file = path.join("member.contacts.json");
        let mut server = NativeNetwork::create(root.path().join("server"))
            .await
            .unwrap();
        let client = join(&mut server, &path).await;
        client.save_resource_configuration(&config).unwrap();
        let serving = server
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let endpoint = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (connection, remote) =
            native_connections::member_pair(endpoint.endpoint(), serving.endpoint(), MEMBER_ALPN)
                .await;
        let id = connection.remote_id();
        // An established transport alone need not have an acknowledged path.
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(request(&connection, 1), async {
                let (mut send, mut recv) = remote.accept_bi().await.unwrap();
                let bytes = recv.read_to_end(8).await.unwrap();
                send.write_all(&bytes).await.unwrap();
                send.finish().unwrap();
            });
            while !connection.paths().iter().any(|path| {
                matches!(path.remote_addr(), TransportAddr::Ip(_))
                    && path.stats().acknowledgment.is_some()
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let announce = |suffix: &str| {
            let url = format!("{origin}{suffix}").parse().unwrap();
            let address = EndpointAddr::new(id).with_addrs([TransportAddr::Relay(url)]);
            endpoint
                .remember_member_contact(&connection, address)
                .unwrap();
        };
        // Size a second same-origin hint from the real persisted first one,
        // including the route separator, timestamp and JSON wrapper.
        announce("a");
        let initial = std::fs::read(&file).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&initial).unwrap();
        let routes = saved[0]["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["verified"], true);
        assert_eq!(routes[1]["verified"], false);
        let route_len = serde_json::to_vec(&routes[1]).unwrap().len();
        let padding = LIMIT + excess - initial.len() - route_len - 1;
        let suffix = "b".repeat(padding + 1);
        for _ in 0..2 {
            announce(&suffix);
            let bytes = std::fs::read(&file).unwrap();
            assert!(bytes.len() <= LIMIT);
            if excess == 0 {
                assert_eq!(bytes.len(), LIMIT);
            }
            let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let retained = saved[0]["routes"].as_array().unwrap();
            assert_eq!(retained.len(), 3 - excess);
            assert_eq!(retained[0]["address"], routes[0]["address"]);
            assert_eq!(retained[0]["verified"], true);
        }
        connection.close(0u32.into(), b"reopen");
        remote.close(0u32.into(), b"reopen");
        endpoint.close().await;
        client.close().await;
        let client = NativeNetwork::open(&path).await.unwrap();
        configure(&client);
        let endpoint = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let accept = async {
            let incoming = serving.endpoint().accept().await.unwrap();
            let remote = incoming.await.unwrap();
            Echo.accept(remote).await.unwrap();
        };
        let dial = async {
            let connection = endpoint
                .connect(EndpointAddr::new(id), MEMBER_ALPN)
                .await
                .unwrap();
            request(&connection, 42).await;
            connection.close(0u32.into(), b"verified route recovered");
        };
        tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(accept, dial) })
            .await
            .unwrap();
        endpoint.close().await;
        serving.close().await;
        client.close().await;
        server.close().await;
    }
    relay.shutdown().await.unwrap();
}

#[derive(Clone, Debug)]
struct ContactEcho(EndpointAddr);
impl ProtocolHandler for ContactEcho {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let Ok(bytes) = recv.read_to_end(8).await else {
                break;
            };
            let Ok(bytes) = <[u8; 8]>::try_from(bytes) else {
                break;
            };
            let reply = serde_json::json!({"id":self.0.id, "sequence":u64::from_be_bytes(bytes), "address":self.0});
            if send.write_all(reply.to_string().as_bytes()).await.is_err() {
                break;
            }
            if send.finish().is_err() {
                break;
            }
        }
        Ok(())
    }
}
#[test]
fn member_contacts_learn_and_reopen_over_loopback_relay_then_redial_by_ip() {
    crate::common::run_with_large_stack("loopback-member-contacts", loopback_member_contacts);
}

async fn loopback_member_contacts() {
    use miocube_native::{
        admission_gate::{PRECODE_REQUEST_ALPN, ProtocolScope},
        client_invitation::{BootstrapContact, ClientInvitation},
        manual_admission::AdmissionStage,
        native_client::NativeClient,
        resources::ResourceUse,
    };

    let root = tempfile::tempdir().unwrap();
    let client_path = root.path().join("client");
    let (relay, relay_url, server_config) = spawn_local_relay_config(true).await;
    let (alternate_relay, alternate_url, alternate_config) = spawn_local_relay_config(true).await;
    let mut client_config = server_config.clone();
    client_config
        .replacement
        .as_mut()
        .unwrap()
        .extend(alternate_config.replacement.unwrap());
    let mut server_config = server_config;
    server_config.tcp_direct_disabled = true;
    client_config.tcp_direct_disabled = true;

    let mut server = NativeNetwork::create(root.path().join("server"))
        .await
        .unwrap();
    server.save_resource_configuration(&server_config).unwrap();
    server
        .admission_gate()
        .register_protocol(PRECODE_REQUEST_ALPN, ProtocolScope::AdmissionRequest);
    let serving = server
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), serving.endpoint().online())
        .await
        .unwrap();
    let actual = serving.addr();
    let relay_address =
        EndpointAddr::new(actual.id).with_addrs([TransportAddr::Relay(relay_url.parse().unwrap())]);
    let ip = serving
        .endpoint()
        .bound_sockets()
        .iter()
        .copied()
        .find(|addr| addr.ip() == Ipv4Addr::LOCALHOST)
        .expect("server has a loopback UDP address");
    let announcement = relay_address.clone().with_ip_addr(ip);
    let code = server
        .issue_precode(miocube_native::service_policy::now() + 1800, Some(1))
        .await
        .unwrap();
    let invitation = ClientInvitation::new(
        code.invitation().encode(),
        relay_address.clone(),
        Some(code.encode()),
        BootstrapContact::from_relay_urls([relay_url]),
    )
    .unwrap();
    let invitation = ClientInvitation::decode(&invitation.encode().unwrap()).unwrap();

    let admit = async {
        let control = std::sync::Arc::new(
            serving
                .endpoint()
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        server.serve_precode_admission(&control).await.unwrap();
        // Keep the control owner until the applicant receives DONE.
        let remaining = control
            .caller_deadline()
            .expect("bounded admission control")
            .saturating_duration_since(n0_future::time::Instant::now());
        let _ = tokio::time::timeout(remaining, control.weak_handle().closed()).await;
    };
    let join = async {
        let client = NativeClient::join_with_resources(
            &client_path,
            &invitation,
            Ipv4Addr::LOCALHOST,
            client_config.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            client.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        client.close().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(admit, join);
    })
    .await
    .expect("bounded loopback precode admission");

    let accepting = serving.endpoint().clone();
    let echo = tokio::spawn(async move {
        let handler = ContactEcho(announcement);
        let mut sessions = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = accepting.accept() => {
                    let Some(incoming) = incoming else { break };
                    let handler = handler.clone();
                    sessions.spawn(async move {
                        if let Ok(connection) = incoming.await {
                            let _ = handler.accept(connection).await;
                        }
                    });
                }
                Some(result) = sessions.join_next() => result.unwrap(),
            }
        }
        while let Some(result) = sessions.join_next().await {
            result.unwrap();
        }
    });
    let stale_socket = inactive_route().await;
    let stale_ip = EndpointAddr::new(actual.id).with_ip_addr(stale_socket.local_addr().unwrap());

    // After learning, each phase reopens the durable node and receives only
    // stale caller hints. Disable UDP for relay redial, then disable relays
    // for IP redial so neither phase can pass on the other transport.
    for (mode, sequence, target) in [
        ("learn", 13601, relay_address),
        (
            "reopen",
            13602,
            stale_ip
                .clone()
                .with_addrs([TransportAddr::Relay(alternate_url.parse().unwrap())]),
        ),
        ("ip", 13603, stale_ip),
    ] {
        let node = NativeNetwork::open(&client_path).await.unwrap();
        let mut config = client_config.clone();
        if mode == "reopen" {
            config.udp_direct_disabled = true;
        }
        if mode == "ip" {
            config.disabled_uses.insert(ResourceUse::DataRelay);
        }
        node.save_resource_configuration(&config).unwrap();
        let endpoint = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap()
            .with_contact_timeout(Duration::from_secs(8))
            .unwrap();
        let connection = endpoint
            .connect(target, MEMBER_ALPN)
            .await
            .unwrap_or_else(|error| panic!("{mode} failed: {error}"));
        assert_eq!(connection.remote_id(), actual.id);
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&u64::to_be_bytes(sequence)).await.unwrap();
        send.finish().unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(8), recv.read_to_end(8192))
            .await
            .unwrap()
            .unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["id"], actual.id.to_string());
        assert_eq!(reply["sequence"], sequence);
        let address: EndpointAddr = serde_json::from_value(reply["address"].clone()).unwrap();
        endpoint
            .remember_member_contact(&connection, address)
            .unwrap();
        connection.close(0u32.into(), b"loopback phase complete"); // MIOPUNCH-136
        endpoint.endpoint().close().await;
        node.close().await;
    }
    serving.endpoint().close().await;
    echo.await.unwrap();
    server.close().await;
    alternate_relay.shutdown().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn recent_unreachable_hint_leaves_time_for_current_target() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let root = tempfile::tempdir().unwrap();
        let client_path = root.path().join("client");
        let mut server = NativeNetwork::create(root.path().join("server")).await.unwrap();
        let client = join(&mut server, &client_path).await;
        let serving = server.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let endpoint = serving.endpoint().clone();
        let task = tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {if let Ok(connection) = incoming.await {let _=Echo.accept(connection).await;}});
            }
        });
        let actual = serving.addr();
        let resource = client.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let first = resource.connect(actual.clone(), MEMBER_ALPN).await.unwrap();
        request(&first, 10).await;
        first.close(0u32.into(), b"fixture prior address went away");
        resource.endpoint().close().await; drop(resource); client.close().await;
        // A formerly working address can disappear inside the preference
        // window. Preserve its legitimate observation time; replace only the
        // destination to make that failure deterministic without waiting.
        let stale_socket = inactive_route().await;
        let stale_address = stale_socket.local_addr().unwrap();
        let file = client_path.join("member.contacts.json");
        let mut hints:serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for peer in hints.as_array_mut().unwrap() {for route in peer["routes"].as_array_mut().unwrap() {
            route["address"] = serde_json::json!(TransportAddr::Ip(stale_address));
        }}
        std::fs::write(&file,serde_json::to_vec(&hints).unwrap()).unwrap();
        let client = NativeNetwork::open(&client_path).await.unwrap();
        let resource = client.bind_configured_endpoint(Ipv4Addr::LOCALHOST).await.unwrap().with_contact_timeout(Duration::from_secs(2)).unwrap();
        let current = resource.connect(actual, MEMBER_ALPN).await.expect("recent unreachable hint must leave caller's current candidate an opportunity inside its original deadline");
        request(&current,11).await;
        current.close(0u32.into(), b"fixture done");
        resource.endpoint().close().await; serving.endpoint().close().await; task.await.unwrap();
        client.close().await; server.close().await;
    }).await.unwrap();
}

#[tokio::test]
async fn current_announcements_survive_a_full_expired_verified_cache() {
    for reannounced in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let client_path = root.path().join("client");
        let mut server = NativeNetwork::create(root.path().join("server"))
            .await
            .unwrap();
        let client = join(&mut server, &client_path).await;
        let old_server = server
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let next_server = server
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let old_address = old_server.addr();
        let next_address = next_server.addr();
        let current_route = old_address
            .addrs
            .iter()
            .find(|a| matches!(a, TransportAddr::Ip(_)))
            .unwrap()
            .clone();
        let next_route = next_address
            .addrs
            .iter()
            .find(|a| matches!(a, TransportAddr::Ip(_)))
            .unwrap()
            .clone();
        let mut routes = vec![
            serde_json::json!({"address":current_route,"observed_at":miocube_native::service_policy::now(),"verified":true}),
        ];
        let mut stale_sockets = Vec::new();
        for index in 0..7 {
            let address = if reannounced && index == 0 {
                next_route.clone()
            } else {
                let socket = inactive_route().await;
                let address = TransportAddr::Ip(socket.local_addr().unwrap());
                stale_sockets.push(socket);
                address
            };
            routes.push(serde_json::json!({"address":address,"observed_at":0,"verified":true}));
        }
        std::fs::write(
            client_path.join("member.contacts.json"),
            serde_json::to_vec(&serde_json::json!([{"id":old_address.id,"routes":routes}]))
                .unwrap(),
        )
        .unwrap();
        let resources = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (connection, remote) = native_connections::member_pair(
            resources.endpoint(),
            old_server.endpoint(),
            MEMBER_ALPN,
        )
        .await;
        let mut announcement = next_address.clone();
        if reannounced {
            // Fill all eight announcement positions. A previously verified but
            // expired copy of next_route must become a current unverified hint,
            // or the other fresh announcements would push it out.
            while announcement.addrs.len() < 8 {
                let socket = inactive_route().await;
                announcement
                    .addrs
                    .insert(TransportAddr::Ip(socket.local_addr().unwrap()));
                stale_sockets.push(socket);
            }
        }
        resources
            .remember_member_contact(&connection, announcement)
            .unwrap();
        if reannounced {
            let saved: serde_json::Value = serde_json::from_slice(
                &std::fs::read(client_path.join("member.contacts.json")).unwrap(),
            )
            .unwrap();
            let peer_id = serde_json::to_value(&next_address.id).unwrap();
            let next_route_json = serde_json::to_value(&next_route).unwrap();
            let saved_route = saved
                .as_array()
                .unwrap()
                .iter()
                .find(|peer| peer["id"] == peer_id)
                .and_then(|peer| peer["routes"].as_array())
                .and_then(|routes| {
                    routes
                        .iter()
                        .find(|route| route["address"] == next_route_json)
                })
                .expect("reannounced expired route must remain in the saved cache");
            assert_eq!(
                saved_route["verified"], false,
                "an announcement must not renew old path verification"
            );
            assert!(saved_route["observed_at"].as_u64().unwrap() > 0);
        }
        connection.close(0u32.into(), b"fixture switching endpoint");
        remote.close(0u32.into(), b"fixture switching endpoint");
        resources.endpoint().close().await;
        drop(resources);
        client.close().await;
        old_server.endpoint().close().await;
        let endpoint = next_server.endpoint().clone();
        let accepting = tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    if let Ok(c) = incoming.await {
                        let _ = Echo.accept(c).await;
                    }
                });
            }
        });
        let client = NativeNetwork::open(&client_path).await.unwrap();
        let resources = client
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap()
            .with_contact_timeout(Duration::from_secs(6))
            .unwrap();
        let restored = resources.connect(old_address, MEMBER_ALPN).await.expect(
            "current authenticated announcement must survive expired verified-cache saturation",
        );
        assert_eq!(restored.remote_id(), next_address.id);
        request(&restored, if reannounced { 22 } else { 21 }).await;
        println!(
            "OBSERVED full-expired-cache reannounced={reannounced} actual-route={:?}",
            restored
                .paths()
                .iter()
                .map(|p| p.remote_addr().to_string())
                .collect::<Vec<_>>()
        );
        restored.close(0u32.into(), b"fixture done");
        resources.endpoint().close().await;
        next_server.endpoint().close().await;
        accepting.await.unwrap();
        client.close().await;
        server.close().await;
    }
}

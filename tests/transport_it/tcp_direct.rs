//! Formal node startup, admission and streams over real direct TCP sockets.
use std::{io, net::Ipv4Addr, sync::Arc, time::Duration};

use crate::common::local_direct_resource_config;

use iroh::{
    Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr,
    endpoint::{
        AdmissionOutcome, ConnectingError, Connection, ControlConfirmation, ControlConnection,
        EndpointAdmission, MemberDirectPaths, MemberFusionAdmission, PortmapperConfig, presets,
    },
};
use miocube_native::control_protocol::AuthenticatedControl;
use miocube_native::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    manual_admission::{AdmissionStage, ManualExchange},
    native_network::NativeNetwork,
    offline_replica::REPLICA_ALPN,
    path_selection::{PathPreference, PathSelectionPolicy},
    resources::ResourceEndpoint,
    tcp_transport::{DATA_TRANSPORT_ID, TcpTransport, Traffic},
};

const BUSINESS: &[u8] = b"miocube/tcp-direct-business/1";
const SHARED: &[u8] = b"test/tcp-direct-member/1";
const DEDICATED: &[u8] = b"test/tcp-direct-dedicated/1";

#[derive(Debug)]
struct MemberTcp(EndpointId);

impl MemberFusionAdmission for MemberTcp {
    async fn authorize(&self, control: &ControlConnection) -> io::Result<ControlConfirmation> {
        assert_eq!(control.remote_id(), self.0);
        Ok(ControlConfirmation::new(async { Ok(()) }))
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        control.remote_id() == self.0
    }

    fn permits_data_path(&self, remote: &TransportAddr) -> bool {
        matches!(remote, TransportAddr::Custom(addr) if addr.id() == DATA_TRANSPORT_ID)
    }

    fn custom_data_transports(&self) -> Vec<u64> {
        vec![DATA_TRANSPORT_ID]
    }
}

#[derive(Debug)]
struct DedicatedTcp(EndpointId);

impl EndpointAdmission for DedicatedTcp {
    async fn admit(&self, control: &ControlConnection) -> io::Result<AdmissionOutcome> {
        assert_eq!(control.alpn(), DEDICATED);
        assert_eq!(control.remote_id(), self.0);
        Ok(AdmissionOutcome::ControlOnly)
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        control.remote_id() == self.0
    }
}

fn tcp_builder(identity: SecretKey, allowed: Vec<u64>) -> iroh::endpoint::Builder {
    Endpoint::builder(presets::Minimal)
        .secret_key(identity)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .clear_relay_transports()
        .add_custom_transport(Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            Arc::new(Traffic::default()),
        )))
        .restricted_data_custom_transports(allowed)
}

#[tokio::test]
async fn shared_member_data_requires_the_endpoints_custom_transport_allowlist() {
    for allowed in [vec![], vec![DATA_TRANSPORT_ID]] {
        let permits_tcp = !allowed.is_empty();
        tokio::time::timeout(Duration::from_secs(5), async {
            let [left, right] = std::array::from_fn(|_| SecretKey::generate());
            let left_id = left.public();
            let right_id = right.public();
            let (client, client_members) = tcp_builder(left, vec![DATA_TRANSPORT_ID])
                .alpns(vec![DEDICATED.to_vec()])
                .restricted(DedicatedTcp(right_id))
                .bind_with_member_fusion(SHARED, MemberTcp(right_id), Duration::from_secs(5))
                .await
                .unwrap();
            let (server, server_members) = tcp_builder(right, allowed)
                .alpns(vec![DEDICATED.to_vec()])
                .restricted(DedicatedTcp(left_id))
                .bind_with_member_fusion(SHARED, MemberTcp(left_id), Duration::from_secs(5))
                .await
                .unwrap();
            let target = EndpointAddr::new(right_id)
                .with_addrs(server.custom_addrs().into_iter().map(TransportAddr::Custom));
            assert_eq!(target.addrs.len(), 1);
            let (outbound, inbound) = tokio::join!(client_members.connect(target.clone()), async {
                server.accept().await.unwrap().await
            });
            if permits_tcp {
                let outbound = outbound.unwrap();
                let accepted = inbound.unwrap();
                let inbound = server_members.accept().await.unwrap().unwrap();
                assert_eq!(inbound.stable_id(), accepted.stable_id());
                for connection in [&outbound, &inbound] {
                    assert!(connection.paths().iter().any(|path| path.is_selected()
                        && matches!(path.remote_addr(), TransportAddr::Custom(addr)
                            if addr.id() == DATA_TRANSPORT_ID)));
                }
                tokio::join!(
                    async {
                        let mut stream = outbound.open_bi().await.unwrap();
                        let (send, recv) = stream.streams();
                        send.write_all(b"TCP member request").await.unwrap();
                        send.finish().unwrap();
                        assert_eq!(recv.read_to_end(64).await.unwrap(), b"TCP member reply");
                    },
                    async {
                        let mut stream = inbound.accept_bi().await.unwrap();
                        let (send, recv) = stream.streams();
                        assert_eq!(recv.read_to_end(64).await.unwrap(), b"TCP member request");
                        send.write_all(b"TCP member reply").await.unwrap();
                        send.finish().unwrap();
                        send.stopped().await.unwrap();
                    }
                );
            } else {
                assert!(
                    matches!(
                        inbound,
                        Err(ConnectingError::AdmissionFailed { ref reason, .. }) if reason.kind() == io::ErrorKind::NotConnected
                    ),
                    "empty endpoint allowlist must exclude the only data path: {inbound:?}"
                );
                assert!(outbound.is_err());
            }

            let (outbound, inbound) =
                tokio::join!(client.connect_control(target, DEDICATED), async {
                    server
                        .accept()
                        .await
                        .unwrap()
                        .accept_control()
                        .unwrap()
                        .await
                });
            let outbound = outbound.unwrap();
            let inbound = inbound.unwrap();
            tokio::join!(
                async {
                    outbound.send_control(b"dedicated request").await.unwrap();
                    assert_eq!(outbound.recv_control().await.unwrap(), b"dedicated reply");
                },
                async {
                    assert_eq!(inbound.recv_control().await.unwrap(), b"dedicated request");
                    inbound.send_control(b"dedicated reply").await.unwrap();
                }
            );
            tokio::join!(client_members.close(), server_members.close());
        })
        .await
        .expect("bounded custom-carrier and dedicated protocol exchanges");
    }
}

fn configure(node: &NativeNetwork, address: &str) {
    let mut config = local_direct_resource_config();
    config.tcp_listen = Some(address.parse().unwrap());
    // The fixture deliberately disables every UDP data socket, independent of
    // whether the host would otherwise allow loopback UDP.
    config.udp_direct_disabled = true;
    node.save_resource_configuration(&config).unwrap();
}

async fn target(endpoint: &ResourceEndpoint) -> EndpointAddr {
    let addr = endpoint.addr();
    let addrs = addr
        .addrs
        .into_iter()
        .filter(|addr| matches!(addr, TransportAddr::Custom(_)))
        .collect::<Vec<_>>();
    assert!(!addrs.is_empty(), "configured startup must advertise TCP");
    assert!(
        endpoint.endpoint().bound_sockets().is_empty(),
        "UDP is disabled"
    );
    EndpointAddr::new(endpoint.endpoint().id()).with_addrs(addrs)
}

async fn connect(
    client: &mut ResourceEndpoint,
    server: &ResourceEndpoint,
    alpn: &[u8],
) -> (Connection, Connection) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let address = target(server).await;
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(12);
        let (out, incoming) = tokio::join!(client.connect(address, alpn), async {
            server
                .endpoint()
                .accept()
                .await
                .unwrap()
                .with_caller_deadline(deadline)
                .await
        });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .expect("bounded formal TCP connection")
}

async fn connect_control(
    client: &mut ResourceEndpoint,
    server: &ResourceEndpoint,
    alpn: &[u8],
) -> (
    miocube_native::control_protocol::ControlOwner,
    std::sync::Arc<iroh::endpoint::ControlConnection>,
) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let address = target(server).await;
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(12);
        let (out, incoming) = tokio::join!(client.connect_control(address, alpn), async {
            server
                .endpoint()
                .accept()
                .await
                .unwrap()
                .with_caller_deadline(deadline)
                .accept_control()
                .unwrap()
                .await
        });
        (out.unwrap(), std::sync::Arc::new(incoming.unwrap()))
    })
    .await
    .expect("bounded formal TCP connection")
}

async fn admit(
    admin: &mut NativeNetwork,
    joining: &mut NativeNetwork,
    ce: &mut ResourceEndpoint,
    se: &ResourceEndpoint,
) {
    let (client, server) = connect_control(ce, se, ADMISSION_REQUEST_ALPN).await;
    let (result, served) = tokio::join!(
        joining.request_manual_admission(&client),
        admin.serve_manual_admission(&server)
    );
    assert!(matches!(result.unwrap(), ManualExchange::AwaitingApproval));
    assert_eq!(served.unwrap(), AdmissionStage::AwaitingApproval);
    let request = admin.manual_requests().await.unwrap().pop().unwrap();
    admin.approve_manual_admission(&request).await.unwrap();
    let receive = async {
        let ManualExchange::Materials(materials) =
            joining.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approved material")
        };
        joining.complete_manual_admission(materials).await.unwrap()
    };
    let (saved, served) = tokio::join!(receive, admin.serve_manual_admission(&server));
    assert_eq!(saved, AdmissionStage::Complete);
    assert_eq!(served.unwrap(), AdmissionStage::Complete);
    client.close(0u32.into(), b"admitted");
    server.close(0u32.into(), b"admitted");
}

async fn formal_path(address: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut joining = NativeNetwork::join(
        dir.path().join("joining"),
        admin.manual_invitation().unwrap(),
    )
    .await
    .unwrap();
    configure(&admin, address);
    configure(&joining, address);
    for node in [&admin, &joining] {
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let se = admin
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let mut ce = joining
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    se.endpoint().set_alpns(vec![
        ADMISSION_REQUEST_ALPN.to_vec(),
        REPLICA_ALPN.to_vec(),
        BUSINESS.to_vec(),
    ]);
    admit(&mut admin, &mut joining, &mut ce, &se).await;
    ce.close().await;
    joining.close().await;
    let mut joining = NativeNetwork::open(dir.path().join("joining"))
        .await
        .unwrap();
    assert_eq!(joining.admission_stage(), AdmissionStage::Complete);
    joining
        .admission_gate()
        .register_protocol(BUSINESS, ProtocolScope::Member);
    joining
        .admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    let mut ce = joining
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    // Publish a new signed control record after admission material delivery;
    // the returning member must actually acquire it over this TCP connection.
    let additional_member = p2panda_core::SigningKey::generate().verifying_key();
    let mut management = admin.begin_management_session();
    let update = admin
        .manage(
            &mut management,
            miocube_native::daily_management::ManagementAction::AddMember(additional_member),
        )
        .await
        .unwrap();
    assert!(
        joining
            .management_record(update.record)
            .await
            .unwrap()
            .is_none()
    );
    let (client, server) = connect(&mut ce, &se, REPLICA_ALPN).await;
    let (synced, served) =
        tokio::join!(joining.sync_replica(&client), admin.serve_replica(&server));
    assert!(synced.unwrap().complete());
    served.unwrap();
    assert!(
        joining
            .management_record(update.record)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        joining
            .status()
            .members
            .iter()
            .any(|(member, _)| *member == additional_member)
    );
    client.close(0u32.into(), b"synced");
    server.close(0u32.into(), b"synced");
    let (client, server) = connect(&mut ce, &se, BUSINESS).await;
    assert!(
        client.paths().iter().any(
            |path| path.is_selected() && matches!(path.remote_addr(), TransportAddr::Custom(_))
        )
    );
    let (mut send, mut receive) = client.open_bi().await.unwrap();
    send.write_all(b"formal TCP business").await.unwrap();
    send.finish().unwrap();
    let (mut reply, mut request) = server.accept_bi().await.unwrap();
    assert_eq!(
        request.read_to_end(128).await.unwrap(),
        b"formal TCP business"
    );
    reply.write_all(b"formal TCP reply").await.unwrap();
    reply.finish().unwrap();
    assert_eq!(receive.read_to_end(128).await.unwrap(), b"formal TCP reply");
    eprintln!(
        "MIO40_REAL listen={address} udp_sockets=0 admission=Complete reopen=true replica=complete business=roundtrip path=Custom"
    );
    client.close(0u32.into(), b"done");
    server.close(0u32.into(), b"done");
    ce.close().await;
    se.close().await;
    joining.close().await;
    admin.close().await;
}

#[tokio::test]
async fn first_real_udp_disabled_tcp_ipv4_admits_syncs_and_transfers() {
    formal_path("127.0.0.1:0").await;
}

#[tokio::test]
async fn priority_wrong_member_identity_cannot_bypass_tcp_admission() {
    let dir = tempfile::tempdir().unwrap();
    let admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let joining = NativeNetwork::join(
        dir.path().join("joining"),
        admin.manual_invitation().unwrap(),
    )
    .await
    .unwrap();
    configure(&admin, "127.0.0.1:0");
    configure(&joining, "127.0.0.1:0");
    let se = admin
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let ce = joining
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap()
        .with_contact_timeout(Duration::from_secs(2))
        .unwrap();
    let mut address = target(&se).await;
    // The IP and port are real; the expected peer identity is independently
    // generated and does not belong to the listening node.
    address.id = iroh::SecretKey::generate().public();
    let (out, incoming) = tokio::join!(
        ce.connect_control(address, ADMISSION_REQUEST_ALPN),
        tokio::time::timeout(Duration::from_secs(3), async {
            se.endpoint()
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
        }),
    );
    assert!(
        out.is_err(),
        "a reachable TCP port must not replace the expected identity"
    );
    assert!(
        !matches!(incoming, Ok(Ok(_))),
        "wrong identity must not yield a usable connection"
    );
    assert!(admin.manual_requests().await.unwrap().is_empty());
    assert_ne!(joining.admission_stage(), AdmissionStage::Complete);
    eprintln!(
        "MIO40_WRONG tcp=reachable wrong_expected_identity=rejected requests=0 admission=not-complete"
    );
    ce.close().await;
    se.close().await;
    joining.close().await;
    admin.close().await;
}

#[tokio::test]
async fn disabled_tcp_candidate_is_not_dialed_even_through_raw_endpoint() {
    use miocube_native::tcp_transport::TcpTransport;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = match listener.local_addr().unwrap() {
        std::net::SocketAddr::V4(addr) => addr,
        _ => unreachable!(),
    };
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    configure(&node, "127.0.0.1:0");
    let mut config = serde_json::to_value(node.resource_configuration().unwrap()).unwrap();
    config["disabled_tcp_addresses"] = serde_json::json!([address.to_string()]);
    node.save_resource_configuration(&serde_json::from_value(config).unwrap())
        .unwrap();
    let endpoint = node
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let target = EndpointAddr::new(iroh::SecretKey::generate().public())
        .with_addrs([TransportAddr::Custom(TcpTransport::address(address))]);
    // Bypass the configured contact wrapper: qualification must still occur
    // inside the fork before the TCP sender opens a socket.
    let (attempt, accepted) = tokio::join!(
        tokio::time::timeout(
            Duration::from_millis(700),
            endpoint
                .endpoint()
                .connect_control(target, ADMISSION_REQUEST_ALPN)
        ),
        tokio::time::timeout(Duration::from_secs(1), listener.accept()),
    );
    assert!(!matches!(attempt, Ok(Ok(_))));
    assert!(
        accepted.is_err(),
        "forbidden TCP candidate was actually dialed"
    );
    eprintln!("MIO40_DISABLED source=raw-endpoint actual_tcp_accepts=0");
    endpoint.close().await;
    node.close().await;
}

#[tokio::test]
async fn available_ipv6_tcp_admits_syncs_and_transfers_independently() {
    // Real environment preflight, not a simulated IPv6 success or ignored test.
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    eprintln!(
        "MIO40_IPV6 environment_listener={}",
        listener.local_addr().unwrap()
    );
    drop(listener);
    formal_path("[::1]:0").await;
}

#[tokio::test]
async fn valid_but_unapproved_identity_cannot_read_member_history_over_tcp() {
    let dir = tempfile::tempdir().unwrap();
    let admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let joining = NativeNetwork::join(
        dir.path().join("joining"),
        admin.manual_invitation().unwrap(),
    )
    .await
    .unwrap();
    for node in [&admin, &joining] {
        configure(node, "127.0.0.1:0");
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let se = admin
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    se.endpoint().set_alpns(vec![REPLICA_ALPN.to_vec()]);
    let ce = joining
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap()
        .with_contact_timeout(Duration::from_secs(6))
        .unwrap();
    let address = target(&se).await;
    let (out, incoming) = tokio::join!(
        ce.connect(address, REPLICA_ALPN),
        tokio::time::timeout(Duration::from_secs(7), async {
            se.endpoint().accept().await.unwrap().await
        }),
    );
    assert!(out.is_err());
    assert!(!matches!(incoming, Ok(Ok(_))));
    assert_ne!(joining.admission_stage(), AdmissionStage::Complete);
    eprintln!("MIO40_UNAPPROVED actual_identity=authenticated member_history=rejected");
    ce.close().await;
    se.close().await;
    joining.close().await;
    admin.close().await;
}

#[tokio::test]
async fn received_revocation_ends_tcp_flow_and_rejects_stale_member() {
    use miocube_native::daily_management::ManagementAction;
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut joining = NativeNetwork::join(
        dir.path().join("joining"),
        admin.manual_invitation().unwrap(),
    )
    .await
    .unwrap();
    for node in [&admin, &joining] {
        configure(node, "127.0.0.1:0");
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
    }
    let se = admin
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    se.endpoint()
        .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec(), BUSINESS.to_vec()]);
    let mut ce = joining
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    admit(&mut admin, &mut joining, &mut ce, &se).await;
    let (client, server) = connect(&mut ce, &se, BUSINESS).await;
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"live").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 4];
    receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"live");
    let mut session = admin.begin_management_session();
    admin
        .manage(
            &mut session,
            ManagementAction::RemoveMember(joining.status().node_id),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), client.closed())
        .await
        .unwrap();
    assert!(server.close_reason().is_some());
    assert!(receive.read_exact(&mut bytes).await.is_err());
    let address = target(&se).await;
    let (out, incoming) = tokio::join!(
        ce.connect(address, BUSINESS),
        tokio::time::timeout(Duration::from_secs(7), async {
            se.endpoint().accept().await.unwrap().await
        }),
    );
    assert!(out.is_err());
    assert!(!matches!(incoming, Ok(Ok(_))));
    eprintln!("MIO40_REVOKED actual_live_stream=ended stale_member_new_connection=rejected");
    ce.close().await;
    se.close().await;
    joining.close().await;
    admin.close().await;
}

#[tokio::test]
async fn cancelling_pending_tcp_contact_closes_actual_carrier() {
    use miocube_native::tcp_transport::TcpTransport;
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    configure(&node, "127.0.0.1:0");
    let endpoint = node
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let raw = endpoint.endpoint().clone();
    let target = EndpointAddr::new(iroh::SecretKey::generate().public()).with_addrs([
        TransportAddr::Custom(TcpTransport::address(listener.local_addr().unwrap())),
    ]);
    let pending =
        tokio::spawn(async move { raw.connect_control(target, ADMISSION_REQUEST_ALPN).await });
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut preface = [0; 6];
    socket.read_exact(&mut preface).await.unwrap();
    endpoint.close().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    eprintln!("MIO40_CANCEL pending_connect=failed actual_socket=eof bounded=true");
    node.close().await;
}

#[tokio::test]
async fn lookup_supplied_disabled_tcp_candidate_is_not_dialed() {
    use iroh::{Endpoint, endpoint::presets};
    use miocube_native::tcp_transport::TcpTransport;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let socket_addr = listener.local_addr().unwrap();
    let id = iroh::SecretKey::generate().public();
    let lookup =
        iroh::address_lookup::memory::MemoryLookup::from_endpoint_info([EndpointAddr::new(id)
            .with_addrs([TransportAddr::Custom(TcpTransport::address(socket_addr))])]);
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    configure(&node, "127.0.0.1:0");
    let mut config = node.resource_configuration().unwrap();
    config.disabled_tcp_addresses.insert(socket_addr);
    node.save_resource_configuration(&config).unwrap();
    let endpoint = node
        .bind_endpoint_with(
            Endpoint::builder(presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_relay_transports()
                .address_lookup(lookup),
        )
        .await
        .unwrap();
    let (attempt, accepted) = tokio::join!(
        tokio::time::timeout(
            Duration::from_millis(700),
            endpoint.connect_control(id, ADMISSION_REQUEST_ALPN)
        ),
        tokio::time::timeout(Duration::from_secs(1), listener.accept()),
    );
    assert!(!matches!(attempt, Ok(Ok(_))));
    assert!(
        accepted.is_err(),
        "lookup must not grant permission to dial a candidate"
    );
    eprintln!("MIO40_DISABLED source=lookup-result actual_tcp_accepts=0");
    endpoint.close().await;
    node.close().await;
}

#[tokio::test]
async fn globally_disabled_tcp_cannot_be_reenabled_by_an_advanced_builder() {
    use iroh::{Endpoint, endpoint::presets};
    use miocube_native::tcp_transport::{TcpTransport, Traffic};
    use std::sync::Arc;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    configure(&node, "127.0.0.1:0");
    let mut config = node.resource_configuration().unwrap();
    config.tcp_direct_disabled = true;
    node.save_resource_configuration(&config).unwrap();
    let normal = node
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(
        normal.addr().addrs.is_empty(),
        "disabled TCP must not be advertised"
    );
    normal.close().await;
    let endpoint = node
        .bind_endpoint_with(
            Endpoint::builder(presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_relay_transports()
                .add_custom_transport(Arc::new(TcpTransport::new(
                    Ipv4Addr::LOCALHOST,
                    Arc::new(Traffic::default()),
                ))),
        )
        .await
        .unwrap();
    let target = EndpointAddr::new(iroh::SecretKey::generate().public()).with_addrs([
        TransportAddr::Custom(TcpTransport::address(listener.local_addr().unwrap())),
    ]);
    let (attempt, accepted) = tokio::join!(
        tokio::time::timeout(
            Duration::from_millis(700),
            endpoint.connect_control(target, ADMISSION_REQUEST_ALPN)
        ),
        tokio::time::timeout(Duration::from_secs(1), listener.accept()),
    );
    assert!(!matches!(attempt, Ok(Ok(_))));
    assert!(
        accepted.is_err(),
        "explicit builder must not override persisted TCP disable"
    );
    eprintln!("MIO40_DISABLED scope=global source=advanced-builder actual_tcp_accepts=0");
    endpoint.close().await;
    node.close().await;
}

#[tokio::test]
async fn tcp_only_network_change_reconnects_on_the_replacement_source() {
    use std::net::{Ipv6Addr, SocketAddr};

    use iroh::endpoint::{ConnectOptions, IncomingAddr, LocalTransportAddr};
    use n0_watcher::Watchable;
    use netwatch::interfaces::{Interface, InterfaceSpec, IpNet, Ipv4Net, Ipv6Net, State};

    async fn exchange(
        client: &Endpoint,
        server: &Endpoint,
        listener: &TcpTransport,
        payload: &[u8],
    ) -> (Connection, Connection, SocketAddr) {
        let expected = TcpTransport::address(listener.bound_socket_addr().unwrap());
        while server.custom_addrs() != std::slice::from_ref(&expected) {
            tokio::task::yield_now().await;
        }
        // Do not let a cached route for the same peer carry the new handshake.
        let route = TransportAddr::Custom(expected.clone());
        let target = EndpointAddr::new(server.id()).with_addrs([route.clone()]);
        let options = ConnectOptions::new().with_bootstrap_route(route);
        let (outbound, (inbound, peer)) = tokio::join!(
            async {
                client
                    .connect_with_opts(target, BUSINESS, options)
                    .await
                    .unwrap()
                    .await
                    .unwrap()
            },
            async {
                let incoming = server.accept().await.unwrap();
                assert_eq!(
                    incoming.local_addr(),
                    LocalTransportAddr::Custom(Some(expected))
                );
                let IncomingAddr::Custom(remote) = incoming.remote_addr() else {
                    panic!("expected a TCP carrier");
                };
                let peer = TcpTransport::socket_addr(&remote).unwrap();
                (incoming.await.unwrap(), peer)
            }
        );
        let mut send = outbound.open_uni().await.unwrap();
        send.write_all(payload).await.unwrap();
        send.finish().unwrap();
        let mut recv = inbound.accept_uni().await.unwrap();
        assert_eq!(recv.read_to_end(64).await.unwrap(), payload);
        assert!(listener.has_circuit(peer));
        (outbound, inbound, peer)
    }

    let network = |addr| {
        State::from_interfaces(
            vec![Interface::from_spec(InterfaceSpec {
                name: "lo".into(),
                index: 1,
                is_up: true,
                addrs: vec![addr],
                ..Default::default()
            })],
            None,
        )
    };
    let source = Watchable::new(network(IpNet::V4(
        Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap(),
    )));
    let old = Arc::new(
        TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()))
            .with_unmonitored_interfaces(source.clone()),
    );
    let new = Arc::new(
        TcpTransport::listen("[::1]:0".parse().unwrap(), Arc::new(Traffic::default()))
            .with_unmonitored_interfaces(source.clone()),
    );
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        let client = builder()
            .add_custom_transport(Arc::new(TcpTransport::new(
                Ipv4Addr::LOCALHOST,
                Arc::new(Traffic::default()),
            )))
            .add_custom_transport(Arc::new(TcpTransport::listen(
                "[::1]:0".parse().unwrap(),
                Arc::new(Traffic::default()),
            )))
            .bind()
            .await
            .unwrap();
        let server = builder()
            .add_custom_transport(old.clone())
            .add_custom_transport(new.clone())
            .alpns(vec![BUSINESS.to_vec()])
            .bind()
            .await
            .unwrap();
        assert!(client.bound_sockets().is_empty() && server.bound_sockets().is_empty());
        let (first, first_peer, old_socket) = exchange(&client, &server, &old, b"before").await;
        source
            .set(network(IpNet::V6 {
                net: Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).unwrap(),
                scope_id: 0,
                flags: Default::default(),
            }))
            .unwrap();
        server.network_change().await;
        while old.has_circuit(old_socket) {
            tokio::task::yield_now().await;
        }
        let (second, second_peer, new_socket) = exchange(&client, &server, &new, b"after").await;
        assert!(old_socket.is_ipv4() && new_socket.is_ipv6());
        assert_ne!(first.stable_id(), second.stable_id());
        assert_ne!(first_peer.stable_id(), second_peer.stable_id());
        tokio::join!(client.close(), server.close());
    })
    .await
    .expect("TCP source withdrawal and a fresh connection on the same endpoints");
}

#[tokio::test]
async fn physical_tcp_loss_ends_old_stream_and_later_contact_is_a_new_connection() {
    use miocube_native::tcp_transport::TcpTransport;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    let builder = || {
        Endpoint::builder(presets::Minimal).transport_config(
            iroh::endpoint::QuicTransportConfig::builder()
                .max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
                .build(),
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut joining = NativeNetwork::join(
        dir.path().join("joining"),
        admin.manual_invitation().unwrap(),
    )
    .await
    .unwrap();
    for node in [&admin, &joining] {
        configure(node, "127.0.0.1:0");
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
    }
    let se = admin
        .bind_configured_endpoint_with(builder())
        .await
        .unwrap();
    se.endpoint()
        .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec(), BUSINESS.to_vec()]);
    let mut ce = joining
        .bind_configured_endpoint_with(builder())
        .await
        .unwrap();
    admit(&mut admin, &mut joining, &mut ce, &se).await;

    ce.close().await;
    se.close().await;
    let se = admin
        .bind_configured_endpoint_with(builder())
        .await
        .unwrap();
    se.endpoint().set_alpns(vec![BUSINESS.to_vec()]);
    let mut ce = joining
        .bind_configured_endpoint_with(builder())
        .await
        .unwrap();

    // A controlled byte-forwarding TCP fixture changes only the untrusted
    // route preface; all QUIC/TLS packets and peer identities remain real.
    let direct = target(&se).await;
    let TransportAddr::Custom(custom) = direct.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let server_address = TcpTransport::socket_addr(custom).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let proxy_address = listener.local_addr().unwrap();
    let (cut, stop) = tokio::sync::oneshot::channel::<()>();
    let proxy = tokio::spawn(async move {
        let (mut downstream, _) = listener.accept().await.unwrap();
        let mut upstream = TcpStream::connect(server_address).await.unwrap();
        let mut preface = [0; 6];
        downstream.read_exact(&mut preface).await.unwrap();
        upstream
            .write_all(TcpTransport::address(proxy_address).data())
            .await
            .unwrap();
        upstream.read_exact(&mut preface).await.unwrap();
        downstream
            .write_all(TcpTransport::address(proxy_address).data())
            .await
            .unwrap();
        tokio::select! {
            _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {},
            _ = stop => {},
        }
        // Dropping both sockets and the listener removes this physical path.
    });
    let target = EndpointAddr::new(se.endpoint().id())
        .with_addrs([TransportAddr::Custom(TcpTransport::address(proxy_address))]);
    let (out, incoming) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(ce.connect(target, BUSINESS), async {
            se.endpoint().accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let (client, server) = (out.unwrap(), incoming.unwrap());
    let old_id = client.stable_id();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before cut").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 10];
    receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"before cut");
    let cut_at = std::time::Instant::now();
    cut.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), proxy)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(13), client.closed())
        .await
        .unwrap();
    eprintln!(
        "MIO40_CUT_TIMEOUT elapsed_ms={}",
        cut_at.elapsed().as_millis()
    );
    assert!(client.close_reason().is_some());
    assert!(
        tokio::time::timeout(Duration::from_secs(2), receive.read_exact(&mut bytes))
            .await
            .unwrap()
            .is_err()
    );
    assert!(send.write_all(b"after cut").await.is_err());
    let (replacement, peer) = connect(&mut ce, &se, BUSINESS).await;
    assert_ne!(replacement.stable_id(), old_id);
    assert!(
        client.close_reason().is_some(),
        "the old connection remains closed"
    );
    eprintln!(
        "MIO40_CUT physical_tcp=lost old_stream=failed original_connection=closed later_connection=new"
    );
    replacement.close(0u32.into(), b"done");
    peer.close(0u32.into(), b"done");
    ce.close().await;
    se.close().await;
    joining.close().await;
    admin.close().await;
}

// This fixture delivers POSIX SIGINT to the CLI child by PID.
#[cfg(unix)]
#[tokio::test]
async fn normal_cli_starts_with_tcp_only_and_exits_on_interrupt() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        sync::mpsc,
    };
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node");
    let node = NativeNetwork::create(&path).await.unwrap();
    configure(&node, "127.0.0.1:0");
    let id = node.status().node_id.to_string();
    node.close().await;
    let mut child = Child(
        Command::new(test_cli::executable())
            .args(["network", "run"])
            .arg(&path)
            .arg("127.0.0.1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut ready = String::new();
        BufReader::new(stdout).read_line(&mut ready).unwrap();
        let _ = sender.send(ready);
    });
    let ready = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    reader.join().unwrap();
    let fields = ready.split_whitespace().collect::<Vec<_>>();
    assert_eq!(&fields[..2], &["READY", &id]);
    let address: std::net::SocketAddr = fields[2].parse().unwrap();
    assert!(address.ip().is_loopback() && address.port() != 0);
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.0.id() as i32).unwrap(),
        rustix::process::Signal::INT,
    )
    .unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    eprintln!("MIO40_CLI tcp_only_ready={address} interrupt_exit=0");
}

#[derive(Debug)]
struct MemberUdpAndTcp(EndpointId);

impl MemberFusionAdmission for MemberUdpAndTcp {
    async fn authorize(&self, control: &ControlConnection) -> io::Result<ControlConfirmation> {
        assert_eq!(control.remote_id(), self.0);
        Ok(ControlConfirmation::new(async { Ok(()) }))
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        control.remote_id() == self.0
    }

    fn permits_data_path(&self, remote: &TransportAddr) -> bool {
        matches!(remote, TransportAddr::Ip(_))
            || matches!(remote, TransportAddr::Custom(addr) if addr.id() == DATA_TRANSPORT_ID)
    }

    fn custom_data_transports(&self) -> Vec<u64> {
        vec![DATA_TRANSPORT_ID]
    }

    fn member_direct(&self) -> Option<&dyn MemberDirectPaths> {
        Some(self)
    }
}

impl MemberDirectPaths for MemberUdpAndTcp {
    fn transport_id(&self) -> u64 {
        DATA_TRANSPORT_ID
    }

    fn permits_candidate(&self, address: &iroh_base::CustomAddr) -> bool {
        address.id() == DATA_TRANSPORT_ID
    }
}

#[tokio::test]
async fn member_direct_tcp_bulk_unidirectional_transfer_and_primary_stays_alive_past_standby_grace()
{
    tokio::time::timeout(Duration::from_secs(60), async {
        let [left, right] = std::array::from_fn(|_| SecretKey::generate());
        let left_id = left.public();
        let right_id = right.public();
        let client_traffic = Arc::new(Traffic::default());
        let server_traffic = Arc::new(Traffic::default());
        let client_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            client_traffic.clone(),
        ));
        let server_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            server_traffic.clone(),
        ));
        let grace = Duration::from_millis(500);

        let (client, client_members) = Endpoint::builder(presets::Minimal)
            .secret_key(left)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
            .add_custom_transport(client_tcp.clone())
            .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
            .member_standby_recycle_grace(grace)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(right_id))
            .bind_with_member_fusion(SHARED, MemberTcp(right_id), Duration::from_secs(5))
            .await
            .unwrap();
        let (server, server_members) = Endpoint::builder(presets::Minimal)
            .secret_key(right)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
            .add_custom_transport(server_tcp.clone())
            .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
            .member_standby_recycle_grace(grace)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(left_id))
            .bind_with_member_fusion(SHARED, MemberTcp(left_id), Duration::from_secs(5))
            .await
            .unwrap();

        let target = EndpointAddr::new(right_id)
            .with_addrs(server.custom_addrs().into_iter().map(TransportAddr::Custom));
        let (outbound, accepted) = tokio::join!(client_members.connect(target), async {
            server.accept().await.unwrap().await
        });
        let outbound = outbound.unwrap();
        let _ = accepted.unwrap();
        let inbound = server_members.accept().await.unwrap().unwrap();

        // Phase 1: High-throughput unidirectional bulk transfer (4 MiB) with zero reverse app writes.
        const BULK_BYTES: usize = 4 * 1024 * 1024;
        const CHUNK_SIZE: usize = 64 * 1024;
        let expected_bulk: Vec<u8> = (0..BULK_BYTES).map(|i| (i % 251) as u8).collect();
        let send_bulk = expected_bulk.clone();
        let (sent_ok, recv_bulk) = tokio::join!(
            async {
                let mut stream = outbound.open_bi().await.unwrap();
                let (send, _recv) = stream.streams();
                for chunk in send_bulk.chunks(CHUNK_SIZE) {
                    send.write_all(chunk).await.unwrap();
                }
                send.finish().unwrap();
                send.stopped().await.unwrap();
            },
            async {
                let mut stream = inbound.accept_bi().await.unwrap();
                let (_send, recv) = stream.streams();
                recv.read_to_end(BULK_BYTES + 1024).await.unwrap()
            }
        );
        let () = sent_ok;
        assert_eq!(recv_bulk.len(), BULK_BYTES);
        assert_eq!(recv_bulk, expected_bulk);

        // Phase 2: Sustained unidirectional stream strictly exceeding 20s (22s total) with
        // zero reverse application stream writes (receiver never writes to its send half).
        const TICKS: usize = 44;
        const TICK_BYTES: usize = 4096;
        let phase2_started = tokio::time::Instant::now();
        let ((), received_ticks) = tokio::join!(
            async {
                let mut stream = outbound.open_bi().await.unwrap();
                let (send, _recv) = stream.streams();
                for tick in 0..TICKS {
                    let payload = vec![(tick % 251) as u8; TICK_BYTES];
                    send.write_all(&payload).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                send.finish().unwrap();
                send.stopped().await.unwrap();
            },
            async {
                let mut stream = inbound.accept_bi().await.unwrap();
                let (_send, recv) = stream.streams();
                recv.read_to_end(TICKS * TICK_BYTES + 1024).await.unwrap()
            }
        );
        assert!(
            phase2_started.elapsed() > Duration::from_secs(20),
            "AC2 sustained unidirectional transfer must exceed 20s, actual={:?}",
            phase2_started.elapsed()
        );
        assert_eq!(received_ticks.len(), TICKS * TICK_BYTES);
        for tick in 0..TICKS {
            let slice = &received_ticks[tick * TICK_BYTES..(tick + 1) * TICK_BYTES];
            assert!(slice.iter().all(|&b| b == (tick % 251) as u8));
        }

        // Phase 3: When direct TCP is itself the primary path, remaining idle past the standby
        // grace period must NOT recycle or close the TCP path or its underlying circuit.
        tokio::time::sleep(grace * 3).await;
        assert!(outbound.close_reason().is_none());
        assert!(
            outbound.paths().iter().any(|path| path.is_selected()
                && matches!(path.remote_addr(), TransportAddr::Custom(addr)
                    if addr.id() == DATA_TRANSPORT_ID)),
            "primary direct TCP path must stay selected after standby grace"
        );
        let total_exits = |t: &Traffic| {
            t.closed_circuits.load(std::sync::atomic::Ordering::Relaxed)
                + t.cancelled_circuits
                    .load(std::sync::atomic::Ordering::Relaxed)
                + t.failed_circuits.load(std::sync::atomic::Ordering::Relaxed)
        };
        assert_eq!(
            total_exits(&client_traffic),
            0,
            "primary direct TCP circuit on client must remain open without disconnect"
        );
        assert_eq!(
            total_exits(&server_traffic),
            0,
            "primary direct TCP circuit on server must remain open without disconnect"
        );
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            assert_eq!(
                client_tcp.active_circuits(),
                1,
                "primary direct TCP circuit on client must remain open"
            );
            assert_eq!(
                server_tcp.active_circuits(),
                1,
                "primary direct TCP circuit on server must remain open"
            );
        }

        // Confirm traffic still flows cleanly after standby wait.
        tokio::join!(
            async {
                let mut stream = outbound.open_bi().await.unwrap();
                let (send, recv) = stream.streams();
                send.write_all(b"post-idle-ping").await.unwrap();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(64).await.unwrap(), b"post-idle-pong");
            },
            async {
                let mut stream = inbound.accept_bi().await.unwrap();
                let (send, recv) = stream.streams();
                assert_eq!(recv.read_to_end(64).await.unwrap(), b"post-idle-ping");
                send.write_all(b"post-idle-pong").await.unwrap();
                send.finish().unwrap();
                send.stopped().await.unwrap();
            }
        );

        tokio::join!(client_members.close(), server_members.close());
    })
    .await
    .expect("bulk direct TCP transfer and primary retention past standby grace");
}

#[tokio::test]
async fn member_standby_recycles_idle_secondary_tcp_closes_sockets_and_redials_from_retained_hint()
{
    tokio::time::timeout(Duration::from_secs(25), async {
        use std::sync::atomic::Ordering;
        let [left, right] = std::array::from_fn(|_| SecretKey::generate());
        let left_id = left.public();
        let right_id = right.public();
        let client_traffic = Arc::new(Traffic::default());
        let server_traffic = Arc::new(Traffic::default());
        let client_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            client_traffic.clone(),
        ));
        let server_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            server_traffic.clone(),
        ));
        let grace = Duration::from_millis(600);
        let total_exits = |t: &Traffic| {
            t.closed_circuits.load(Ordering::Relaxed)
                + t.cancelled_circuits.load(Ordering::Relaxed)
                + t.failed_circuits.load(Ordering::Relaxed)
        };
        // Raw loopback RTT can favor TCP under load, making it ineligible for standby recycling.
        let policy = PathSelectionPolicy {
            preference: PathPreference::Quality,
            reevaluation_interval_ms: 250,
        };

        let (_client, client_members) = Endpoint::builder(presets::Minimal)
            .secret_key(left)
            .connection_path_selector(policy.native_selector().unwrap())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .clear_relay_transports()
            .add_custom_transport(client_tcp.clone())
            .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
            .member_standby_recycle_grace(grace)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(right_id))
            .bind_with_member_fusion(SHARED, MemberUdpAndTcp(right_id), Duration::from_secs(5))
            .await
            .unwrap();
        let (server, server_members) = Endpoint::builder(presets::Minimal)
            .secret_key(right)
            .connection_path_selector(policy.native_selector().unwrap())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .clear_relay_transports()
            .add_custom_transport(server_tcp.clone())
            .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
            .member_standby_recycle_grace(grace)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(left_id))
            .bind_with_member_fusion(SHARED, MemberUdpAndTcp(left_id), Duration::from_secs(5))
            .await
            .unwrap();

        let mut target_addrs: Vec<TransportAddr> = server
            .bound_sockets()
            .into_iter()
            .map(TransportAddr::Ip)
            .collect();
        target_addrs.extend(server.custom_addrs().into_iter().map(TransportAddr::Custom));
        assert!(target_addrs.iter().any(TransportAddr::is_ip));
        assert!(target_addrs.iter().any(|addr| {
            matches!(addr, TransportAddr::Custom(custom) if custom.id() == DATA_TRANSPORT_ID)
        }));
        let target = EndpointAddr::new(right_id).with_addrs(target_addrs);

        let (outbound, accepted) = tokio::join!(client_members.connect(target), async {
            server.accept().await.unwrap().await
        });
        let outbound = outbound.unwrap();
        let _ = accepted.unwrap();
        let inbound = server_members.accept().await.unwrap().unwrap();

        let has_selected_udp = |conn: &iroh::endpoint::MemberConnection| {
            conn.paths()
                .iter()
                .any(|p| p.is_selected() && p.remote_addr().is_ip())
        };
        let has_tcp_path = |conn: &iroh::endpoint::MemberConnection| {
            conn.paths().iter().any(|p| {
                matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)
            })
        };

        // Hold an initial business stream briefly so both primary UDP and secondary direct TCP
        // paths come online and get acknowledged/recorded as verified hints.
        let (biz_out, biz_in) = tokio::join!(outbound.open_bi(), inbound.accept_bi());
        let mut biz_out = biz_out.unwrap();
        let mut biz_in = biz_in.unwrap();
        tokio::join!(
            async {
                biz_out.streams().0.write_all(b"warm").await.unwrap();
            },
            async {
                let mut buf = [0u8; 4];
                biz_in.streams().1.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"warm");
            }
        );

        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < ready_deadline {
            if has_selected_udp(&outbound)
                && has_tcp_path(&outbound)
                && client_traffic.sent_packets.load(Ordering::Relaxed) > 0
                && server_traffic.received_packets.load(Ordering::Relaxed) > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            has_selected_udp(&outbound),
            "expected healthy native UDP to be selected as primary path"
        );
        assert!(
            has_tcp_path(&outbound),
            "expected secondary direct TCP path to open during active business"
        );
        assert_eq!(total_exits(&client_traffic), 0);
        assert_eq!(total_exits(&server_traffic), 0);
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            assert_eq!(client_tcp.active_circuits(), 1);
            assert_eq!(server_tcp.active_circuits(), 1);
        }

        // While an ordinary business stream remains active past the standby grace period,
        // the secondary direct TCP path and its underlying socket must NOT be recycled.
        tokio::time::sleep(grace * 2).await;
        tokio::join!(
            async {
                biz_out.streams().0.write_all(b"busy").await.unwrap();
            },
            async {
                let mut buf = [0u8; 4];
                biz_in.streams().1.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"busy");
            }
        );
        assert!(
            has_selected_udp(&outbound),
            "primary UDP path must stay selected during active business"
        );
        assert!(
            has_tcp_path(&outbound),
            "secondary direct TCP path must NOT be recycled while ordinary business is active"
        );
        assert_eq!(
            total_exits(&client_traffic),
            0,
            "client TCP circuit must stay open while ordinary business is active"
        );
        assert_eq!(
            total_exits(&server_traffic),
            0,
            "server TCP circuit must stay open while ordinary business is active"
        );
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            assert_eq!(client_tcp.active_circuits(), 1);
            assert_eq!(server_tcp.active_circuits(), 1);
        }

        // Close the business stream so the shared member session enters idle standby.
        tokio::join!(
            async {
                let (send, recv) = biz_out.streams();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(16).await.unwrap(), b"done");
            },
            async {
                let (send, recv) = biz_in.streams();
                assert!(recv.read_to_end(16).await.unwrap().is_empty());
                send.write_all(b"done").await.unwrap();
                send.finish().unwrap();
                send.stopped().await.unwrap();
            }
        );
        drop((biz_out, biz_in));

        // After the standby grace elapses, the idle secondary direct TCP path must be gracefully
        // closed AND its underlying TCP sockets/tasks must close on both sides (zero leak).
        let assert_recycled = async |expected_exits: u64| {
            let recycle_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while tokio::time::Instant::now() < recycle_deadline {
                if !has_tcp_path(&outbound)
                    && total_exits(&client_traffic) == expected_exits
                    && total_exits(&server_traffic) == expected_exits
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert!(
                has_selected_udp(&outbound),
                "primary UDP path must stay healthy and selected during standby recycling"
            );
            assert!(
                !has_tcp_path(&outbound),
                "idle secondary direct TCP path must be recycled after standby grace"
            );
            assert_eq!(
                total_exits(&client_traffic),
                expected_exits,
                "client underlying TCP socket must close when secondary path is abandoned"
            );
            assert_eq!(
                total_exits(&server_traffic),
                expected_exits,
                "server underlying TCP socket must close cleanly (zero leak)"
            );
            assert_eq!(
                server_traffic.failed_circuits.load(Ordering::Relaxed),
                0,
                "server underlying TCP socket must close gracefully without error"
            );
            #[cfg(feature = "nat-lab-test-hooks")]
            {
                assert_eq!(
                    client_tcp.active_circuits(),
                    0,
                    "client underlying TCP socket must close when secondary path is abandoned"
                );
                assert_eq!(
                    server_tcp.active_circuits(),
                    0,
                    "server underlying TCP socket must close cleanly (zero leak)"
                );
            }
        };
        assert_recycled(1).await;

        // Reopen ordinary business on the same member session without changing network generation:
        // the retained verified TCP address hint must allow automatic redial & path restoration.
        let sent_before_redial = client_traffic.sent_packets.load(Ordering::Relaxed);
        let recv_before_redial = server_traffic.received_packets.load(Ordering::Relaxed);
        let (biz2_out, biz2_in) = tokio::join!(outbound.open_bi(), inbound.accept_bi());
        let mut biz2_out = biz2_out.unwrap();
        let mut biz2_in = biz2_in.unwrap();
        tokio::join!(
            async {
                biz2_out.streams().0.write_all(b"redial").await.unwrap();
            },
            async {
                let mut buf = [0u8; 6];
                biz2_in.streams().1.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"redial");
            }
        );

        let redial_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < redial_deadline {
            if has_tcp_path(&outbound)
                && client_traffic.sent_packets.load(Ordering::Relaxed) > sent_before_redial
                && server_traffic.received_packets.load(Ordering::Relaxed) > recv_before_redial
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            has_tcp_path(&outbound),
            "retained verified direct TCP hint must redial when business resumes"
        );
        assert!(
            client_traffic.sent_packets.load(Ordering::Relaxed) > sent_before_redial,
            "client TCP circuit must re-establish and send packets on redial"
        );
        assert!(
            server_traffic.received_packets.load(Ordering::Relaxed) > recv_before_redial,
            "server TCP circuit must re-establish and receive packets on redial"
        );
        assert_eq!(total_exits(&client_traffic), 1);
        assert_eq!(total_exits(&server_traffic), 1);
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            assert_eq!(
                client_tcp.active_circuits(),
                1,
                "client TCP circuit must re-establish on redial"
            );
            assert_eq!(
                server_tcp.active_circuits(),
                1,
                "server TCP circuit must re-establish on redial"
            );
        }

        tokio::join!(
            async {
                let (send, recv) = biz2_out.streams();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(16).await.unwrap(), b"ok");
            },
            async {
                let (send, recv) = biz2_in.streams();
                assert!(recv.read_to_end(16).await.unwrap().is_empty());
                send.write_all(b"ok").await.unwrap();
                send.finish().unwrap();
                send.stopped().await.unwrap();
            }
        );
        drop((biz2_out, biz2_in));
        assert_recycled(2).await;

        tokio::join!(client_members.close(), server_members.close());
    })
    .await
    .expect("standby secondary TCP recycle and retained-hint redial");
}

#[tokio::test]
async fn shared_member_session_coordinates_primary_path_and_bidirectional_backup_veto() {
    use iroh::endpoint::transports::{
        ConnectionPathSelector, PathSelection, PathSelectionContext, PathStatus,
    };
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    #[derive(Debug)]
    struct ClientCoordinationSelector {
        inner: Arc<dyn ConnectionPathSelector>,
        /// 0 = delegate to real QualityPathSelector; 1 = simulate local UDP degradation escape to TCP.
        mode: Arc<AtomicU8>,
    }

    impl ConnectionPathSelector for ClientCoordinationSelector {
        fn reevaluation_interval(&self) -> Option<Duration> {
            self.inner.reevaluation_interval()
        }

        fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
            if self.mode.load(Ordering::SeqCst) == 1 {
                let paths: Vec<_> = ctx.paths().collect();
                if let Some(tcp) = paths.iter().find(|p| {
                    matches!(
                        p.network_path(),
                        iroh::endpoint::transports::FourTuple::Custom { remote, .. }
                            if remote.id() == DATA_TRANSPORT_ID
                    )
                }) {
                    let mut selection = PathSelection::none();
                    selection.set(tcp);
                    return selection;
                }
            }
            self.inner.select(ctx)
        }
    }

    #[derive(Debug)]
    struct ServerObservingSelector {
        inner: Arc<dyn ConnectionPathSelector>,
        saw_remote_available: Arc<AtomicUsize>,
        saw_remote_backup: Arc<AtomicUsize>,
    }

    impl ConnectionPathSelector for ServerObservingSelector {
        fn reevaluation_interval(&self) -> Option<Duration> {
            self.inner.reevaluation_interval()
        }

        fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
            for p in ctx.paths() {
                match p.remote_status() {
                    Some((PathStatus::Available, _)) => {
                        self.saw_remote_available.fetch_add(1, Ordering::SeqCst);
                    }
                    Some((PathStatus::Backup, _)) => {
                        self.saw_remote_backup.fetch_add(1, Ordering::SeqCst);
                    }
                    None => {}
                }
            }
            self.inner.select(ctx)
        }
    }

    tokio::time::timeout(Duration::from_secs(15), async {
        let [left, right] = std::array::from_fn(|_| SecretKey::generate());
        let left_id = left.public();
        let right_id = right.public();

        let policy = PathSelectionPolicy {
            preference: PathPreference::Quality,
            reevaluation_interval_ms: 250,
        };
        let client_mode = Arc::new(AtomicU8::new(0));
        let client_selector = Arc::new(ClientCoordinationSelector {
            inner: policy.native_selector().unwrap(),
            mode: Arc::clone(&client_mode),
        });
        let server_saw_available = Arc::new(AtomicUsize::new(0));
        let server_saw_backup = Arc::new(AtomicUsize::new(0));
        let server_selector = Arc::new(ServerObservingSelector {
            inner: policy.native_selector().unwrap(),
            saw_remote_available: Arc::clone(&server_saw_available),
            saw_remote_backup: Arc::clone(&server_saw_backup),
        });

        let client_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            Arc::new(Traffic::default()),
        ));
        let server_tcp = Arc::new(TcpTransport::new(
            Ipv4Addr::LOCALHOST,
            Arc::new(Traffic::default()),
        ));

        let build = |identity: SecretKey,
                     tcp: Arc<TcpTransport>,
                     selector: Arc<dyn ConnectionPathSelector>| {
            Endpoint::builder(presets::Minimal)
                .secret_key(identity)
                .portmapper_config(PortmapperConfig::Disabled)
                .clear_relay_transports()
                .bind_addr("127.0.0.1:0")
                .unwrap()
                .add_custom_transport(tcp)
                .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
                .connection_path_selector(selector)
        };

        let (_client, client_members) = build(left, client_tcp, client_selector)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(right_id))
            .bind_with_member_fusion(SHARED, MemberUdpAndTcp(right_id), Duration::from_secs(5))
            .await
            .unwrap();
        let (server, server_members) = build(right, server_tcp, server_selector)
            .alpns(vec![DEDICATED.to_vec()])
            .restricted(DedicatedTcp(left_id))
            .bind_with_member_fusion(SHARED, MemberUdpAndTcp(left_id), Duration::from_secs(5))
            .await
            .unwrap();

        let mut target_addrs: Vec<TransportAddr> = server
            .bound_sockets()
            .into_iter()
            .map(TransportAddr::Ip)
            .collect();
        target_addrs.extend(server.custom_addrs().into_iter().map(TransportAddr::Custom));
        let target = EndpointAddr::new(right_id).with_addrs(target_addrs);

        let (outbound, accepted) = tokio::join!(client_members.connect(target), async {
            server.accept().await.unwrap().await
        });
        let outbound = outbound.unwrap();
        let _ = accepted.unwrap();
        let inbound = server_members.accept().await.unwrap().unwrap();

        let selected_is_udp = |conn: &iroh::endpoint::MemberConnection| {
            conn.paths()
                .iter()
                .any(|p| p.is_selected() && p.remote_addr().is_ip())
        };
        let selected_is_tcp = |conn: &iroh::endpoint::MemberConnection| {
            conn.paths().iter().any(|p| {
                p.is_selected()
                    && matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)
            })
        };
        let has_tcp = |conn: &iroh::endpoint::MemberConnection| {
            conn.paths().iter().any(|p| {
                matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)
            })
        };

        // Phase 1: open a live business stream so both UDP and direct TCP come online,
        // and verify Client + Server converge on the same native UDP primary path via real
        // QUIC PATH_STATUS_AVAILABLE delivery into Server's QualityPathSelector.
        let (biz_out, biz_in) = tokio::join!(outbound.open_bi(), inbound.accept_bi());
        let mut biz_out = biz_out.unwrap();
        let mut biz_in = biz_in.unwrap();
        tokio::join!(
            async {
                biz_out.streams().0.write_all(b"coord-1").await.unwrap();
            },
            async {
                let mut buf = [0u8; 7];
                biz_in.streams().1.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"coord-1");
            }
        );

        let p1_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < p1_deadline {
            if selected_is_udp(&outbound)
                && selected_is_udp(&inbound)
                && has_tcp(&outbound)
                && has_tcp(&inbound)
                && server_saw_available.load(Ordering::SeqCst) > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            selected_is_udp(&outbound) && selected_is_udp(&inbound),
            "Client and Server must converge on the same native UDP primary path"
        );
        assert!(
            has_tcp(&outbound) && has_tcp(&inbound),
            "both peers must have the standby direct TCP path ready"
        );
        assert!(
            server_saw_available.load(Ordering::SeqCst) > 0,
            "Server QualityPathSelector must observe real QUIC PATH_STATUS_AVAILABLE from Client"
        );

        // Phase 2: Client escapes UDP to direct TCP, emitting real QUIC PATH_STATUS_BACKUP(udp)
        // + PATH_STATUS_AVAILABLE(tcp). Server's production QualityPathSelector must observe
        // RemoteStatus(Backup) + RemoteStatus(Available) and converge onto direct TCP without
        // flapping back to UDP.
        client_mode.store(1, Ordering::SeqCst);
        let p2_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < p2_deadline {
            if selected_is_tcp(&outbound)
                && selected_is_tcp(&inbound)
                && server_saw_backup.load(Ordering::SeqCst) > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            selected_is_tcp(&outbound),
            "Client must switch primary path to direct TCP"
        );
        assert!(
            selected_is_tcp(&inbound),
            "Server QualityPathSelector must mirror direct TCP and back off vetoed UDP"
        );
        assert!(
            server_saw_backup.load(Ordering::SeqCst) > 0,
            "Server QualityPathSelector must observe real QUIC PATH_STATUS_BACKUP from Client"
        );

        // Confirm stability across another reevaluation tick (no split / no flap back to UDP)
        // and verify bidirectional business data continues uninterrupted on the same session.
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(
            selected_is_tcp(&outbound) && selected_is_tcp(&inbound),
            "both peers must stay converged on direct TCP after bidirectional veto"
        );
        tokio::join!(
            async {
                let (send, recv) = biz_out.streams();
                send.write_all(b"coord-2").await.unwrap();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(16).await.unwrap(), b"coord-ok");
            },
            async {
                let (send, recv) = biz_in.streams();
                let mut buf = [0u8; 7];
                recv.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"coord-2");
                assert!(recv.read_to_end(16).await.unwrap().is_empty());
                send.write_all(b"coord-ok").await.unwrap();
                send.finish().unwrap();
                send.stopped().await.unwrap();
            }
        );
        drop((biz_out, biz_in));

        tokio::join!(client_members.close(), server_members.close());
    })
    .await
    .expect("dual-peer member session primary coordination and bidirectional backup veto");
}

#[cfg(unix)]
#[path = "../support/cli.rs"]
mod test_cli;

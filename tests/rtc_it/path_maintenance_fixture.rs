//! Shared protected connections and default repair wire assertions.

use crate::common::local_custom_resource_config;
use iroh::{
    EndpointAddr, TransportAddr,
    endpoint::{Connection, ControlConnection, ControlMessageFormat},
};
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    manual_admission::{AdmissionStage, ManualExchange},
    native_network::NativeNetwork,
    resources::ResourceEndpoint,
};
use std::{
    net::{Ipv4Addr, UdpSocket},
    sync::Arc,
    time::Duration,
};
pub(super) const REPAIR_MESSAGE: ControlMessageFormat =
    ControlMessageFormat::EndTerminated { maximum: 4096 };
pub(super) const BUSINESS: &[u8] = b"miopunch/path-maintenance/1";

pub(super) fn reserve_loopback_udp(count: usize) -> Vec<UdpSocket> {
    (0..count)
        .map(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap())
        .collect()
}

pub(super) fn silent_udp_addrs(sockets: &[UdpSocket]) -> impl Iterator<Item = TransportAddr> + '_ {
    sockets
        .iter()
        .map(|socket| TransportAddr::Ip(socket.local_addr().unwrap()))
}

pub(super) struct Pair {
    pub(super) _dir: tempfile::TempDir,
    pub(super) admin: NativeNetwork,
    pub(super) joining: NativeNetwork,
    pub(super) client: ResourceEndpoint,
    pub(super) server: ResourceEndpoint,
}
impl Pair {
    pub(super) async fn new(udp: bool) -> Self {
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
            let mut config = local_custom_resource_config(vec![], true);
            config.tcp_listen = Some("127.0.0.1:0".parse().unwrap());
            config.udp_direct_disabled = !udp;
            node.save_resource_configuration(&config).unwrap();
            node.admission_gate()
                .register_protocol(BUSINESS, ProtocolScope::Member);
        }
        let server = admin
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        server
            .endpoint()
            .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec(), BUSINESS.to_vec()]);
        let client = joining
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (out, incoming) = connect_control(
            &client,
            &server,
            tcp_target(&server),
            ADMISSION_REQUEST_ALPN,
        )
        .await;
        let (request, served) = tokio::join!(
            joining.request_manual_admission(&out),
            admin.serve_manual_admission(&incoming)
        );
        assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
        assert_eq!(served.unwrap(), AdmissionStage::AwaitingApproval);
        let request = admin.manual_requests().await.unwrap().pop().unwrap();
        admin.approve_manual_admission(&request).await.unwrap();
        let receive = async {
            let ManualExchange::Materials(materials) =
                joining.request_manual_admission(&out).await.unwrap()
            else {
                panic!("approved materials")
            };
            joining.complete_manual_admission(materials).await.unwrap()
        };
        let (saved, served) = tokio::join!(receive, admin.serve_manual_admission(&incoming));
        assert_eq!(saved, AdmissionStage::Complete);
        assert_eq!(served.unwrap(), AdmissionStage::Complete);
        out.close(0u32.into(), b"admitted");
        incoming.close(0u32.into(), b"admitted");
        // Rebind the admitted nodes so the initial contact is not replaced by
        // a cached route from the admission fixture.
        client.close().await;
        server.close().await;
        let server = admin
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        server.endpoint().set_alpns(vec![BUSINESS.to_vec()]);
        let client = joining
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        Self {
            _dir: dir,
            admin,
            joining,
            client,
            server,
        }
    }
    pub(super) async fn business(&mut self) -> (Connection, Connection) {
        let target = tcp_target(&self.server);
        connect(&mut self.client, &self.server, target, BUSINESS).await
    }
}
pub(super) fn tcp_target(endpoint: &ResourceEndpoint) -> EndpointAddr {
    EndpointAddr::new(endpoint.endpoint().id()).with_addrs(
        endpoint
            .addr()
            .addrs
            .into_iter()
            .filter(|a| matches!(a, TransportAddr::Custom(_))),
    )
}
pub(super) async fn connect_control(
    client: &ResourceEndpoint,
    server: &ResourceEndpoint,
    target: EndpointAddr,
    alpn: &[u8],
) -> (Arc<ControlConnection>, Arc<ControlConnection>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (out, incoming) =
            tokio::join!(client.endpoint().connect_control(target, alpn), async {
                server
                    .endpoint()
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            });
        (Arc::new(out.unwrap()), Arc::new(incoming.unwrap()))
    })
    .await
    .expect("bounded actual Native control pair")
}
pub(super) async fn connect(
    client: &mut ResourceEndpoint,
    server: &ResourceEndpoint,
    target: EndpointAddr,
    alpn: &[u8],
) -> (Connection, Connection) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (out, incoming) = tokio::join!(client.connect(target, alpn), async {
            server.endpoint().accept().await.unwrap().await
        });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .expect("bounded authenticated connection")
}
pub(super) async fn default_repair_wire(
    while_parked: impl AsyncFnOnce(
        &NativeNetwork,
        &ResourceEndpoint,
        &Arc<ResourceEndpoint>,
        &Connection,
        &serde_json::Value,
        n0_future::time::Instant,
    ),
) {
    use miopunch_native_probe::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    let (client, server) = pair.business().await;
    let Pair {
        _dir,
        admin,
        joining,
        client: client_endpoint,
        server: server_endpoint,
    } = pair;
    let client_endpoint = Arc::new(client_endpoint);
    server_endpoint
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let target = tcp_target(&server_endpoint);
    let silent = reserve_loopback_udp(8);
    let mut full_contact = target.clone();
    full_contact.addrs.extend(silent_udp_addrs(&silent));
    assert!(full_contact.addrs.len() > 8);
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(3);
    let inspect = async {
        let control = server_endpoint
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        assert!(admin.admission_gate().allows_member_path_upgrade(&control));
        let exchange = control.accept_control_exchange().await.unwrap();
        let wire: serde_json::Value =
            serde_json::from_slice(&exchange.recv_message(REPAIR_MESSAGE).await.unwrap()).unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 4);
        assert_eq!(wire["batched"], true);
        assert!(wire["budget_ms"].as_u64().is_some());
        assert!(wire.get("binding").is_some() && wire.get("offer").is_some());
        assert!(wire.get("require_confirmation").is_none());
        while_parked(
            &joining,
            &server_endpoint,
            &client_endpoint,
            &client,
            &wire,
            deadline,
        )
        .await;
        exchange
            .send_message(
                REPAIR_MESSAGE,
                &serde_json::to_vec(&server_endpoint.addr()).unwrap(),
            )
            .await
            .unwrap();
        control.closed().await;
        let next = server_endpoint
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        admin
            .serve_connection_path_recovery(&server_endpoint, &next)
            .await
            .unwrap();
    };
    let (result, confirmed, ()) = tokio::time::timeout_at(deadline, async {
        tokio::join!(
            joining.recover_connection_path(&client_endpoint, &client, full_contact),
            joining.recover_connection_path_confirmed_until(
                &client_endpoint,
                &client,
                target.clone(),
                deadline
            ),
            inspect
        )
    })
    .await
    .unwrap();
    let result = result.unwrap();
    let confirmed = confirmed.unwrap();
    assert!(!result.peer_confirmed);
    assert_eq!(result.stable_id, client.stable_id());
    assert!(confirmed.peer_confirmed);
    assert_eq!(confirmed.stable_id, result.stable_id);
    assert_ne!(confirmed.control_stable_id, result.control_stable_id);
    assert!(
        client
            .paths()
            .iter()
            .any(|p| p.id().to_string() == confirmed.path_id && p.remote_addr() == &confirmed.path)
    );
    client.close(0u32.into(), b"test ended");
    server.close(0u32.into(), b"test ended");
    Arc::into_inner(client_endpoint).unwrap().close().await;
    server_endpoint.close().await;
    tokio::join!(admin.close(), joining.close());
}

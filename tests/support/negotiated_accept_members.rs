//! Real persisted SDK members and ordinary streams for negotiated-context checks.
use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{Builder, Connection, PortmapperConfig, presets},
};
use miopunch_native_probe::{
    admission_gate::ADMISSION_REQUEST_ALPN, manual_admission::ManualExchange,
    native_network::NativeNetwork,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

/// Bind exactly one owned IPv4 socket; the minimal preset also installs
/// wildcard sockets, whose advertised host addresses are not fixture routes.
pub fn loopback_builder() -> Builder {
    Endpoint::builder(presets::Minimal)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
}

pub fn loopback_addr(address: EndpointAddr) -> EndpointAddr {
    let socket = address
        .ip_addrs()
        .find(|socket| socket.ip() == Ipv4Addr::LOCALHOST)
        .copied()
        .expect("owned IPv4 loopback socket");
    EndpointAddr::new(address.id).with_ip_addr(socket)
}

pub async fn admitted_pair() -> (tempfile::TempDir, NativeNetwork, NativeNetwork) {
    let dir = tempfile::tempdir().unwrap();
    let a_path = dir.path().join("a");
    let b_path = dir.path().join("b");
    let mut a = NativeNetwork::create(&a_path).await.unwrap();
    let mut b = NativeNetwork::join(&b_path, a.manual_invitation().unwrap())
        .await
        .unwrap();
    for node in [&a, &b] {
        let mut config = crate::common::local_direct_resource_config();
        config.tcp_direct_disabled = true;
        node.save_resource_configuration(&config).unwrap();
    }
    let ae = a
        .bind_endpoint_with(loopback_builder().alpns(vec![ADMISSION_REQUEST_ALPN.to_vec()]))
        .await
        .unwrap();
    let be = b
        .bind_endpoint_with(loopback_builder().alpns(vec![ADMISSION_REQUEST_ALPN.to_vec()]))
        .await
        .unwrap();
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(5);
    let options = iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline);
    let (client, server) = tokio::join!(
        async {
            be.connect_control_with_opts(loopback_addr(ae.addr()), ADMISSION_REQUEST_ALPN, options)
                .await
                .unwrap()
                .await
        },
        async {
            ae.accept()
                .await
                .unwrap()
                .with_caller_deadline(deadline)
                .accept_control()
                .unwrap()
                .await
        }
    );
    let (client, server) = (
        std::sync::Arc::new(client.unwrap()),
        std::sync::Arc::new(server.unwrap()),
    );
    let (request, served) = tokio::join!(
        b.request_manual_admission(&client),
        a.serve_manual_admission(&server)
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = a.manual_requests().await.unwrap().pop().unwrap();
    a.approve_manual_admission(&request).await.unwrap();
    let receiver = async {
        let ManualExchange::Materials(material) =
            b.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approved materials")
        };
        b.complete_manual_admission(material).await.unwrap();
    };
    let (_, delivered) = tokio::join!(receiver, a.serve_manual_admission(&server));
    delivered.unwrap();
    client.close(0u32.into(), b"admission done");
    server.close(0u32.into(), b"admission done");
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
    let a = NativeNetwork::open(&a_path).await.unwrap();
    let b = NativeNetwork::open(&b_path).await.unwrap();
    (dir, a, b)
}

pub async fn streams(a: &Connection, b: &Connection) {
    let send = async {
        let (mut tx, mut rx) = a.open_bi().await.unwrap();
        tx.write_all(b"durable native member request")
            .await
            .unwrap();
        tx.finish().unwrap();
        assert_eq!(
            rx.read_to_end(1024).await.unwrap(),
            b"durable native member response"
        );
    };
    let receive = async {
        let (mut tx, mut rx) = b.accept_bi().await.unwrap();
        assert_eq!(
            rx.read_to_end(1024).await.unwrap(),
            b"durable native member request"
        );
        tx.write_all(b"durable native member response")
            .await
            .unwrap();
        tx.finish().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(send, receive);
    })
    .await
    .unwrap();
}

pub fn socket_release(sockets: &[SocketAddr]) -> Vec<bool> {
    sockets
        .iter()
        .map(|address| std::net::UdpSocket::bind(address).is_ok())
        .collect()
}

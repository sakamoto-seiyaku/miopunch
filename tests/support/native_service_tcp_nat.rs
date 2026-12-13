//! TCP-only first contact through the production client and two NAT gateways.

#[tokio::test]
#[ignore = "requires the isolated two-NAT lab"]
async fn restricted_contact_delivers_the_first_native_reply_through_tcp() {
    super::native_service_nat::restricted_contact_first_reply(true).await;
}

use super::*;
use miocube_native::forwarding::Exchange;

#[path = "tcp_binding_observer.rs"]
mod tcp_binding_observer;

#[tokio::test]
async fn default_tcp_delivers_restricted_first_reply_and_honors_disable() {
    restricted_first_reply_for_family(false).await;
}

#[tokio::test]
async fn default_ipv6_tcp_delivers_restricted_first_reply_and_honors_disable() {
    restricted_first_reply_for_family(true).await;
}

async fn restricted_first_reply_for_family(ipv6: bool) {
    use miocube_native::tcp_transport::TcpTransport;
    let relay = relay().await;
    let relay_url = relay.http_url().unwrap();
    let (observer, observer_task, mut observations) =
        tcp_binding_observer::tcp_binding_observer_on(
            if ipv6 {
                std::net::Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            },
            None,
            0,
        )
        .await;
    for disabled in [false, true] {
        let mut resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![relay_resource(&relay_url)],
        });
        resources.tcp_direct_disabled = true;
        let Pair {
            root,
            provider,
            consumer,
            ..
        } = Pair::admit_with_resources(resources.clone()).await;
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
        resources.defaults.resources.clear();
        resources.udp_direct_disabled = true;
        resources.member_data_relay_disabled = true;
        resources.tcp_direct_disabled = disabled;
        resources.maintenance.contact_timeout_ms = 6000;
        resources.defaults.resources.push(Resource {
            url: format!("stun+tcp://{observer}/"),
            uses: [ResourceUse::Observation].into(),
            limitation: "owned source-port observer".into(),
        });
        for name in ["provider", "consumer"] {
            let node = NativeNetwork::open(root.path().join(name)).await.unwrap();
            node.save_resource_configuration(&resources).unwrap();
            node.close().await;
        }
        let provider = NativeClient::open(root.path().join("provider"), Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let consumer = NativeClient::open(root.path().join("consumer"), Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let mut ports = Vec::new();
        for client in [&provider, &consumer] {
            let listener = client
                .tcp_listen_addrs()
                .into_iter()
                .find(|address| address.is_ipv6() == ipv6);
            assert_eq!(listener.is_none(), disabled);
            if let Some(listener) = listener {
                assert_eq!(listener.is_ipv6(), ipv6);
                assert_ne!(listener.port(), 0);
                ports.push(listener.port());
            }
        }
        let sink = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = sink.local_addr().unwrap();
        crate::common::grant_member_forward(
            &provider,
            Protocol::Tcp,
            target,
            consumer.status().await.node.node_id,
        )
        .await
        .unwrap();
        provider
            .enable_forwarding(Protocol::Tcp, vec![target])
            .await
            .unwrap();
        let hint = if disabled {
            if ipv6 {
                "[::1]:9".parse().unwrap()
            } else {
                "127.0.0.1:9".parse().unwrap()
            }
        } else {
            let listener = provider
                .tcp_listen_addrs()
                .into_iter()
                .find(|addr| addr.is_ipv6() == ipv6)
                .unwrap();
            let ip = if ipv6 {
                std::net::Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            };
            SocketAddr::new(ip, listener.port())
        };
        let contact = iroh::EndpointAddr::new(provider.address().id)
            .with_addrs([iroh::TransportAddr::Custom(TcpTransport::address(hint))]);
        let call = consumer.forward_exchange(
            contact,
            Exchange::Tcp { response_bytes: 11 },
            target,
            b"first request",
        );
        if disabled {
            assert!(
                timeout(Duration::from_secs(8), call)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(observations.try_recv().is_err());
            assert!(
                timeout(Duration::from_millis(50), sink.accept())
                    .await
                    .is_err()
            );
        } else {
            let serve = async {
                let (mut socket, _) = timeout(IO, sink.accept()).await.unwrap().unwrap();
                let mut request = [0; 13];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"first request");
                let mut seen = Vec::new();
                for _ in 0..2 {
                    let source = timeout(IO, observations.recv()).await.unwrap().unwrap();
                    seen.push(source.port());
                }
                seen.sort();
                ports.sort();
                assert_eq!(seen, ports, "STUN must use the actual listening ports");
                for client in [&provider, &consumer] {
                    let status = flow(client, Protocol::Tcp);
                    let route: iroh::TransportAddr =
                        serde_json::from_value(status["transport"]["initial_data_path"].clone())
                            .unwrap();
                    assert!(
                        matches!(route, iroh::TransportAddr::Custom(ref route) if route.id() == miocube_native::tcp_transport::DATA_TRANSPORT_ID)
                    );
                    println!("MIO203 TCP_ORIGINAL {}", status["transport"]);
                }
                socket.write_all(b"first reply").await.unwrap();
            };
            let (reply, ()) = tokio::join!(call, serve);
            assert_eq!(reply.unwrap(), b"first reply");
        }
        println!("MIO203 TCP_FIRST_REPLY ipv6={ipv6} disabled={disabled}");
        consumer.close().await.unwrap();
        provider.close().await.unwrap();
    }
    observer_task.abort();
}

pub(super) async fn simultaneous_first_reply(
    root: &std::path::Path,
    client: &NativeClient,
    role: &str,
) {
    use super::native_service_nat::{lab_member_id, wait_file};
    let is_visitor = std::env::var("MIO150_VISITOR").unwrap() == role;
    let peer = if role == "a" { "b" } else { "a" };
    let sink = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = sink.local_addr().unwrap();
    crate::common::grant_member_forward(
        client,
        Protocol::Tcp,
        target,
        lab_member_id(root, if is_visitor { "provider" } else { "consumer" }),
    )
    .await
    .unwrap();
    client
        .enable_forwarding(Protocol::Tcp, vec![target])
        .await
        .unwrap();
    wait_file(&root.join(format!("contact-{role}"))).await;
    let contact: iroh::EndpointAddr =
        serde_json::from_slice(&std::fs::read(root.join(format!("contact-{role}"))).unwrap())
            .unwrap();
    std::fs::write(
        root.join(format!("target-{role}")),
        serde_json::to_vec(&(&contact, target)).unwrap(),
    )
    .unwrap();
    wait_file(&root.join(format!("target-{peer}"))).await;
    let (contact, target): (iroh::EndpointAddr, SocketAddr) =
        serde_json::from_slice(&std::fs::read(root.join(format!("target-{peer}"))).unwrap())
            .unwrap();
    std::fs::write(root.join(format!("ready-{role}")), []).unwrap();
    wait_file(&root.join(format!("ready-{peer}"))).await;
    let serve = async {
        let (mut socket, _) = timeout(Duration::from_secs(12), sink.accept())
            .await
            .expect("simultaneous TCP contact must release both business streams")
            .unwrap();
        let mut request = [0; 13];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"first request");
        std::fs::write(root.join(format!("request-{role}")), []).unwrap();
        for side in ["a", "b"] {
            wait_file(&root.join(format!("examined-{side}"))).await;
        }
        socket.write_all(b"first reply").await.unwrap();
    };
    let inspect = async {
        for side in ["a", "b"] {
            wait_file(&root.join(format!("request-{side}"))).await;
        }
        let flows = client.forwarding_status();
        let flows = flows["flows"].as_array().unwrap();
        assert_eq!(flows.len(), 2, "{flows:?}");
        let transports: Vec<_> = flows.iter().map(|flow| flow["transport"].clone()).collect();
        assert_eq!(transports[0]["connection"], transports[1]["connection"]);
        for transport in &transports {
            let route: iroh::TransportAddr =
                serde_json::from_value(transport["initial_data_path"].clone()).unwrap();
            assert!(matches!(route, iroh::TransportAddr::Custom(ref custom)
                if custom.id() == miocube_native::tcp_transport::DATA_TRANSPORT_ID));
            assert!(
                transport["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|path| path["selected"] == true
                        && path["last_ack_age_ms"]
                            .as_u64()
                            .is_some_and(|age| age < 1000)
                        && path["rx_stream_frames"]
                            .as_u64()
                            .is_some_and(|frames| frames > 0)),
                "{transport}"
            );
        }
        println!(
            "MIO159 MUTUAL_ORIGINAL {}",
            serde_json::to_string(&transports).unwrap()
        );
        std::fs::write(root.join(format!("examined-{role}")), []).unwrap();
    };
    let (reply, _, _) = tokio::join!(
        client.forward_exchange(
            contact,
            Exchange::Tcp { response_bytes: 11 },
            target,
            b"first request",
        ),
        serve,
        inspect
    );
    assert_eq!(reply.unwrap(), b"first reply");
    std::fs::write(root.join(format!("done-{role}")), []).unwrap();
    wait_file(&root.join(format!("done-{peer}"))).await;
    std::fs::write(root.join("finished"), []).unwrap();
    wait_file(&root.join("counted")).await;
}

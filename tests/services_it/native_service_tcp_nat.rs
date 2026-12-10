//! TCP-only first contact through the production client and two NAT gateways.

#[tokio::test]
#[ignore = "requires the isolated two-NAT lab"]
async fn restricted_contact_delivers_the_first_native_reply_through_tcp() {
    super::native_service_nat::restricted_contact_first_reply(true).await;
}

use super::*;

#[path = "../support/tcp_binding_observer.rs"]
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
    use crate::member_signaling_fixture::{
        admit_forwarder, bind_outer, contact, join, ForwardingMember,
    };
    use iroh::{endpoint::MemberConnection, TransportAddr};
    use miopunch_native_probe::tcp_transport::{TcpTransport, DATA_TRANSPORT_ID};

    for disabled in [false, true] {
        let listen_ip = if ipv6 {
            std::net::Ipv6Addr::LOCALHOST.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        let (observer, observer_task, mut observations) =
            tcp_binding_observer::tcp_binding_observer_on(listen_ip, None, 0).await;
        let root = tempfile::tempdir().unwrap();
        let mut provider = NativeNetwork::create(root.path().join("provider"))
            .await
            .unwrap();
        provider
            .save_resource_configuration(&crate::common::local_custom_resource_config(vec![], true))
            .unwrap();
        let mut consumer = join(&mut provider, &root.path().join("consumer")).await;
        let hub = admit_forwarder(&mut provider, &mut consumer, &root.path().join("hub")).await;
        let mut forwarding = ForwardingMember::new(hub).await;
        let (out_carrier, in_carrier) =
            (forwarding.carrier(&consumer), forwarding.carrier(&provider));
        let out_outer = bind_outer(&consumer, &root.path().join("consumer")).await;
        let in_outer = bind_outer(&provider, &root.path().join("provider")).await;
        let mut config = crate::common::local_custom_resource_config(
            vec![Resource {
                url: format!("stun+tcp://{observer}/"),
                uses: [ResourceUse::Observation].into(),
                limitation: "owned source-port observer".into(),
            }],
            true,
        );
        config.udp_direct_disabled = true;
        config.member_data_relay_disabled = true;
        config.tcp_direct_disabled = disabled;
        config.maintenance.contact_timeout_ms = 6_000;
        for node in [&provider, &consumer] {
            node.save_resource_configuration(&config).unwrap();
        }
        let provider = provider
            .maintain_network_with_endpoint(
                Ipv4Addr::LOCALHOST,
                |builder| builder.add_custom_transport(in_carrier.clone()),
                |router| router,
            )
            .await
            .unwrap();
        let consumer = consumer
            .maintain_network_with_endpoint(
                Ipv4Addr::LOCALHOST,
                |builder| builder.add_custom_transport(out_carrier.clone()),
                |router| router,
            )
            .await
            .unwrap();
        forwarding.attach_endpoint(in_outer, &in_carrier).await;
        forwarding.attach_endpoint(out_outer, &out_carrier).await;
        let target = contact(&in_carrier, provider.endpoint().id());
        let initial = consumer.connect_member(target);
        if disabled {
            tokio::select! {
                result = initial => assert!(result.is_err()),
                business = provider.accept_member() => panic!("disabled TCP released business: {business:?}"),
            }
            assert!(observations.try_recv().is_err());
        } else {
            let (out, incoming) = timeout(Duration::from_secs(8), async {
                tokio::join!(initial, provider.accept_member())
            })
            .await
            .expect("TCP-only signaling must deliver the original member");
            let (out, incoming) = (out.unwrap(), incoming.unwrap().unwrap());
            let local = |member: &MemberConnection| {
                let TransportAddr::Custom(route) = member.initial_data_path() else {
                    panic!("first business must qualify direct TCP");
                };
                assert_eq!(route.id(), DATA_TRANSPORT_ID);
                let address = TcpTransport::socket_addr(route).unwrap();
                assert_eq!(address.is_ipv6(), ipv6);
                assert_ne!(address.port(), 0);
                address.port()
            };
            let mut ports = vec![local(&out), local(&incoming)];
            let first_reply = async {
                let mut stream = out.open_bi().await.unwrap();
                let (send, recv) = stream.streams();
                send.write_all(b"first request").await.unwrap();
                let mut reply = [0; 11];
                recv.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply, b"first reply");
            };
            tokio::join!(
                first_reply,
                super::native_service_nat::serve_local_first(&incoming)
            );
            let mut seen = Vec::new();
            for _ in 0..2 {
                let source = timeout(IO, observations.recv()).await.unwrap().unwrap();
                seen.push(source.port());
            }
            seen.sort();
            ports.sort();
            assert_eq!(seen, ports, "STUN must use the actual listening ports");
        }
        println!("MIO203 TCP_FIRST_REPLY ipv6={ipv6} disabled={disabled}");
        tokio::join!(consumer.close(), provider.close());
        forwarding.close().await;
        observer_task.abort();
    }
}

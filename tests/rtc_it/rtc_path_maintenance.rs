//! Contention between legacy recovery and active improvement on the original M.
#[path = "path_maintenance_fixture.rs"]
mod maintenance_fixture;

use crate::member_signaling_fixture::{ForwardingMember, admit_forwarder, bind_outer};
use iroh::{
    Endpoint, EndpointAddr, TransportAddr,
    endpoint::{ConnectOptions, Connection, RecvStream, SendStream},
};
use maintenance_fixture::{BUSINESS, Pair, REPAIR_MESSAGE, connect_control};
use miocube_core::{
    connection_coordinator::{
        ACTIVE_DEFERRED_CODE, ACTIVE_IMPROVEMENT_ALPN, AttemptRole, Platform, RtcRole,
        RuntimeCapabilities, UDP, active_hello, open_active_stream, read_active_hello,
        write_active_hello,
    },
    connection_recovery_core::{self as recovery, RepairRequest},
};
use miopunch_native_probe::{
    connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    native_network::NativeNetwork, resources::ResourceEndpoint,
};
use std::{net::Ipv4Addr, sync::Arc, task::Poll, time::Duration};

async fn install_signaling_control(pair: &mut Pair) -> ForwardingMember {
    let dir = pair._dir.path();
    let hub = admit_forwarder(&mut pair.admin, &mut pair.joining, &dir.join("forwarder")).await;
    let mut forwarding = ForwardingMember::new(hub).await;
    let builder = || {
        Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
    };
    let server_carrier = forwarding.carrier(&pair.admin);
    let client_carrier = forwarding.carrier(&pair.joining);
    let server = pair
        .admin
        .bind_configured_endpoint_with(builder().add_custom_transport(server_carrier.clone()))
        .await
        .unwrap();
    let client = pair
        .joining
        .bind_configured_endpoint_with(builder().add_custom_transport(client_carrier.clone()))
        .await
        .unwrap();
    server.endpoint().set_alpns(vec![BUSINESS.to_vec()]);
    let server_outer = bind_outer(&pair.admin, &dir.join("admin")).await;
    let client_outer = bind_outer(&pair.joining, &dir.join("joining")).await;
    forwarding
        .attach_endpoint(server_outer, &server_carrier)
        .await;
    forwarding
        .attach_endpoint(client_outer, &client_carrier)
        .await;
    std::mem::replace(&mut pair.server, server).close().await;
    std::mem::replace(&mut pair.client, client).close().await;
    forwarding
}

fn signaling_target(endpoint: &ResourceEndpoint) -> EndpointAddr {
    // Preserve TCP on the original business session. Separate restricted
    // controls must not compete with it for a second TCP circuit.
    let remote = endpoint
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|addr| addr.id() == TRANSPORT_ID)
        .expect("admitted signaling route");
    EndpointAddr::new(endpoint.endpoint().id()).with_addrs([TransportAddr::Custom(remote)])
}

struct BusinessStream {
    send: SendStream,
    recv: RecvStream,
    reply: SendStream,
    request: RecvStream,
}

impl BusinessStream {
    async fn open(original: &Connection, remote: &Connection) -> Self {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (mut send, mut recv) = original.open_bi().await.unwrap();
            send.write_all(b"open").await.unwrap();
            let (mut reply, mut request) = remote.accept_bi().await.unwrap();
            let mut opening = [0; 4];
            request.read_exact(&mut opening).await.unwrap();
            assert_eq!(&opening, b"open");
            reply.write_all(&opening).await.unwrap();
            recv.read_exact(&mut opening).await.unwrap();
            assert_eq!(&opening, b"open");
            Self {
                send,
                recv,
                reply,
                request,
            }
        })
        .await
        .expect("bounded original business stream setup")
    }

    async fn exchange(&mut self, message: &[u8]) {
        tokio::time::timeout(Duration::from_secs(2), async {
            self.send.write_all(message).await.unwrap();
            let mut received = vec![0; message.len()];
            self.request.read_exact(&mut received).await.unwrap();
            assert_eq!(received, message);
            self.reply.write_all(message).await.unwrap();
            self.recv.read_exact(&mut received).await.unwrap();
            assert_eq!(received, message);
        })
        .await
        .expect("bounded original business stream exchange");
    }
}

fn paths(connection: &Connection) -> Vec<(iroh::endpoint::PathId, bool)> {
    connection
        .paths()
        .iter()
        .map(|path| (path.id(), path.is_selected()))
        .collect()
}

async fn assert_active_control_deferred(
    node: &NativeNetwork,
    requester: &ResourceEndpoint,
    responder: &Arc<ResourceEndpoint>,
    original: &Connection,
    deadline: n0_future::time::Instant,
) {
    use iroh::protocol::ControlProtocolHandler;

    let handler = node.active_improvement_handler(responder.clone());
    let binding = recovery::binding(original).unwrap();
    let initiate = async {
        let options = ConnectOptions::new().with_caller_deadline(deadline);
        let control = requester
            .endpoint()
            .connect_control_with_opts(
                signaling_target(responder),
                ACTIVE_IMPROVEMENT_ALPN,
                options,
            )
            .await
            .unwrap()
            .await
            .unwrap();
        let exchange = open_active_stream(&control.control_handle()).await.unwrap();
        let hello = active_hello(
            RuntimeCapabilities {
                runtime: Platform::Native,
                supported: UDP,
                permitted: UDP,
                rtc_role: RtcRole::None,
            },
            AttemptRole::Initiator,
            binding,
        );
        write_active_hello(&exchange, hello).await.unwrap();
        assert!(read_active_hello(&exchange).await.is_err());
        control.closed().await
    };
    let accept = async {
        let control = responder
            .endpoint()
            .accept()
            .await
            .unwrap()
            .with_caller_deadline(deadline)
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        handler.accept(control).await.unwrap();
    };
    let (reason, ()) = tokio::time::timeout_at(deadline, async { tokio::join!(initiate, accept) })
        .await
        .expect("bounded active control deferral");
    assert!(
        matches!(reason, iroh::endpoint::ConnectionError::ApplicationClosed(close)
        if close.error_code == ACTIVE_DEFERRED_CODE.into())
    );
}

#[tokio::test]
async fn legacy_requester_defers_reverse_active_control_on_the_original_session() {
    let mut pair = Pair::new(true).await;
    let forwarding = install_signaling_control(&mut pair).await;
    let (client, server) = pair.business().await;
    let Pair {
        _dir,
        admin,
        joining,
        client: client_endpoint,
        server: server_endpoint,
    } = pair;
    let client_endpoint = Arc::new(client_endpoint);
    client_endpoint
        .endpoint()
        .set_alpns(vec![ACTIVE_IMPROVEMENT_ALPN.to_vec()]);
    server_endpoint
        .endpoint()
        .set_alpns(vec![CONNECTION_RECOVERY_ALPN.to_vec()]);
    let target = signaling_target(&server_endpoint);
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(8);
    let ids = (client.stable_id(), server.stable_id());
    async fn settled_paths(
        left: &Connection,
        right: &Connection,
    ) -> (
        Vec<(iroh::endpoint::PathId, bool)>,
        Vec<(iroh::endpoint::PathId, bool)>,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let lp = paths(left);
                let rp = paths(right);
                if lp.len() >= 2
                    && rp.len() >= 2
                    && lp.iter().any(|(_, selected)| *selected)
                    && rp.iter().any(|(_, selected)| *selected)
                {
                    return (lp, rp);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| (paths(left), paths(right)))
    }
    let before_paths = settled_paths(&client, &server).await;
    assert!(before_paths.0.iter().any(|(_, selected)| *selected));
    assert!(before_paths.1.iter().any(|(_, selected)| *selected));
    let mut stream = BusinessStream::open(&client, &server).await;
    stream.exchange(b"before").await;

    let inspect = async {
        // The requester acquired its per-M lease before dialing this control.
        // Keep the accepted control unserved until the competing work is checked.
        let first = server_endpoint
            .endpoint()
            .accept()
            .await
            .unwrap()
            .with_caller_deadline(deadline)
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        let confirmed = joining.recover_connection_path_confirmed_until(
            &client_endpoint,
            &client,
            target.clone(),
            deadline,
        );
        tokio::pin!(confirmed);
        assert!(matches!(
            futures_util::poll!(confirmed.as_mut()),
            Poll::Pending
        ));
        assert_active_control_deferred(
            &joining,
            &server_endpoint,
            &client_endpoint,
            &server,
            deadline,
        )
        .await;
        assert_eq!((paths(&client), paths(&server)), before_paths);
        stream.exchange(b"during").await;

        let serve = async {
            admin
                .serve_connection_path_recovery(&server_endpoint, &first)
                .await
                .unwrap();
            let second = server_endpoint
                .endpoint()
                .accept()
                .await
                .unwrap()
                .with_caller_deadline(deadline)
                .accept_control()
                .unwrap()
                .await
                .unwrap();
            admin
                .serve_connection_path_recovery(&server_endpoint, &second)
                .await
                .unwrap();
        };
        let ((), confirmed) = tokio::join!(serve, confirmed);
        confirmed.unwrap()
    };
    let (first, confirmed) = tokio::time::timeout_at(deadline, async {
        tokio::join!(
            joining.recover_connection_path_until(
                &client_endpoint,
                &client,
                target.clone(),
                deadline
            ),
            inspect
        )
    })
    .await
    .expect("bounded requester and waiting confirmed repair");
    let first = first.unwrap();
    assert!(!first.peer_confirmed);
    assert!(confirmed.peer_confirmed);
    assert_eq!(first.stable_id, client.stable_id());
    assert_eq!(confirmed.stable_id, first.stable_id);
    assert_ne!(confirmed.control_stable_id, first.control_stable_id);
    assert!(client.paths().iter().any(|path| {
        path.id().to_string() == confirmed.path_id && path.remote_addr() == &confirmed.path
    }));
    stream.exchange(b"after").await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    client.close(0u32.into(), b"legacy contention fixture ended");
    server.close(0u32.into(), b"legacy contention fixture ended");
    drop(stream);
    Arc::into_inner(client_endpoint).unwrap().close().await;
    server_endpoint.close().await;
    forwarding.close().await;
    tokio::join!(admin.close(), joining.close());
}

#[tokio::test]
async fn legacy_responder_defers_active_control_on_either_original_side() {
    let mut pair = Pair::new(true).await;
    let forwarding = install_signaling_control(&mut pair).await;
    let (client, server) = pair.business().await;
    let Pair {
        _dir,
        admin,
        joining,
        client: client_endpoint,
        server: server_endpoint,
    } = pair;
    let (client_endpoint, server_endpoint) = (Arc::new(client_endpoint), Arc::new(server_endpoint));
    for peer in [&client_endpoint, &server_endpoint] {
        peer.endpoint().set_alpns(vec![
            CONNECTION_RECOVERY_ALPN.to_vec(),
            ACTIVE_IMPROVEMENT_ALPN.to_vec(),
        ]);
    }
    for (requester, responder, original, remote) in [
        (&client_endpoint, &server_endpoint, &client, &server),
        (&server_endpoint, &client_endpoint, &server, &client),
    ] {
        let node = if remote.side().is_client() {
            &joining
        } else {
            &admin
        };
        let ids = (original.stable_id(), remote.stable_id());
        let before_paths = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let lp = paths(original);
                let rp = paths(remote);
                if lp.len() >= 2
                    && rp.len() >= 2
                    && lp.iter().any(|(_, selected)| *selected)
                    && rp.iter().any(|(_, selected)| *selected)
                {
                    return (lp, rp);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| (paths(original), paths(remote)));
        assert!(before_paths.0.iter().any(|(_, selected)| *selected));
        assert!(before_paths.1.iter().any(|(_, selected)| *selected));
        let mut stream = BusinessStream::open(original, remote).await;
        stream.exchange(b"before").await;
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(5);
        let (out, incoming) = connect_control(
            requester,
            responder,
            signaling_target(responder),
            CONNECTION_RECOVERY_ALPN,
        )
        .await;
        let contend = async {
            let exchange = out.open_control_exchange().await.unwrap();
            let request = RepairRequest {
                binding: recovery::binding(original).unwrap(),
                offer: EndpointAddr::new(requester.endpoint().id()),
                require_confirmation: false,
                traverse_tcp: false,
                batched: true,
                budget_ms: Some(4_000),
            };
            exchange
                .send_message(REPAIR_MESSAGE, &recovery::encode_message(&request).unwrap())
                .await
                .unwrap();
            // The batched response is emitted only after the responder has
            // acquired its lease; it then waits for the candidate exchange.
            let response: recovery::batches::Offer =
                serde_json::from_slice(&exchange.recv_message(REPAIR_MESSAGE).await.unwrap())
                    .unwrap();
            assert!(response.batched);
            assert_eq!(response.offer.id, responder.endpoint().id());
            assert_active_control_deferred(node, requester, responder, original, deadline).await;
            assert_eq!((paths(original), paths(remote)), before_paths);
            stream.exchange(b"during").await;
            out.close(0u32.into(), b"contending repair observed");
        };
        let ((), served) = tokio::time::timeout_at(deadline, async {
            tokio::join!(
                contend,
                node.serve_connection_path_recovery(responder, &incoming)
            )
        })
        .await
        .expect("bounded responder contention");
        assert!(served.is_err(), "the parked candidate exchange was closed");
        assert_eq!((paths(original), paths(remote)), before_paths);
        stream.exchange(b"after").await;
        assert_eq!((original.stable_id(), remote.stable_id()), ids);
    }
    client.close(0u32.into(), b"legacy contention fixture ended");
    server.close(0u32.into(), b"legacy contention fixture ended");
    Arc::into_inner(client_endpoint).unwrap().close().await;
    Arc::into_inner(server_endpoint).unwrap().close().await;
    forwarding.close().await;
    tokio::join!(admin.close(), joining.close());
}

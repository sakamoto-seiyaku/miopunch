//! Public node/Connection/stream behavior for same-session path maintenance.
#[path = "../support/delayed_relay.rs"]
mod delayed_relay;
use delayed_relay::delay_relay;

use iroh::{
    EndpointAddr, TransportAddr,
    endpoint::{Connection, ControlExchange},
};
use miocube_core::connection_recovery_core::{
    RepairConfirmation, RepairRequest,
    batches::{FORMAT, Offer},
};
use miocube_native::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    resources::ResourceEndpoint,
};
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
#[path = "../rtc_it/path_maintenance_fixture.rs"]
mod maintenance_fixture;
use maintenance_fixture::{
    BUSINESS, Pair, REPAIR_MESSAGE, connect, connect_control, default_repair_wire,
    reserve_loopback_udp, silent_udp_addrs, tcp_target,
};

#[tokio::test]
async fn repair_uses_the_ninth_candidate_on_the_original_stream() {
    use miocube_native::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    // Use the highest reserved port for the responder so the eight silent
    // loopback candidates sort before the only reachable candidate.
    let mut silent = reserve_loopback_udp(9);
    silent.sort_by_key(|socket| socket.local_addr().unwrap().port());
    let responder_socket = silent.pop().unwrap();
    let builder = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr(responder_socket.local_addr().unwrap())
        .unwrap();
    drop(responder_socket);
    let responder = pair
        .admin
        .bind_configured_endpoint_with(builder)
        .await
        .unwrap();
    responder.endpoint().set_alpns(vec![BUSINESS.to_vec()]);
    std::mem::replace(&mut pair.server, responder).close().await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, mut recv) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (mut reply, mut request) = server.accept_bi().await.unwrap();
    request.read_exact(&mut [0; 6]).await.unwrap();
    let good = TransportAddr::Ip(pair.server.endpoint().bound_sockets()[0]);
    let mut offer =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs(silent_udp_addrs(&silent));
    offer.addrs.insert(good.clone());
    assert_eq!(
        offer.addrs.iter().position(|address| address == &good),
        Some(8)
    );
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        let exchange = control.accept_control_exchange().await.unwrap();
        exchange.recv_message(REPAIR_MESSAGE).await.unwrap();
        exchange
            .send_message(REPAIR_MESSAGE, &serde_json::to_vec(&offer).unwrap())
            .await
            .unwrap();
        control.closed().await;
    };
    let (recovered, ()) = tokio::join!(
        pair.joining.recover_connection_path_until(
            &pair.client,
            &client,
            tcp_target(&pair.server),
            n0_future::time::Instant::now() + Duration::from_secs(2)
        ),
        serve
    );
    let recovered =
        recovered.expect("the ninth offered address must repair the existing member connection");
    assert_eq!(recovered.path, good);
    let path_id = client
        .paths()
        .iter()
        .find(|path| path.remote_addr() == &good)
        .unwrap()
        .id();
    let before_frames = [&client, &server].map(|original| {
        original
            .paths()
            .get(path_id)
            .unwrap()
            .stats()
            .frame_rx
            .stream
    });
    for original in [&client, &server] {
        for path in original.paths().iter().filter(|path| path.id() != path_id) {
            path.close().unwrap();
        }
    }
    send.write_all(b"after").await.unwrap();
    let mut bytes = [0; 5];
    request.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"after");
    reply.write_all(b"there").await.unwrap();
    recv.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"there");
    for (original, before) in [&client, &server].into_iter().zip(before_frames) {
        assert!(
            original
                .paths()
                .get(path_id)
                .unwrap()
                .stats()
                .frame_rx
                .stream
                > before,
            "both old stream directions must really use the ninth candidate after other paths retire"
        );
    }
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    pair.close().await;
}

#[tokio::test]
async fn member_signaling_repairs_from_a_delayed_second_batch() {
    delayed_second_batch(BatchTiming::Slow).await;
}

#[tokio::test]
async fn fast_contact_yields_to_slow_signaling_without_restarting_the_repair_clock() {
    delayed_second_batch(BatchTiming::FastThenSlow).await;
}

#[tokio::test]
async fn repair_validates_a_usable_first_batch_before_the_delayed_second_batch() {
    delayed_second_batch(BatchTiming::UsableFirst).await;
}

enum BatchTiming {
    Slow,
    FastThenSlow,
    UsableFirst,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum BatchFrame {
    Candidates(EndpointAddr),
    Ready(RepairConfirmation),
    Committed,
}

impl BatchFrame {
    async fn send(&self, exchange: &ControlExchange) {
        exchange
            .send_message(FORMAT, &serde_json::to_vec(self).unwrap())
            .await
            .unwrap();
    }

    async fn recv(exchange: &ControlExchange) -> Self {
        serde_json::from_slice(&exchange.recv_message(FORMAT).await.unwrap()).unwrap()
    }
}

async fn expect_batch_ready(exchange: &ControlExchange, expected: &TransportAddr) {
    loop {
        match BatchFrame::recv(exchange).await {
            BatchFrame::Candidates(_) => continue,
            BatchFrame::Ready(proof) => {
                assert!(proof.fresh_ack);
                assert_eq!(&proof.path, expected);
                return;
            }
            BatchFrame::Committed => panic!("peer committed before proving the path"),
        }
    }
}

async fn probe_batch_path(original: &Connection, remote: TransportAddr) -> RepairConfirmation {
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut paths = original.paths_stream();
        let path = paths
            .wait_any(|path| path.remote_addr() == &remote)
            .await
            .expect("original connection closed before path registration");
        let probe = path.start_return_path_probe().unwrap();
        while !probe.is_acknowledged().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        RepairConfirmation {
            path: remote,
            fresh_ack: true,
            probe_watermark: probe.watermark(),
        }
    })
    .await
    .expect("the advertised path must appear and acknowledge a fresh probe")
}

async fn commit_batches(exchange: &ControlExchange) {
    assert!(matches!(
        BatchFrame::recv(exchange).await,
        BatchFrame::Committed
    ));
    BatchFrame::Committed.send(exchange).await;
    tokio::try_join!(exchange.finish_send_confirmed(), exchange.recv_finished()).unwrap();
}

async fn delayed_second_batch(timing: BatchTiming) {
    let fast_first = matches!(timing, BatchTiming::FastThenSlow);
    let usable_first = matches!(timing, BatchTiming::UsableFirst);
    use miocube_native::{
        connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(true).await;
    let forwarding = pair
        .with_signaling(|builder| {
            // Keep IDs for the original TCP path, eight silent candidates,
            // the late UDP candidate and the spare required for path opening.
            builder.transport_config(
                iroh::endpoint::QuicTransportConfig::builder()
                    .max_concurrent_multipath_paths(12)
                    .build(),
            )
        })
        .await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, mut recv) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (mut reply, mut request) = server.accept_bi().await.unwrap();
    request.read_exact(&mut [0; 6]).await.unwrap();
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|route| route.id() == TRANSPORT_ID)
        .unwrap();
    let mut contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let good = TransportAddr::Ip(pair.server.endpoint().bound_sockets()[0]);
    if fast_first {
        // IP sorts before custom carriers in EndpointAddr. Leave the first
        // authenticated control unanswered and prove the member carrier gets
        // its own turn within the original caller deadline.
        contact.addrs.insert(good.clone());
    }
    let silent = reserve_loopback_udp(8);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(7);
    let serve = async {
        let accept = || async {
            pair.server
                .endpoint()
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap()
        };
        // Leave the first authenticated direct UDP request unanswered. Observe fallback
        // at the next request, independently of when QUIC reports the old close.
        let _parked = if fast_first {
            let first = accept().await;
            let header = first.accept_control_exchange().await.unwrap();
            let request: RepairRequest =
                serde_json::from_slice(&header.recv_message(REPAIR_MESSAGE).await.unwrap())
                    .unwrap();
            assert!(request.budget_ms.unwrap() <= 3000);
            Some((first, header))
        } else {
            None
        };
        let control = accept().await;
        control
            .paths_stream()
            .wait_any(|path| {
                matches!(path.remote_addr(), TransportAddr::Custom(route) if route.id() == TRANSPORT_ID)
            })
            .await
            .expect("repair request arrived over the admitted forwarding member");
        let slow_started = tokio::time::Instant::now();
        let header = control.accept_control_exchange().await.unwrap();
        let request: RepairRequest =
            serde_json::from_slice(&header.recv_message(REPAIR_MESSAGE).await.unwrap()).unwrap();
        assert!(request.batched && request.require_confirmation);
        let budget = request.budget_ms.unwrap();
        assert!(
            (2000..=3000).contains(&budget),
            "the independent signaling attempt shares the caller clock and has its own cap: {budget} ms"
        );
        header
            .send_message(
                REPAIR_MESSAGE,
                &serde_json::to_vec(&Offer {
                    offer: EndpointAddr::new(pair.server.endpoint().id()),
                    batched: true,
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let frames = control.accept_control_exchange().await.unwrap();
        let usable = EndpointAddr::new(pair.server.endpoint().id()).with_addrs([good.clone()]);
        let first = if usable_first {
            usable.clone()
        } else {
            EndpointAddr::new(usable.id).with_addrs(silent_udp_addrs(&silent))
        };
        BatchFrame::Candidates(first).send(&frames).await;
        if usable_first {
            tokio::time::timeout(Duration::from_secs(1), expect_batch_ready(&frames, &good))
                .await
                .expect("first usable batch validates before the second batch is sent");
        }
        tokio::time::sleep_until(slow_started + Duration::from_millis(1800)).await;
        assert!(client.close_reason().is_none() && server.close_reason().is_none());
        BatchFrame::Candidates(usable).send(&frames).await;
        if !usable_first {
            expect_batch_ready(&frames, &good).await;
        }
        let remote = TransportAddr::Ip(pair.client.endpoint().bound_sockets()[0]);
        BatchFrame::Ready(probe_batch_path(&server, remote).await)
            .send(&frames)
            .await;
        commit_batches(&frames).await;
    };
    let recover = async {
        pair.joining
            .recover_connection_path_confirmed_until(&pair.client, &client, contact, deadline)
            .await
            .expect("confirmed repair within the original seven-second window")
    };
    let (result, ()) = tokio::time::timeout_at(deadline, async { tokio::join!(recover, serve) })
        .await
        .expect("all contacts and batches share the original seven-second clock");
    assert!(started.elapsed() >= Duration::from_millis(if fast_first { 4800 } else { 1800 }));
    assert!(result.peer_confirmed);
    assert_eq!(result.path, good);
    assert_eq!(result.stable_id, ids.0);
    eprintln!(
        "MIO204_BATCH_RECOVERY fast_first={fast_first} elapsed_ms={} stable_ids={ids:?} path={good:?}",
        started.elapsed().as_millis()
    );
    chunk(&mut send, &mut request, b"after").await;
    chunk(&mut reply, &mut recv, b"there").await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn candidate_specific_refusal_does_not_block_another_permitted_original_path() {
    use miocube_native::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    let stricter = pair
        .joining
        .bind_configured_endpoint_with(
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .clear_relay_transports()
                .restricted_data_custom_transports(vec![]),
        )
        .await
        .unwrap();
    std::mem::replace(&mut pair.client, stricter).close().await;
    let good = TransportAddr::Ip(pair.server.endpoint().bound_sockets()[0]);
    let target = EndpointAddr::new(pair.server.endpoint().id()).with_addrs([good.clone()]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut recv) = server.accept_bi().await.unwrap();
    recv.read_exact(&mut [0; 6]).await.unwrap();
    assert!(
        pair.joining
            .admission_gate()
            .allows(&client, ProtocolScope::Member)
    );
    let refused = tcp_target(&pair.server).addrs.into_iter().next().unwrap();
    assert!(
        !pair
            .joining
            .resource_configuration()
            .unwrap()
            .tcp_direct_disabled
    );
    let refusal = pair
        .client
        .endpoint()
        .open_data_transport_path(&client, refused.clone())
        .await
        .unwrap_err();
    assert!(
        refusal.to_string().contains("forbidden"),
        "actual per-M refusal: {refusal}"
    );
    let offer =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([good.clone(), refused.clone()]);
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        assert!(
            pair.admin
                .admission_gate()
                .allows_member_path_upgrade(&control)
        );
        let exchange = control.accept_control_exchange().await.unwrap();
        let _: serde_json::Value =
            serde_json::from_slice(&exchange.recv_message(REPAIR_MESSAGE).await.unwrap()).unwrap();
        exchange
            .send_message(REPAIR_MESSAGE, &serde_json::to_vec(&offer).unwrap())
            .await
            .unwrap();
        control.closed().await;
    };
    let (recovered, _) = tokio::join!(
        pair.joining.recover_connection_path_until(
            &pair.client,
            &client,
            tcp_target(&pair.server),
            n0_future::time::Instant::now() + Duration::from_secs(2)
        ),
        serve
    );
    let recovered =
        recovered.expect("one refused candidate must not abort the permitted UDP probe");
    assert_eq!(recovered.path, good);
    assert_eq!(recovered.stable_id, ids.0);
    assert!(client.paths().iter().any(|p| p.is_ip()));
    assert!(client.paths().iter().all(|p| p.remote_addr() != &refused));
    send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    recv.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    client.close(0u32.into(), b"fixture ended");
    server.close(0u32.into(), b"fixture ended");
    pair.close().await;
}

#[tokio::test]
async fn old_literal_repair_request_is_accepted_on_protected_original_member() {
    use miocube_native::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    let sockets = reserve_loopback_udp(9);
    let addresses: Vec<_> = sockets
        .iter()
        .map(|socket| socket.local_addr().unwrap())
        .collect();
    let mut builder =
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal).clear_ip_transports();
    for (index, address) in addresses.iter().enumerate() {
        builder = builder
            .bind_addr_with_opts(
                *address,
                iroh::endpoint::BindOpts::default()
                    .set_is_default_route(index + 1 == addresses.len()),
            )
            .unwrap();
    }
    drop(sockets);
    let replacement = pair
        .admin
        .bind_configured_endpoint_with(builder)
        .await
        .unwrap();
    replacement.endpoint().set_alpns(vec![BUSINESS.to_vec()]);
    std::mem::replace(&mut pair.server, replacement)
        .close()
        .await;
    assert!(
        pair.server.addr().addrs.len() > 8,
        "legacy peer must face a current set larger than eight"
    );
    let (client, server) = pair.business().await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let (mut original_send, _) = client.open_bi().await.unwrap();
    original_send.write_all(b"before").await.unwrap();
    let (_, mut original_recv) = server.accept_bi().await.unwrap();
    original_recv.read_exact(&mut [0; 6]).await.unwrap();
    let mut binding = [0u8; 32];
    client
        .export_keying_material(
            &mut binding,
            b"miocube-existing-connection-path-recovery/1",
            &[],
        )
        .unwrap();
    // This literal has exactly the pre-extension wire fields. The protected
    // server must bind it to the actual original M, not merely decode JSON.
    let bytes =
        serde_json::to_vec(&serde_json::json!({"binding":binding,"offer":pair.client.addr()}))
            .unwrap();
    let (control, incoming) = tokio::join!(
        pair.client
            .endpoint()
            .connect_control(tcp_target(&pair.server), CONNECTION_RECOVERY_ALPN),
        async {
            pair.server
                .endpoint()
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap()
        }
    );
    let control = control.unwrap();
    let request = async {
        let exchange = control.open_control_exchange().await.unwrap();
        exchange.send_message(REPAIR_MESSAGE, &bytes).await.unwrap();
        let offer: EndpointAddr =
            serde_json::from_slice(&exchange.recv_message(REPAIR_MESSAGE).await.unwrap()).unwrap();
        assert_eq!(offer.id, pair.server.endpoint().id());
        assert!(
            offer.addrs.len() <= 8,
            "an old requester retains its historical bounded single offer"
        );
        assert!(
            offer
                .addrs
                .iter()
                .any(|address| matches!(address,TransportAddr::Ip(ip) if addresses.contains(ip)))
        );
        control.close(0u32.into(), b"legacy request completed");
    };
    let (_, served) = tokio::join!(
        request,
        pair.admin
            .serve_connection_path_recovery(&pair.server, &incoming)
    );
    served.unwrap();
    incoming.close(0u32.into(), b"test ended");
    original_send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    original_recv.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
    client.close(0u32.into(), b"test ended");
    server.close(0u32.into(), b"test ended");
    pair.close().await;
}

#[tokio::test]
async fn default_repair_api_preserves_optional_confirmation_on_actual_protected_wire() {
    default_repair_wire(async |_, _, _, _, _, _| {}).await;
}

#[tokio::test]
async fn protected_repair_confirms_each_ends_distinct_receiving_address_on_original_stream() {
    use miocube_native::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    let (client, server) = pair.business().await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let id = client.stable_id();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut recv) = server.accept_bi().await.unwrap();
    recv.read_exact(&mut [0; 6]).await.unwrap();
    let requester_receive = pair.client.addr();
    let responder_receive = pair.server.addr();
    assert!(
        requester_receive
            .addrs
            .iter()
            .all(|address| !responder_receive.addrs.contains(address))
    );
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        let result = pair
            .admin
            .serve_connection_path_recovery(&pair.server, &control)
            .await;
        control.close(0u32.into(), b"serving ended");
        result
    };
    let (result, served) = tokio::join!(
        pair.joining.recover_connection_path_confirmed_until(
            &pair.client,
            &client,
            tcp_target(&pair.server),
            n0_future::time::Instant::now() + Duration::from_secs(2)
        ),
        serve
    );
    assert!(
        result.is_ok(),
        "each endpoint validates its own remote receiving address, not the other endpoint's remote address: {result:?}"
    );
    let result = result.unwrap();
    assert_eq!(result.stable_id, id);
    assert!(result.peer_confirmed);
    served.expect("the responder must finish the protected repair exchange");
    send.write_all(b"after").await.unwrap();
    let mut bytes = [0; 5];
    recv.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"after");
    client.close(0u32.into(), b"test ended");
    server.close(0u32.into(), b"test ended");
    pair.close().await;
}

#[tokio::test]
async fn repair_caller_deadline_does_not_wait_for_the_default_or_close_original_stream() {
    use miocube_native::connection_recovery::{
        CONNECTION_RECOVERY_ALPN, ConnectionPathRecoveryError,
    };
    let mut pair = Pair::new(false).await;
    let (client, server) = pair.business().await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let (mut send, mut recv) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (mut reply, mut incoming) = server.accept_bi().await.unwrap();
    incoming.read_exact(&mut [0; 6]).await.unwrap();
    let original_id = client.stable_id();
    let start = std::time::Instant::now();
    // No receiver accepts this new protected repair contact. Its wait must
    // consume this caller's clock, independently of the already admitted M.
    let result = pair
        .joining
        .recover_connection_path_until(
            &pair.client,
            &client,
            tcp_target(&pair.server),
            n0_future::time::Instant::now() + Duration::from_millis(120),
        )
        .await;
    assert!(
        matches!(result, Err(ConnectionPathRecoveryError::Retryable { stable_id, .. }) if stable_id == original_id)
    );
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(client.close_reason().is_none());
    send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    incoming.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
    reply.write_all(b"same stream").await.unwrap();
    let mut response = [0; 11];
    recv.read_exact(&mut response).await.unwrap();
    assert_eq!(&response, b"same stream");
    client.close(0u32.into(), b"test finished");
    server.close(0u32.into(), b"test finished");
    pair.close().await;
}

impl Pair {
    async fn with_signaling(
        &mut self,
        configure: impl Fn(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
    ) -> crate::member_signaling_fixture::ForwardingMember {
        use crate::member_signaling_fixture::{ForwardingMember, admit_forwarder, bind_outer};

        let member = admit_forwarder(
            &mut self.admin,
            &mut self.joining,
            &self._dir.path().join("forwarder"),
        )
        .await;
        let mut forwarding = ForwardingMember::new(member).await;
        let server_transport = forwarding.carrier(&self.admin);
        let client_transport = forwarding.carrier(&self.joining);
        let builder = || {
            configure(
                iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr((Ipv4Addr::LOCALHOST, 0))
                    .unwrap(),
            )
        };
        let server = self
            .admin
            .bind_configured_endpoint_with(builder().add_custom_transport(server_transport.clone()))
            .await
            .unwrap();
        let client = self
            .joining
            .bind_configured_endpoint_with(builder().add_custom_transport(client_transport.clone()))
            .await
            .unwrap();
        server
            .endpoint()
            .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec(), BUSINESS.to_vec()]);
        let server_outer = bind_outer(&self.admin, &self._dir.path().join("admin")).await;
        let client_outer = bind_outer(&self.joining, &self._dir.path().join("joining")).await;
        forwarding
            .attach_endpoint(server_outer, &server_transport)
            .await;
        forwarding
            .attach_endpoint(client_outer, &client_transport)
            .await;
        std::mem::replace(&mut self.server, server).close().await;
        std::mem::replace(&mut self.client, client).close().await;
        forwarding
    }

    async fn reconfigure(&mut self, resources: Vec<miocube_native::resources::Resource>) {
        self.reconfigure_with(resources, |builder| builder).await;
    }

    async fn reconfigure_with(
        &mut self,
        resources: Vec<miocube_native::resources::Resource>,
        configure: impl Fn(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
    ) {
        for node in [&self.admin, &self.joining] {
            let mut config = node.resource_configuration().unwrap();
            config.replacement = Some(resources.clone());
            node.save_resource_configuration(&config).unwrap();
        }
        // Only the configured endpoints restart; durable admission is retained.
        let builder = || {
            configure(
                iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr((Ipv4Addr::LOCALHOST, 0))
                    .unwrap(),
            )
        };
        let new_server = self
            .admin
            .bind_configured_endpoint_with(builder())
            .await
            .unwrap();
        new_server
            .endpoint()
            .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec(), BUSINESS.to_vec()]);
        let new_client = self
            .joining
            .bind_configured_endpoint_with(builder())
            .await
            .unwrap();
        std::mem::replace(&mut self.client, new_client)
            .close()
            .await;
        std::mem::replace(&mut self.server, new_server)
            .close()
            .await;
    }
    async fn close(self) {
        self.client.close().await;
        self.server.close().await;
        self.joining.close().await;
        self.admin.close().await;
    }
}
async fn wait_paths(connection: &Connection, condition: impl Fn(&Connection) -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition(connection) {
            assert!(
                connection.close_reason().is_none(),
                "original connection terminated"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "qualified path condition: {error:?}; paths={:?}",
            connection
                .paths()
                .iter()
                .map(|p| (p.id(), p.remote_addr().clone(), p.rtt(), p.is_selected()))
                .collect::<Vec<_>>()
        )
    });
}
async fn chunk(
    send: &mut iroh::endpoint::SendStream,
    receive: &mut iroh::endpoint::RecvStream,
    bytes: &[u8],
) {
    send.write_all(bytes).await.unwrap();
    let mut actual = vec![0; bytes.len()];
    tokio::time::timeout(Duration::from_secs(5), receive.read_exact(&mut actual))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual, bytes);
}

#[test]
fn native_and_browser_selectors_resolve_only_their_observed_carrier() {
    use iroh::endpoint::transports::PathSelectionContext;
    use miocube_core::{
        path_selection::{PathPreference, PathSelectionPolicy},
        rtc_transport::TRANSPORT_ID as RTC,
        transport_ids::{MEMBER_DATA_TRANSPORT_ID, tcp_address},
    };

    let policy = PathSelectionPolicy {
        preference: PathPreference::PreferDirect,
        ..Default::default()
    };
    let native = policy.selector_with_native_rtc(false).unwrap();
    let browser = policy
        .browser_selector([RTC], [MEMBER_DATA_TRANSPORT_ID])
        .unwrap();
    let custom = |id| TransportAddr::Custom(iroh_base::CustomAddr::from_parts(id, &[1]));
    let observations = [
        (TransportAddr::Ip("192.168.1.5:9".parse().unwrap()), None),
        (
            custom(MEMBER_DATA_TRANSPORT_ID),
            Some(Duration::from_millis(1)),
        ),
        (
            TransportAddr::Custom(tcp_address("8.8.8.8:9".parse().unwrap())),
            Some(Duration::from_millis(40)),
        ),
        (custom(RTC), Some(Duration::from_millis(20))),
    ];
    for (selector, expected) in [(native, 2), (browser, 3)] {
        let select = |current| {
            PathSelectionContext::test_observed_selection(
                selector.as_ref(),
                Some(current),
                &observations,
            )
        };
        assert_eq!(select(1), Some(expected));
        assert_eq!(select(expected), None);
    }
}

#[tokio::test]
async fn first_same_stream_survives_validated_tcp_to_udp_switch() {
    let mut pair = Pair::new(true).await;
    // Keep automatic traversal enabled, but advertise only the loopback
    // binding so a host IPv6 interface cannot win this two-carrier test.
    pair.reconfigure(vec![]).await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    wait_paths(&client, |c| {
        c.paths().iter().any(|path| {
            path.is_selected() && matches!(path.remote_addr(), TransportAddr::Custom(_))
        })
    })
    .await;
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(&0u32.to_be_bytes()).await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 4];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(u32::from_be_bytes(before), 0);
    let [udp] = pair.server.endpoint().bound_sockets()[..] else {
        panic!("expected a single UDP loopback binding");
    };
    assert_eq!(udp.ip(), Ipv4Addr::LOCALHOST);
    pair.client
        .endpoint()
        .open_data_path(&client, udp)
        .await
        .unwrap();
    // Require a new ACK on the exact UDP path before removing TCP.
    let udp_id = tokio::time::timeout(Duration::from_secs(5), async {
        let mut paths = client.paths_stream();
        let path = paths
            .wait_any(|p| p.remote_addr() == &TransportAddr::Ip(udp))
            .await
            .expect("original connection closed before UDP validation");
        let probe = path.start_return_path_probe().unwrap();
        while !probe.is_acknowledged().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(path.stats().acknowledgment.is_some());
        path.id()
    })
    .await
    .expect("UDP path must validate and return a fresh ACK before TCP closes");
    chunk(&mut send, &mut receive, &1u32.to_be_bytes()).await;
    assert!(
        client
            .paths()
            .iter()
            .any(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)))
    );
    for path in client
        .paths()
        .iter()
        .filter(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)))
    {
        path.close().unwrap();
    }
    wait_paths(&client, |c| {
        c.paths()
            .get(udp_id)
            .is_some_and(|p| p.remote_addr() == &TransportAddr::Ip(udp) && p.is_selected())
    })
    .await;
    let received = || server.paths().get(udp_id).unwrap().stats().frame_rx.stream;
    let frames = received();
    for sequence in 2u32..10 {
        chunk(&mut send, &mut receive, &sequence.to_be_bytes()).await;
    }
    assert!(
        received() > frames,
        "original stream must reach the UDP path"
    );
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_FIRST stable_ids={ids:?} same_stream=true content_complete=true paths={:?}",
        client.paths()
    );
    pair.close().await;
}

#[tokio::test]
async fn priority_closed_connection_fails_old_stream_and_reports_new_identity() {
    let mut pair = Pair::new(false).await;
    let (client, server) = pair.business().await;
    let old = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"old stream").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 10];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"old stream");
    client.close(0u32.into(), b"original connection terminated");
    let reason = client.closed().await;
    tokio::time::timeout(Duration::from_secs(3), server.closed())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "peer close timed out: local={} remote={} filters={:?}/{:?} paths={:?}/{:?}",
                client.stats().frame_tx.connection_close,
                server.stats().frame_rx.connection_close,
                client.path_filter_stats(),
                server.path_filter_stats(),
                client.paths(),
                server.paths()
            )
        });
    assert!(send.write_all(b"must fail").await.is_err());
    let mut after = [0; 1];
    assert!(!matches!(receive.read_exact(&mut after).await, Ok(())));
    let (replacement, replacement_server) = pair.business().await;
    let new = (replacement.stable_id(), replacement_server.stable_id());
    assert_ne!(new.0, old.0);
    assert_ne!(new.1, old.1);
    assert!(client.close_reason().is_some());
    let (mut send, _) = replacement.open_bi().await.unwrap();
    send.write_all(b"new connection").await.unwrap();
    let (_, mut receive) = replacement_server.accept_bi().await.unwrap();
    let mut content = [0; 14];
    receive.read_exact(&mut content).await.unwrap();
    assert_eq!(&content, b"new connection");
    eprintln!("MIO47_PRIORITY old={old:?} new={new:?} old_stream_failed=true close={reason:?}");
    pair.close().await;
}

// Controlled byte carrier: route prefaces contain the proxy address; inner
// QUIC/TLS packets are unchanged. Delay/loss are real socket fault injection.
struct TcpProxy {
    address: std::net::SocketAddr,
    upstream_peers: Arc<std::sync::Mutex<Vec<TransportAddr>>>,
    frames: Arc<TcpFrameControl>,
    stop: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}
struct TcpFrameControl {
    delay_ms: std::sync::atomic::AtomicU64,
    blackhole: std::sync::atomic::AtomicBool,
    loss: std::sync::atomic::AtomicBool,
    dropped: std::sync::atomic::AtomicU64,
}
const PATH_LOSS_SEED: u64 = 132;

impl TcpProxy {
    async fn new(upstream: std::net::SocketAddr, delay_ms: u64) -> Self {
        use miocube_native::tcp_transport::TcpTransport;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_peers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let peers = upstream_peers.clone();
        let frames = Arc::new(TcpFrameControl {
            delay_ms: delay_ms.into(),
            blackhole: false.into(),
            loss: false.into(),
            dropped: 0.into(),
        });
        let frame_control = frames.clone();
        let stop = tokio_util::sync::CancellationToken::new();
        let cancel = stop.clone();
        let task = tokio::spawn(async move {
            let mut circuits = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let (mut downstream, _) = accepted.unwrap();
                        let frame_control = frame_control.clone();
                        let peers = peers.clone();
                        circuits.spawn(async move {
                            let mut upstream = tokio::net::TcpStream::connect(upstream).await?;
                            peers.lock().unwrap().push(TransportAddr::Custom(
                                TcpTransport::address(upstream.local_addr()?),
                            ));
                            downstream.set_nodelay(true)?;
                            upstream.set_nodelay(true)?;
                            let mut preface = [0; 6];
                            downstream.read_exact(&mut preface).await?;
                            let route = TcpTransport::address(address);
                            upstream.write_all(route.data()).await?;
                            upstream.read_exact(&mut preface).await?;
                            downstream.write_all(route.data()).await?;
                            let (dr, dw) = downstream.into_split(); let (ur, uw) = upstream.into_split();
                            let _ = tokio::join!(
                                forward_frames(dr, uw, &frame_control, PATH_LOSS_SEED),
                                forward_frames(ur, dw, &frame_control, PATH_LOSS_SEED + 1),
                            );
                            Ok::<(), std::io::Error>(())
                        });
                    }
                    Some(result) = circuits.join_next(), if !circuits.is_empty() => {
                        if let Err(error) = result.unwrap() {
                            // The endpoint may retire a dial during the route
                            // preface, including when the fixture closes it.
                            assert!(matches!(error.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe), "proxy preface: {error}");
                        }
                    }
                }
            }
            circuits.shutdown().await;
        });
        Self {
            address,
            upstream_peers,
            frames,
            stop,
            task,
        }
    }
    fn custom(&self) -> iroh_base::CustomAddr {
        miocube_native::tcp_transport::TcpTransport::address(self.address)
    }
    fn delay(&self, ms: u64) {
        self.frames
            .delay_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }
    fn blackhole(&self, enabled: bool) {
        self.frames
            .blackhole
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
    fn loss(&self, enabled: bool) {
        self.frames
            .loss
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
    async fn close(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}
async fn forward_frames(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    frames: &TcpFrameControl,
    seed: u64,
) -> std::io::Result<()> {
    use rand::{RngExt, SeedableRng};
    use std::sync::atomic::Ordering::Relaxed;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut random = rand::rngs::StdRng::seed_from_u64(seed);
    loop {
        let len = read.read_u16().await?;
        assert!((1..=2048).contains(&len));
        let mut bytes = vec![0; len as usize];
        read.read_exact(&mut bytes).await?;
        if frames.blackhole.load(Relaxed)
            || (frames.loss.load(Relaxed) && random.random_ratio(1, 10))
        {
            frames.dropped.fetch_add(1, Relaxed);
            continue;
        }
        tokio::time::sleep(Duration::from_millis(frames.delay_ms.load(Relaxed))).await;
        if frames.blackhole.load(Relaxed) {
            frames.dropped.fetch_add(1, Relaxed);
            continue;
        }
        write.write_u16(len).await?;
        write.write_all(&bytes).await?;
    }
}

#[tokio::test]
async fn living_paths_are_reevaluated_when_real_latency_changes() {
    let mut pair = Pair::new(false).await;
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap();
    let first = TcpProxy::new(upstream, 2).await;
    let second = TcpProxy::new(upstream, 30).await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(first.custom())]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let ids = (client.stable_id(), server.stable_id());
    eprintln!(
        "MIO47_FIXTURE first={} second={} initial={:?}",
        first.address,
        second.address,
        client.paths()
    );
    pair.client
        .endpoint()
        .open_data_transport_path(&client, TransportAddr::Custom(second.custom()))
        .await
        .unwrap();
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(second.custom()))
    })
    .await;
    eprintln!("MIO47_FIXTURE both_established={:?}", client.paths());
    let path_ids = client
        .paths()
        .iter()
        .map(|p| p.id())
        .collect::<std::collections::BTreeSet<_>>();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 6];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before");
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(first.custom()) && p.is_selected())
    })
    .await;
    first.delay(80);
    second.delay(0);
    for _ in 0..12 {
        chunk(&mut send, &mut receive, b"same stream real latency change").await;
    }
    eprintln!(
        "MIO47_QUALITY before_wait paths={:?}",
        client
            .paths()
            .iter()
            .map(|p| (p.id(), p.remote_addr().clone(), p.rtt(), p.is_selected()))
            .collect::<Vec<_>>()
    );
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(second.custom()) && p.is_selected())
    })
    .await;
    assert_eq!(
        client
            .paths()
            .iter()
            .map(|p| p.id())
            .collect::<std::collections::BTreeSet<_>>(),
        path_ids,
        "quality reevaluation must not depend on opening/replacing paths"
    );
    chunk(&mut send, &mut receive, b"after quality switch").await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_QUALITY stable_ids={ids:?} same_stream=true same_paths=true selected={:?}",
        client
            .paths()
            .iter()
            .filter(|p| p.is_selected())
            .map(|p| p.remote_addr().clone())
            .collect::<Vec<_>>()
    );
    pair.close().await;
    first.close().await;
    second.close().await;
}

#[tokio::test]
async fn restricted_control_paths_do_not_displace_business_quality_selection() {
    use miocube_native::member_transport::TRANSPORT_ID;
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(route.clone())]);
    let (control, control_server) = tokio::time::timeout(Duration::from_secs(10), async {
        let (client, server) = tokio::join!(
            pair.client
                .endpoint()
                .connect_control(target, ADMISSION_REQUEST_ALPN),
            async {
                pair.server
                    .endpoint()
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            }
        );
        (client.unwrap(), server.unwrap())
    })
    .await
    .unwrap();
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap();
    let first = TcpProxy::new(upstream, 2).await;
    let second = TcpProxy::new(upstream, 30).await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(first.custom())]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    pair.client
        .endpoint()
        .open_data_transport_path(&client, TransportAddr::Custom(second.custom()))
        .await
        .unwrap();
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(second.custom()))
    })
    .await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 6];
    receive.read_exact(&mut before).await.unwrap();
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(first.custom()) && p.is_selected())
    })
    .await;
    first.delay(100);
    second.delay(0);
    for _ in 0..12 {
        chunk(
            &mut send,
            &mut receive,
            b"business beside live protected control",
        )
        .await;
    }
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| p.remote_addr() == &TransportAddr::Custom(second.custom()) && p.is_selected())
    })
    .await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    assert!(control.close_reason().is_none());
    assert!(control_server.close_reason().is_none());
    assert!(
        client.paths().iter().all(
            |p| !matches!(p.remote_addr(), TransportAddr::Custom(a) if a.id() == TRANSPORT_ID)
        )
    );
    assert!(
        pair.client
            .endpoint()
            .open_data_transport_path(&client, TransportAddr::Custom(route))
            .await
            .is_err()
    );
    chunk(
        &mut send,
        &mut receive,
        b"signaling remains forbidden for business",
    )
    .await;
    eprintln!(
        "MIO47_ISOLATION same_stream=true stable_ids={ids:?} control_alive=true signaling_business_paths=0"
    );
    pair.close().await;
    forwarding.close().await;
    first.close().await;
    second.close().await;
}

async fn native_relay() -> iroh_relay::server::Server {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    iroh_relay::server::Server::spawn(config).await.unwrap()
}
fn relay_resource(url: &iroh::RelayUrl) -> miocube_native::resources::Resource {
    miocube_native::resources::Resource {
        url: url.to_string(),
        uses: std::collections::BTreeSet::from([miocube_native::resources::ResourceUse::DataRelay]),
        limitation: "owned native relay; real endpoint TLS, no public availability claim".into(),
    }
}
async fn open_carrier(endpoint: &ResourceEndpoint, connection: &Connection, remote: TransportAddr) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match endpoint
                .endpoint()
                .open_data_transport_path(connection, remote.clone())
                .await
            {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                result => {
                    result.unwrap();
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    wait_paths(connection, |c| {
        c.paths().iter().any(|p| p.remote_addr() == &remote)
    })
    .await;
}

#[tokio::test]
async fn tcp_blackhole_recovers_original_stream_under_continuous_writes() {
    direct_blackhole_with_relay(LOW_RELAY_DELAY, true, true, false).await;
}

#[tokio::test]
async fn tcp_blackhole_recovers_original_stream_after_one_write() {
    direct_blackhole_with_relay(LOW_RELAY_DELAY, false, false, false).await;
}

#[tokio::test]
async fn tcp_blackhole_recovers_original_stream_with_high_rtt_relay() {
    direct_blackhole_with_relay(HIGH_RELAY_DELAY, true, false, false).await;
    direct_blackhole_with_relay(HIGH_RELAY_DELAY, false, false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "uses iptables inside the UDP NAT lab's disposable network namespace"]
async fn udp_blackhole_recovers_original_stream_in_netns() {
    direct_blackhole_with_relay(LOW_RELAY_DELAY, true, false, true).await;
}

const SEND_INTERVAL: Duration = Duration::from_millis(25);
const REEVALUATION: Duration = Duration::from_secs(1);
const SCHEDULING_TOLERANCE: Duration = Duration::from_millis(150);
const LOW_RELAY_DELAY: Duration = Duration::from_millis(25);
const HIGH_RELAY_DELAY: Duration = Duration::from_millis(350);
// One selection cycle, about 3 s for recovery/backup confirmation, up to 1.8 s
// relay application RTT, plus send cadence and scheduling. This same deadline
// is used for both fault and relay-only control tests at both RTTs.
const BUSINESS_LIMIT: Duration = Duration::from_secs(6);

#[tokio::test]
async fn tcp_blackhole_healthy_relay_controls_use_same_business_deadline() {
    for (delay, min_rtt) in [
        (LOW_RELAY_DELAY, Duration::ZERO),
        (HIGH_RELAY_DELAY, Duration::from_secs(1)),
    ] {
        let service = native_relay().await;
        let (url, stop) = delay_relay(service.http_addr().unwrap(), delay).await;
        let mut pair = Pair::new(false).await;
        pair.reconfigure(vec![relay_resource(&url)]).await;
        let target =
            EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Relay(url)]);
        let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
        let (mut send, mut answer) = client.open_bi().await.unwrap();
        let started = std::time::Instant::now();
        tokio::time::timeout(BUSINESS_LIMIT, async {
            let ((), ()) = tokio::join!(
                async {
                    send.write_all(b"healthy relay").await.unwrap();
                    let mut data = [0; 13];
                    answer.read_exact(&mut data).await.unwrap();
                    assert_eq!(&data, b"healthy relay");
                },
                async {
                    let (mut reply, mut request) = server.accept_bi().await.unwrap();
                    let mut data = [0; 13];
                    request.read_exact(&mut data).await.unwrap();
                    assert_eq!(&data, b"healthy relay");
                    reply.write_all(&data).await.unwrap();
                }
            );
        })
        .await
        .expect("relay-only comparator shares the fault test business deadline");
        let rtt = started.elapsed();
        assert!(
            rtt >= min_rtt,
            "configured high RTT must reach the business stream: {rtt:?}"
        );
        for conn in [&client, &server] {
            assert!(conn.paths().iter().all(|path| path.is_relay()));
        }
        eprintln!(
            "MIO132 healthy_relay relay_leg_delay={delay:?} app_rtt={rtt:?} deadline={BUSINESS_LIMIT:?}"
        );
        pair.close().await;
        stop.cancel();
        service.shutdown().await.unwrap();
    }
}

async fn direct_blackhole_with_relay(
    relay_delay: Duration,
    continuous: bool,
    seeded_loss: bool,
    udp: bool,
) {
    use std::time::Instant;
    let service = native_relay().await;
    let (relay, delay_stop) = delay_relay(service.http_addr().unwrap(), relay_delay).await;
    let mut pair = Pair::new(udp).await;
    pair.reconfigure(vec![relay_resource(&relay)]).await;
    let (direct, tcp) = if udp {
        (
            TransportAddr::Ip(pair.server.endpoint().bound_sockets()[0]),
            None,
        )
    } else {
        let TransportAddr::Custom(address) =
            tcp_target(&pair.server).addrs.into_iter().next().unwrap()
        else {
            unreachable!();
        };
        let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(&address).unwrap();
        let tcp = TcpProxy::new(upstream, 1).await;
        (TransportAddr::Custom(tcp.custom()), Some(tcp))
    };
    let target = EndpointAddr::new(pair.server.endpoint().id()).with_addrs([direct]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let ids = (client.stable_id(), server.stable_id());
    assert!(
        pair.joining
            .admission_gate()
            .allows(&client, ProtocolScope::Member)
    );
    let (mut send, mut answers) = client.open_bi().await.unwrap();
    send.write_all(&0u64.to_be_bytes()).await.unwrap();
    let (mut echo, mut requests) = server.accept_bi().await.unwrap();
    let echo_task = tokio::spawn(async move {
        let mut expected = 0u64;
        let mut bytes = [0; 8];
        while requests.read_exact(&mut bytes).await.is_ok() {
            assert_eq!(u64::from_be_bytes(bytes), expected);
            if expected == 1 {
                eprintln!("MIO132 first_original_request at={:?}", Instant::now());
            }
            echo.write_all(&bytes).await.unwrap();
            expected += 1;
        }
    });
    answers.read_exact(&mut [0; 8]).await.unwrap();
    open_carrier(&pair.client, &client, TransportAddr::Relay(relay)).await;
    for connection in [&client, &server] {
        wait_paths(connection, |connection| {
            let paths = connection.paths();
            paths
                .iter()
                .any(|path| path.is_relay() && path.stats().acknowledgment.is_some())
                && paths
                    .iter()
                    .any(|path| !path.is_relay() && path.is_selected())
        })
        .await;
        for path in connection.paths().iter() {
            eprintln!(
                "MIO132 ready side={:?} path={} relay={} rtt={:?} selected={}",
                connection.side(),
                path.id(),
                path.is_relay(),
                path.rtt(),
                path.is_selected()
            );
        }
    }

    let cut = tokio::time::Instant::now();
    let deadline = cut + BUSINESS_LIMIT;
    let released = tokio_util::sync::CancellationToken::new();
    let connections = [&client, &server];
    let original_paths = connections.map(|connection| {
        connection
            .paths()
            .iter()
            .find(|path| !path.is_relay() && path.is_selected())
            .unwrap()
            .id()
    });
    let observed = std::array::from_fn::<_, 2, _>(|side| {
        tokio::spawn(observe_failover(
            connections[side].clone(),
            original_paths[side],
            released.clone(),
        ))
    });
    eprintln!(
        "MIO132 cut at={:?} stable_ids={ids:?} direction=both continuous={continuous} relay_leg_delay={relay_delay:?} send_interval={SEND_INTERVAL:?} deadline={BUSINESS_LIMIT:?}",
        cut.into_std()
    );
    let mut udp_filter = None;
    if let Some(tcp) = &tcp {
        tcp.blackhole(true);
    } else {
        let endpoints = [&client, &server].map(|connection| {
            let paths = connection.paths();
            let path = paths
                .iter()
                .find(|path| path.is_ip() && path.is_selected())
                .unwrap();
            let TransportAddr::Ip(remote) = path.remote_addr() else {
                unreachable!()
            };
            *remote
        });
        udp_filter = Some(UdpBlackhole::new(endpoints));
    }
    eprintln!("MIO132 first_unacknowledged_write at={:?}", Instant::now());
    send.write_all(&1u64.to_be_bytes()).await.unwrap();
    let last_sequence = if continuous {
        (BUSINESS_LIMIT.as_millis() / SEND_INTERVAL.as_millis()) as u64
    } else {
        1
    };
    let writer = async {
        let mut cadence = tokio::time::interval_at(cut + SEND_INTERVAL, SEND_INTERVAL);
        cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for sequence in 2u64..=last_sequence {
            cadence.tick().await;
            send.write_all(&sequence.to_be_bytes()).await.unwrap();
        }
    };
    let reader = async {
        let mut answer = [0; 8];
        let result = tokio::time::timeout_at(deadline, answers.read_exact(&mut answer)).await;
        let first_ack = Instant::now();
        eprintln!(
            "MIO132 first_application_ack result={result:?} at={first_ack:?} elapsed={:?}",
            cut.elapsed()
        );
        result.expect("healthy relay must recover original bytes while the direct path remains blackholed by the fixed business deadline").unwrap();
        assert_eq!(answer, 1u64.to_be_bytes());
        for sequence in 2..=last_sequence {
            tokio::time::timeout_at(deadline + BUSINESS_LIMIT, answers.read_exact(&mut answer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(answer, sequence.to_be_bytes());
        }
        first_ack
    };
    let ((), first_ack) = tokio::join!(writer, reader);
    tokio::time::sleep_until(tokio::time::Instant::from_std(first_ack) + 3 * REEVALUATION).await;
    let release_at = Instant::now();
    released.cancel();
    for task in observed {
        // Each sampler has independently checked that direct stayed registered
        // and unselected after the switch, including throughout these cycles.
        let (eligible, selected) = task.await.unwrap();
        if let Some(eligible) = eligible {
            assert!(
                selected <= eligible + REEVALUATION + SCHEDULING_TOLERANCE,
                "relay activation must occur within one reevaluation after confirmed failure and backup ACK"
            );
        }
    }
    if let Some(tcp) = &tcp {
        tcp.blackhole(false);
    }
    drop(udp_filter);
    eprintln!("MIO132 release at={release_at:?}");
    for (connection, original) in connections.into_iter().zip(original_paths) {
        wait_paths(connection, |connection| {
            connection.paths().iter().any(|path| {
                path.id() == original
                    && (udp || path.is_selected())
                    && path
                        .stats()
                        .acknowledgment
                        .is_some_and(|ack| ack.sent_at > release_at)
            })
        })
        .await;
    }
    if udp {
        tokio::join!(
            observe_restored_quality(&client, original_paths[0]),
            observe_restored_quality(&server, original_paths[1])
        );
    }
    let next = last_sequence + 1;
    send.write_all(&next.to_be_bytes()).await.unwrap();
    let mut answer = [0; 8];
    tokio::time::timeout(BUSINESS_LIMIT, answers.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer, next.to_be_bytes());

    if seeded_loss {
        check_seeded_loss(
            tcp.as_ref().unwrap(),
            [&client, &server],
            &mut send,
            &mut answers,
            next + 1,
        )
        .await;
    }
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    echo_task.abort();
    pair.close().await;
    if let Some(tcp) = tcp {
        tcp.close().await;
    }
    delay_stop.cancel();
    service.shutdown().await.unwrap();
}

async fn observe_restored_quality(connection: &Connection, original: noq_proto::PathId) {
    // An authenticated late ACK can leave the recovered path's smoothed RTT
    // above relay for several cycles. A fresh ACK makes it eligible for normal
    // Quality again. It takes over once it earns the five millisecond margin.
    let started = std::time::Instant::now();
    let mut direct_lead = None;
    loop {
        let paths = connection.paths();
        let direct = paths.iter().find(|path| path.id() == original).unwrap();
        let relay = paths.iter().find(|path| path.is_relay()).unwrap();
        let (direct_rtt, relay_rtt) = (direct.rtt(), relay.rtt());
        if direct.is_selected()
            || (started.elapsed() >= Duration::from_secs(15) && direct_lead.is_none())
        {
            eprintln!(
                "MIO132 restored_quality side={:?} direct_rtt={direct_rtt:?} relay_rtt={relay_rtt:?} direct_selected={} direct_ack={:?}",
                connection.side(),
                direct.is_selected(),
                direct.stats().acknowledgment
            );
            break;
        }
        assert!(relay.is_selected());
        if direct_rtt + Duration::from_millis(5) <= relay_rtt {
            let lead = direct_lead.get_or_insert_with(std::time::Instant::now);
            assert!(
                lead.elapsed() <= REEVALUATION + SCHEDULING_TOLERANCE,
                "the recovered direct path won normal Quality but remained demoted"
            );
        } else {
            direct_lead = None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct UdpBlackhole(Vec<(u16, u16)>);

impl UdpBlackhole {
    fn new([left, right]: [std::net::SocketAddr; 2]) -> Self {
        let mut filter = Self(Vec::new());
        for (from, to) in [(left.port(), right.port()), (right.port(), left.port())] {
            assert!(
                Self::rule("-I", from, to),
                "install UDP fault inside the lab namespace"
            );
            filter.0.push((from, to));
        }
        filter
    }

    fn rule(action: &str, from: u16, to: u16) -> bool {
        std::process::Command::new("iptables")
            .args([
                "-w",
                action,
                "OUTPUT",
                "-o",
                "lo",
                "-p",
                "udp",
                "--sport",
                &from.to_string(),
                "--dport",
                &to.to_string(),
                "-j",
                "DROP",
            ])
            .status()
            .unwrap()
            .success()
    }
}

impl Drop for UdpBlackhole {
    fn drop(&mut self) {
        for (from, to) in self.0.drain(..) {
            assert!(
                Self::rule("-D", from, to),
                "remove UDP fault from the lab namespace"
            );
        }
    }
}

async fn observe_failover(
    connection: Connection,
    original: noq_proto::PathId,
    released: tokio_util::sync::CancellationToken,
) -> (Option<std::time::Instant>, std::time::Instant) {
    use std::time::Instant;
    let (mut second_pto, mut backup_ack, mut eligible, mut selected) = (None, None, None, None);
    let mut last = std::collections::BTreeMap::new();
    while !released.is_cancelled() {
        let now = Instant::now();
        let paths = connection.paths();
        let direct = paths
            .iter()
            .find(|path| path.id() == original)
            .expect("fault retains the original direct path");
        let relay = paths
            .iter()
            .find(|path| path.is_relay())
            .expect("validated backup stays present");
        second_pto = second_pto.or_else(|| (direct.stats().pto_count >= 2).then_some(now));
        let relay_stats = relay.stats();
        if let Some(ack) = relay_stats.acknowledgment.filter(|ack| {
            relay_stats.pto_count < 2
                && now.saturating_duration_since(ack.received_at)
                    <= 2 * REEVALUATION.max(relay_stats.probe_timeout)
        }) {
            backup_ack.get_or_insert(ack);
            if let Some(at) = second_pto {
                // A recent ACK for a pre-fault send may already qualify the
                // backup. Anchor to that ACK, even if later probes are pending.
                eligible.get_or_insert(at.max(ack.received_at));
            }
        }
        if relay.is_selected() {
            selected.get_or_insert(now);
        }
        if selected.is_some() {
            assert!(
                relay.is_selected() && !direct.is_selected(),
                "blackholed path was reselected without recovery"
            );
        }
        for path in paths.iter() {
            let stats = path.stats();
            let snapshot = (
                stats.pto_count,
                stats.acknowledgment,
                path.is_selected(),
                stats.frame_tx.ping,
                stats.frame_tx.stream,
            );
            if last.insert(path.id(), snapshot) != Some(snapshot) {
                eprintln!(
                    "MIO132 path sampled_at={now:?} side={:?} id={} relay={} pto_count={} ack={:?} ping_tx={} stream_tx={} selected={}",
                    connection.side(),
                    path.id(),
                    path.is_relay(),
                    stats.pto_count,
                    stats.acknowledgment,
                    stats.frame_tx.ping,
                    stats.frame_tx.stream,
                    path.is_selected()
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let backup_ack = backup_ack.expect("fresh backup ACK during the fault");
    let selected = selected.expect("relay selected during the fault");
    eprintln!(
        "MIO132 switch_summary side={:?} second_pto_observed={second_pto:?} first_recent_backup_ack={backup_ack:?} eligible={eligible:?} selected_observed={selected:?}",
        connection.side()
    );
    (eligible, selected)
}

async fn check_seeded_loss(
    tcp: &TcpProxy,
    connections: [&Connection; 2],
    send: &mut iroh::endpoint::SendStream,
    answers: &mut iroh::endpoint::RecvStream,
    first_sequence: u64,
) {
    use std::{sync::atomic::Ordering::Relaxed, time::Instant};
    let idle = || {
        connections.iter().all(|connection| {
            connection.paths().iter().all(|path| {
                let stats = path.stats();
                stats.ack_pending_since.is_none() && stats.pto_count == 0
            })
        })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if idle() {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if idle() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no outstanding sends and no PTO growth while idle");
    eprintln!(
        "MIO132 idle in_flight=false pto_count=0 at={:?}",
        Instant::now()
    );

    const LOSS_DURATION: Duration = Duration::from_secs(3);
    let loss_started = tokio::time::Instant::now();
    let end = loss_started + LOSS_DURATION;
    let frames = LOSS_DURATION.as_millis() as u64 / SEND_INTERVAL.as_millis() as u64;
    let dropped_before = tcp.frames.dropped.load(Relaxed);
    tcp.loss(true);
    let writer = async {
        let mut cadence = tokio::time::interval_at(loss_started, SEND_INTERVAL);
        cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for sequence in first_sequence..first_sequence + frames {
            cadence.tick().await;
            send.write_all(&sequence.to_be_bytes()).await.unwrap();
        }
    };
    let reader = async {
        let mut answer = [0; 8];
        for sequence in first_sequence..first_sequence + frames {
            answers.read_exact(&mut answer).await.unwrap();
            assert_eq!(answer, sequence.to_be_bytes());
        }
    };
    let observe = async {
        let mut last: [Option<(bool, u32, Option<Instant>)>; 2] = [None; 2];
        while tokio::time::Instant::now() < end {
            for (connection, previous) in connections.iter().zip(&mut last) {
                let paths = connection.paths();
                let direct = paths.iter().find(|path| !path.is_relay()).unwrap();
                let stats = direct.stats();
                if let Some((was_direct, _, ack)) = *previous
                    && !was_direct
                    && direct.is_selected()
                {
                    assert!(
                        stats.acknowledgment.map(|ack| ack.sent_at) > ack,
                        "direct must demonstrate new ACK progress before it is reselected"
                    );
                }
                let now = (
                    direct.is_selected(),
                    stats.pto_count,
                    stats.acknowledgment.map(|ack| ack.sent_at),
                );
                if *previous != Some(now) {
                    eprintln!(
                        "MIO132 seeded_loss at={:?} side={:?} path={} selected={} pto_count={} ack={:?}",
                        Instant::now(),
                        connection.side(),
                        direct.id(),
                        now.0,
                        now.1,
                        stats.acknowledgment
                    );
                    *previous = Some(now);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tcp.loss(false);
    };
    tokio::time::timeout_at(end + BUSINESS_LIMIT, async {
        tokio::join!(writer, reader, observe)
    })
    .await
    .expect("ordered application bytes through seeded 10 percent loss");
    let dropped = tcp.frames.dropped.load(Relaxed) - dropped_before;
    assert!(dropped > 0);
    eprintln!(
        "MIO132 seeded_loss_complete seeds={PATH_LOSS_SEED}/{} probability=10% duration={LOSS_DURATION:?} dropped={dropped}",
        PATH_LOSS_SEED + 1
    );
}

#[tokio::test]
async fn quality_selects_better_native_relay_and_keeps_tcp_as_existing_backup() {
    let service = native_relay().await;
    let url = service.http_url().unwrap();
    let mut pair = Pair::new(false).await;
    pair.reconfigure(vec![relay_resource(&url)]).await;
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap();
    let proxy = TcpProxy::new(upstream, 30).await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(proxy.custom())]);
    let (client, server) = tokio::time::timeout(Duration::from_secs(15), async {
        let (out, incoming) =
            tokio::join!(pair.client.endpoint().connect(target, BUSINESS), async {
                pair.server.endpoint().accept().await.unwrap().await
            });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"TCP").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 3];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"TCP");
    open_carrier(&pair.client, &client, TransportAddr::Relay(url.clone())).await;
    wait_paths(&client, |c| {
        c.paths().iter().any(|p| p.is_relay() && p.is_selected())
    })
    .await;
    let paths = client
        .paths()
        .iter()
        .map(|p| (p.remote_addr().clone(), p.rtt(), p.is_selected()))
        .collect::<Vec<_>>();
    eprintln!("MIO47_RELAY_QUALITY before_cut={paths:?}");
    assert!(
        client
            .paths()
            .iter()
            .any(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)))
    );
    chunk(
        &mut send,
        &mut receive,
        b"same stream on better permitted native relay",
    )
    .await;
    // Removing the selected carrier retains the already validated TCP backup.
    for path in client.paths().iter().filter(|p| p.is_relay()) {
        path.close().unwrap();
    }
    wait_paths(&client, |c| {
        c.paths()
            .iter()
            .any(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)) && p.is_selected())
    })
    .await;
    chunk(
        &mut send,
        &mut receive,
        b"same stream on surviving TCP backup",
    )
    .await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_MATRIX TCP->Relay->TCP stable_ids={ids:?} same_stream=true content_complete=true"
    );
    pair.close().await;
    proxy.close().await;
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn control_paths_recover_a_new_tcp_carrier_within_the_original_connection_window() {
    use miocube_native::{
        connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let control_target =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap();
    let proxy = TcpProxy::new(upstream, 0).await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(proxy.custom())]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before cut").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 10];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before cut");
    assert_eq!(client.paths().len(), 1, "no pre-established backup");
    proxy.close().await;
    assert!(
        client.close_reason().is_none(),
        "repair starts only within original QUIC lifetime"
    );
    let started = std::time::Instant::now();
    let served = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        let result = pair
            .admin
            .serve_connection_path_recovery(&pair.server, &control)
            .await;
        control.close(0u32.into(), b"path repair complete");
        result
    };
    let (recovered, served) = tokio::join!(
        pair.joining
            .recover_connection_path(&pair.client, &client, control_target),
        served
    );
    eprintln!("MIO47_CONTROL_RESULT recovered={recovered:?} served={served:?}");
    let recovered = recovered.unwrap();
    served.unwrap();
    assert_eq!(recovered.stable_id, ids.0);
    chunk(
        &mut send,
        &mut receive,
        b"same original stream after protected path recovery",
    )
    .await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    assert!(
        client.paths().iter().all(
            |p| !matches!(p.remote_addr(), TransportAddr::Custom(a) if a.id() == TRANSPORT_ID)
        )
    );
    eprintln!(
        "MIO47_CONTROL_RECOVERY stable_ids={ids:?} same_stream=true new_carrier={:?} elapsed_ms={}",
        recovered.path,
        started.elapsed().as_millis()
    );
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn control_paths_never_recover_a_closed_business_connection() {
    use miocube_native::{
        connection_recovery::ConnectionPathRecoveryError, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let (control, control_server) = tokio::time::timeout(Duration::from_secs(10), async {
        let (out, incoming) = tokio::join!(
            pair.client
                .endpoint()
                .connect_control(contact.clone(), ADMISSION_REQUEST_ALPN),
            async {
                pair.server
                    .endpoint()
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            }
        );
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let (client, server) = pair.business().await;
    let old = client.stable_id();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"old").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut old_bytes = [0; 3];
    receive.read_exact(&mut old_bytes).await.unwrap();
    client.close(0u32.into(), b"terminal old session");
    tokio::time::timeout(Duration::from_secs(3), server.closed())
        .await
        .unwrap();
    let result = pair
        .joining
        .recover_connection_path(&pair.client, &client, contact)
        .await;
    assert!(
        matches!(result, Err(ConnectionPathRecoveryError::Terminal { stable_id }) if stable_id == old)
    );
    assert!(control.close_reason().is_none());
    assert!(control_server.close_reason().is_none());
    assert!(send.write_all(b"old must fail").await.is_err());
    let (replacement, replacement_server) = pair.business().await;
    assert_ne!(replacement.stable_id(), old);
    let (mut new_send, _) = replacement.open_bi().await.unwrap();
    new_send.write_all(b"new").await.unwrap();
    let (_, mut new_receive) = replacement_server.accept_bi().await.unwrap();
    let mut bytes = [0; 3];
    new_receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"new");
    eprintln!(
        "MIO47_CLOSED_WITH_CONTROL old={old} new={} terminal=true control_alive=true old_stream_failed=true",
        replacement.stable_id()
    );
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn explicit_relay_preference_switches_the_same_udp_stream_and_retains_udp_backup() {
    use miocube_native::path_selection::PathPreference;
    let service = native_relay().await;
    let url = service.http_url().unwrap();
    let mut pair = Pair::new(true).await;
    for node in [&pair.admin, &pair.joining] {
        let mut config = node.resource_configuration().unwrap();
        config.path_selection.preference = PathPreference::PreferRelay;
        node.save_resource_configuration(&config).unwrap();
    }
    pair.reconfigure(vec![relay_resource(&url)]).await;
    let address = pair.server.endpoint().bound_sockets()[0];
    let target =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Ip(address)]);
    let (client, server) = tokio::time::timeout(Duration::from_secs(15), async {
        let (out, incoming) =
            tokio::join!(pair.client.endpoint().connect(target, BUSINESS), async {
                pair.server.endpoint().accept().await.unwrap().await
            });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"UDP").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 3];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"UDP");
    open_carrier(&pair.client, &client, TransportAddr::Relay(url.clone())).await;
    wait_paths(&client, |c| {
        c.paths().iter().any(|p| p.is_relay() && p.is_selected())
    })
    .await;
    assert!(client.paths().iter().any(|p| p.is_ip()));
    chunk(
        &mut send,
        &mut receive,
        b"same UDP stream on preferred relay",
    )
    .await;
    for path in client.paths().iter().filter(|p| p.is_relay()) {
        path.close().unwrap();
    }
    wait_paths(&client, |c| {
        c.paths().iter().any(|p| p.is_ip() && p.is_selected())
    })
    .await;
    chunk(
        &mut send,
        &mut receive,
        b"same stream restored to UDP backup",
    )
    .await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_MATRIX UDP->Relay->UDP stable_ids={ids:?} preference=PreferRelay same_stream=true content_complete=true"
    );
    pair.close().await;
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_direct_preference_wins_even_when_permitted_relay_is_faster() {
    use miocube_native::path_selection::PathPreference;
    let service = native_relay().await;
    let url = service.http_url().unwrap();
    let mut pair = Pair::new(false).await;
    for node in [&pair.admin, &pair.joining] {
        let mut config = node.resource_configuration().unwrap();
        config.path_selection.preference = PathPreference::PreferDirect;
        node.save_resource_configuration(&config).unwrap();
    }
    pair.reconfigure(vec![relay_resource(&url)]).await;
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let proxy = TcpProxy::new(
        miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap(),
        30,
    )
    .await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(proxy.custom())]);
    let (client, server) = tokio::time::timeout(Duration::from_secs(15), async {
        let (out, incoming) =
            tokio::join!(pair.client.endpoint().connect(target, BUSINESS), async {
                pair.server.endpoint().accept().await.unwrap().await
            });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let ids = (client.stable_id(), server.stable_id());
    open_carrier(&pair.client, &client, TransportAddr::Relay(url)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let tcp = client
        .paths()
        .iter()
        .find(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)))
        .unwrap()
        .rtt();
    let relay = client.paths().iter().find(|p| p.is_relay()).unwrap().rtt();
    assert!(
        relay < tcp,
        "actual relay must be better in this fixture: {relay:?} vs {tcp:?}"
    );
    assert!(
        client
            .paths()
            .iter()
            .any(|p| matches!(p.remote_addr(), TransportAddr::Custom(_)) && p.is_selected())
    );
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"explicit preference").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 19];
    receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"explicit preference");
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_PREFERENCE direct_rtt={tcp:?} relay_rtt={relay:?} selected=TCP stable_ids={ids:?}"
    );
    pair.close().await;
    proxy.close().await;
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabled_relay_is_never_opened_or_selected_even_with_explicit_relay_preference() {
    use miocube_native::{path_selection::PathPreference, resources::ResourceUse};
    let service = native_relay().await;
    let url = service.http_url().unwrap();
    let mut pair = Pair::new(false).await;
    for node in [&pair.admin, &pair.joining] {
        let mut config = node.resource_configuration().unwrap();
        config.path_selection.preference = PathPreference::PreferRelay;
        config
            .disabled
            .insert((url.to_string(), ResourceUse::DataRelay));
        node.save_resource_configuration(&config).unwrap();
    }
    pair.reconfigure(vec![relay_resource(&url)]).await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let err = pair
        .client
        .endpoint()
        .open_data_transport_path(&client, TransportAddr::Relay(url))
        .await
        .expect_err("disabled DataRelay must be rejected when opening a data path");
    assert!(
        err.to_string().contains("forbidden"),
        "unexpected disabled DataRelay error: {err}"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(client.paths().iter().all(|p| !p.is_relay()));
    assert_eq!(
        service.metrics().server.accepts.get(),
        0,
        "no access to disabled origin"
    );
    assert_eq!(service.metrics().server.bytes_recv.get(), 0);
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"allowed TCP").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 11];
    receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"allowed TCP");
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_DISABLED preference=PreferRelay actual_relay_accesses=0 relay_paths=0 TCP_stream=complete stable_ids={ids:?}"
    );
    pair.close().await;
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn control_paths_stay_live_while_physical_business_loss_ends_queued_bytes() {
    use miocube_native::{
        connection_recovery::ConnectionPathRecoveryError, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(short_session_lifetime).await;
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let (control, control_server) = tokio::time::timeout(Duration::from_secs(10), async {
        let (out, incoming) = tokio::join!(
            pair.client
                .endpoint()
                .connect_control(contact.clone(), ADMISSION_REQUEST_ALPN),
            async {
                pair.server
                    .endpoint()
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            }
        );
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let proxy = TcpProxy::new(
        miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap(),
        0,
    )
    .await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(proxy.custom())]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let old = client.stable_id();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before cut").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 10];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(client.paths().len(), 1);
    proxy.close().await;
    let started = std::time::Instant::now();
    send.write_all(&vec![0x5a; 65_536]).await.unwrap();
    send.finish().unwrap();
    let reason = tokio::time::timeout(Duration::from_secs(16), client.closed())
        .await
        .expect("actual noq idle/path lifetime ends business");
    assert!(send.stopped().await.is_err());
    let mut bytes = [0; 1];
    assert!(receive.read_exact(&mut bytes).await.is_err());
    assert!(control.close_reason().is_none());
    assert!(control_server.close_reason().is_none());
    let result = pair
        .joining
        .recover_connection_path(&pair.client, &client, contact)
        .await;
    assert!(
        matches!(result, Err(ConnectionPathRecoveryError::Terminal { stable_id }) if stable_id == old)
    );
    let (new, _) = pair.business().await;
    assert_ne!(new.stable_id(), old);
    eprintln!(
        "MIO47_PHYSICAL_TERMINAL old={old} new={} close={reason:?} queued_bytes=65536 control_alive=true elapsed_ms={}",
        new.stable_id(),
        started.elapsed().as_millis()
    );
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn control_paths_reject_an_unknown_original_tls_binding_without_changing_business() {
    use miocube_native::{
        connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let (control, control_server) = tokio::time::timeout(Duration::from_secs(10), async {
        let (out, incoming) = tokio::join!(
            pair.client
                .endpoint()
                .connect_control(contact, CONNECTION_RECOVERY_ALPN),
            async {
                pair.server
                    .endpoint()
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            }
        );
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .unwrap();
    let request = async {
        let exchange = control.open_control_exchange().await.unwrap();
        let request = serde_json::json!({"binding": vec![0u8; 32], "offer": pair.client.addr()});
        exchange
            .send_message(REPAIR_MESSAGE, &serde_json::to_vec(&request).unwrap())
            .await
            .unwrap();
        let result = exchange.recv_message(REPAIR_MESSAGE).await;
        assert!(
            !matches!(result, Ok(ref bytes) if !bytes.is_empty()),
            "invalid binding must not disclose a path offer"
        );
    };
    let serve = async {
        let error = pair
            .admin
            .serve_connection_path_recovery(&pair.server, &control_server)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
        control_server.close(0u32.into(), b"unknown original binding");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(request, serve);
    })
    .await
    .unwrap();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"original still usable").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 21];
    receive.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"original still usable");
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_BINDING unknown_binding=rejected offered_candidates=0 original_business=usable stable_ids={ids:?}"
    );
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn control_paths_recover_when_the_original_accepting_side_initiates() {
    use miocube_native::{
        connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    pair.client
        .endpoint()
        .set_alpns(vec![CONNECTION_RECOVERY_ALPN.to_vec()]);
    let route = pair
        .client
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.client.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(address) = target.addrs.iter().next().unwrap() else {
        unreachable!()
    };
    let proxy = TcpProxy::new(
        miocube_native::tcp_transport::TcpTransport::socket_addr(address).unwrap(),
        0,
    )
    .await;
    let target = EndpointAddr::new(pair.server.endpoint().id())
        .with_addrs([TransportAddr::Custom(proxy.custom())]);
    let (client, server) = connect(&mut pair.client, &pair.server, target, BUSINESS).await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before cut").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 10];
    receive.read_exact(&mut before).await.unwrap();
    assert_eq!(client.paths().len(), 1);
    proxy.close().await;
    let served = async {
        let control = pair
            .client
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        pair.joining
            .serve_connection_path_recovery(&pair.client, &control)
            .await
    };
    let (recovered, served) = tokio::join!(
        pair.admin
            .recover_connection_path(&pair.server, &server, contact),
        served
    );
    eprintln!("MIO47_REVERSE_CONTROL_RESULT recovered={recovered:?} served={served:?}");
    let recovered = recovered.unwrap();
    served.unwrap();
    assert_eq!(recovered.stable_id, ids.1);
    chunk(
        &mut send,
        &mut receive,
        b"same stream after accepting-side control coordination",
    )
    .await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    eprintln!(
        "MIO47_REVERSE_CONTROL same_stream=true original_stable_ids={ids:?} repaired_by=original_dialing_peer"
    );
    pair.close().await;
    forwarding.close().await;
}

fn short_session_lifetime(builder: iroh::endpoint::Builder) -> iroh::endpoint::Builder {
    builder.transport_config(
        iroh::endpoint::QuicTransportConfig::builder()
            .max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
            .build(),
    )
}
#[tokio::test]
async fn control_paths_do_not_report_stale_same_address_as_recovered() {
    use miocube_native::{
        connection_recovery::{CONNECTION_RECOVERY_ALPN, ConnectionPathRecoveryError},
        member_transport::TRANSPORT_ID,
        tcp_transport::TcpTransport,
    };
    let mut pair = Pair::new(false).await;
    let forwarding = pair.with_signaling(short_session_lifetime).await;
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|a| a.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let (client, server) = pair.business().await;
    let old = client.stable_id();
    let original_address = client.paths().iter().next().unwrap().remote_addr().clone();
    let TransportAddr::Custom(address) = &original_address else {
        panic!("expected TCP")
    };
    let listener = TcpTransport::socket_addr(address).unwrap();
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before outage").await.unwrap();
    let (_, mut receive) = server.accept_bi().await.unwrap();
    let mut before = [0; 13];
    receive.read_exact(&mut before).await.unwrap();
    // First confirm that a living unchanged path really can be acknowledged.
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        pair.admin
            .serve_connection_path_recovery(&pair.server, &control)
            .await
    };
    let (result, served) = tokio::join!(
        pair.joining
            .recover_connection_path(&pair.client, &client, contact.clone()),
        serve
    );
    assert_eq!(result.unwrap().path, original_address);
    served.unwrap();
    chunk(&mut send, &mut receive, b"fresh unchanged path").await;
    // TCP owns the only shutdown handler in this fixture. The member signaling control
    // remains live and the original TCP address stays in the protected offer.
    pair.server
        .endpoint()
        .test_shutdown_custom_transports()
        .await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while tokio::net::TcpStream::connect(listener).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("real listener stopped");
    assert!(client.close_reason().is_none());
    assert!(
        client
            .paths()
            .iter()
            .any(|p| p.remote_addr() == &original_address)
    );
    assert!(
        pair.server.addr().addrs.contains(&original_address),
        "unchanged peer offer"
    );
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        assert!(
            matches!(control.paths().iter().next().unwrap().remote_addr(), TransportAddr::Custom(a) if a.id() == TRANSPORT_ID)
        );
        pair.admin
            .serve_connection_path_recovery(&pair.server, &control)
            .await
    };
    let (result, served) = tokio::join!(
        pair.joining
            .recover_connection_path(&pair.client, &client, contact.clone()),
        serve
    );
    eprintln!("MIO47_SAME_ADDRESS result={result:?} served={served:?} control_contacted=true");
    assert!(
        matches!(result, Err(ConnectionPathRecoveryError::Retryable { stable_id, .. }) if stable_id == old),
        "stale listed path must not prove delivery"
    );
    assert!(client.close_reason().is_none());
    send.write_all(b"queued during outage").await.unwrap();
    let reason = tokio::time::timeout(Duration::from_secs(16), client.closed())
        .await
        .expect("actual original lifetime expires");
    let result = pair
        .joining
        .recover_connection_path(&pair.client, &client, contact)
        .await;
    assert!(
        matches!(result, Err(ConnectionPathRecoveryError::Terminal { stable_id }) if stable_id == old)
    );
    assert!(receive.read_exact(&mut [0; 1]).await.is_err());
    eprintln!(
        "MIO47_SAME_ADDRESS_FINAL original={old} close={reason:?} retryable_then_terminal=true false_success=false"
    );
    pair.close().await;
    forwarding.close().await;
}

#[tokio::test]
async fn a_second_fast_contact_gets_its_attempt_inside_the_original_caller_window() {
    use miocube_native::connection_recovery::CONNECTION_RECOVERY_ALPN;
    let mut pair = Pair::new(true).await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, mut recv) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (mut reply, mut request) = server.accept_bi().await.unwrap();
    request.read_exact(&mut [0; 6]).await.unwrap();
    let target = tcp_target(&pair.server);
    let TransportAddr::Custom(route) = target.addrs.first().unwrap() else {
        unreachable!()
    };
    let upstream = miocube_native::tcp_transport::TcpTransport::socket_addr(route).unwrap();
    let a = TcpProxy::new(upstream, 0).await;
    let b = TcpProxy::new(upstream, 0).await;
    // contact_targets follows address order, not ephemeral port allocation order.
    let (first, second) = if a.custom() < b.custom() {
        (a, b)
    } else {
        (b, a)
    };
    first.blackhole(true);
    let contact = EndpointAddr::new(target.id).with_addrs([
        TransportAddr::Custom(first.custom()),
        TransportAddr::Custom(second.custom()),
    ]);
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(7);
    let serve = async {
        let control = pair
            .server
            .endpoint()
            .accept()
            .await
            .unwrap()
            .accept_control()
            .unwrap()
            .await
            .unwrap();
        assert!(
            first
                .frames
                .dropped
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0
        );
        // The server identifies the proxy by its connected upstream socket,
        // not by the preface's listener address used by the dialing client.
        control
            .paths_stream()
            .wait_any(|path| {
                second
                    .upstream_peers
                    .lock()
                    .unwrap()
                    .contains(path.remote_addr())
            })
            .await
            .expect("authenticated contact via the second TCP proxy");
        pair.admin
            .serve_connection_path_recovery(&pair.server, &control)
            .await
            .unwrap();
    };
    let recover = async {
        pair.joining
            .recover_connection_path_until(&pair.client, &client, contact, deadline)
            .await
            .expect("second TCP contact repairs the original connection")
    };
    let (result, ()) = tokio::time::timeout_at(deadline, async { tokio::join!(recover, serve) })
        .await
        .expect("both TCP contacts share the original seven-second window");
    assert_eq!(result.stable_id, ids.0);
    assert!(started.elapsed() >= Duration::from_secs(3));
    chunk(&mut send, &mut request, b"after").await;
    chunk(&mut reply, &mut recv, b"there").await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    first.close().await;
    second.close().await;
    pair.close().await;
}

#[tokio::test]
async fn repair_responder_accepts_delayed_requester_candidates_over_member_signaling() {
    use miocube_native::{
        connection_recovery::CONNECTION_RECOVERY_ALPN, member_transport::TRANSPORT_ID,
    };
    let mut pair = Pair::new(true).await;
    let forwarding = pair.with_signaling(|builder| builder).await;
    let (client, server) = pair.business().await;
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, mut recv) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (mut reply, mut request) = server.accept_bi().await.unwrap();
    request.read_exact(&mut [0; 6]).await.unwrap();
    pair.server
        .endpoint()
        .set_alpns(vec![BUSINESS.to_vec(), CONNECTION_RECOVERY_ALPN.to_vec()]);
    let route = pair
        .server
        .endpoint()
        .custom_addrs()
        .into_iter()
        .find(|route| route.id() == TRANSPORT_ID)
        .unwrap();
    let contact =
        EndpointAddr::new(pair.server.endpoint().id()).with_addrs([TransportAddr::Custom(route)]);
    let (out, incoming) = connect_control(
        &pair.client,
        &pair.server,
        contact,
        CONNECTION_RECOVERY_ALPN,
    )
    .await;
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(7);
    let silent = reserve_loopback_udp(8);
    let requester = async {
        let header = out.open_control_exchange().await.unwrap();
        let mut binding = [0; 32];
        client
            .export_keying_material(
                &mut binding,
                b"miocube-existing-connection-path-recovery/1",
                &[],
            )
            .unwrap();
        let initial =
            EndpointAddr::new(pair.client.endpoint().id()).with_addrs(silent_udp_addrs(&silent));
        let wire = RepairRequest {
            binding,
            offer: initial.clone(),
            batched: true,
            require_confirmation: true,
            traverse_tcp: false,
            budget_ms: Some(7000),
        };
        header
            .send_message(REPAIR_MESSAGE, &serde_json::to_vec(&wire).unwrap())
            .await
            .unwrap();
        let response: Offer =
            serde_json::from_slice(&header.recv_message(REPAIR_MESSAGE).await.unwrap()).unwrap();
        assert!(response.batched);
        assert_eq!(response.offer.id, pair.server.endpoint().id());
        let frames = out.open_control_exchange().await.unwrap();
        // QUIC announces the new stream only when its opener writes. Start
        // the real first candidate batch before awaiting the peer's offer.
        BatchFrame::Candidates(initial).send(&frames).await;
        let BatchFrame::Candidates(offered) = BatchFrame::recv(&frames).await else {
            panic!("expected responder candidates before Ready");
        };
        let good = TransportAddr::Ip(pair.server.endpoint().bound_sockets()[0]);
        assert!(offered.addrs.contains(&good));
        pair.client
            .endpoint()
            .open_data_transport_path(&client, good.clone())
            .await
            .unwrap();
        let proof = probe_batch_path(&client, good).await;
        tokio::time::sleep_until(started + Duration::from_millis(1800)).await;
        let remote = TransportAddr::Ip(pair.client.endpoint().bound_sockets()[0]);
        let own = EndpointAddr::new(pair.client.endpoint().id()).with_addrs([remote.clone()]);
        BatchFrame::Candidates(own).send(&frames).await;
        BatchFrame::Ready(proof).send(&frames).await;
        expect_batch_ready(&frames, &remote).await;
        commit_batches(&frames).await;
    };
    let serve = async {
        pair.admin
            .serve_connection_path_recovery(&pair.server, &incoming)
            .await
            .expect("responder accepts the late requester candidate");
    };
    tokio::time::timeout_at(deadline, async { tokio::join!(requester, serve) })
        .await
        .expect("slow responder completes within the advertised budget");
    chunk(&mut send, &mut request, b"after").await;
    chunk(&mut reply, &mut recv, b"there").await;
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    out.close(0u32.into(), b"fixture complete");
    incoming.close(0u32.into(), b"fixture complete");
    pair.close().await;
    forwarding.close().await;
}

//! Public RTC lease and authenticated QUIC path seams; owned loopback fixtures.
#[path = "../support/admitted_ip.rs"]
mod admitted_ip;

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::future::poll_fn;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, presets},
};
use miocube_native::rtc_transport::{
    RtcDatagramIo, RtcPathProbe, RtcRouteLease, RtcTransport, TRANSPORT_ID,
};

const ALPN: &[u8] = b"miocube/rtc-path-qualification-test/1";

async fn endpoint(transport: RtcTransport) -> iroh::endpoint::RestrictedEndpoint {
    Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .clear_relay_transports()
        .add_custom_transport(Arc::new(transport))
        .alpns(vec![ALPN.to_vec()])
        .restricted_application(admitted_ip::IpAdmission(vec![TRANSPORT_ID]))
        .bind()
        .await
        .unwrap()
}

async fn pair(
    a: &iroh::endpoint::RestrictedEndpoint,
    b: &iroh::endpoint::RestrictedEndpoint,
) -> (Connection, Connection) {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (out, incoming) = tokio::join!(a.connect(b.addr(), ALPN), async {
            b.accept().await.unwrap().await
        });
        (out.unwrap(), incoming.unwrap())
    })
    .await
    .expect("owned loopback QUIC connection")
}

#[tokio::test]
async fn maintenance_retirement_closes_only_the_exact_original_member_association() {
    let at = RtcTransport::new();
    let bt = RtcTransport::new();
    let a = endpoint(at.clone()).await;
    let b = endpoint(bt.clone()).await;
    let (first, first_peer) = pair(&a, &b).await;
    let (second, second_peer) = pair(&a, &b).await;
    let first_lease = at.reserve(&first, || true).unwrap();
    let second_lease = at.reserve(&second, || true).unwrap();
    let first_remote = bt.reserve(&first_peer, || true).unwrap();
    let second_remote = bt.reserve(&second_peer, || true).unwrap();
    for (lease, remote) in [
        (&first_lease, &first_remote),
        (&second_lease, &second_remote),
    ] {
        lease.set_remote(remote.local_addr()).unwrap();
        remote.set_remote(lease.local_addr()).unwrap();
        lease.activate().unwrap();
        remote.activate().unwrap();
    }
    assert!(
        !at.retire_connection(&first_peer),
        "foreign endpoint M cannot retire either local association"
    );
    assert_eq!(at.active_associations(), 2);
    assert!(at.retire_connection(&first));
    assert!(!first_lease.io().is_active());
    assert!(second_lease.io().is_active());
    assert_eq!(at.active_associations(), 1);
    assert!(
        !at.retire_connection(&first),
        "retirement is idempotent for only that old M"
    );
    assert!(first.close_reason().is_none() && second.close_reason().is_none());
    assert!(at.retire_connection(&second));
    for c in [&first, &second, &first_peer, &second_peer] {
        c.close(0u32.into(), b"fixture ended");
    }
    tokio::join!(a.close(), b.close());
}

fn forward(from: RtcDatagramIo, to: RtcDatagramIo) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(packet) = poll_fn(|cx| from.poll_outbound(cx)).await {
            if to.receive(packet).is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
}

async fn start_probes(
    lease: &RtcRouteLease,
    client: &Connection,
    peer: &RtcRouteLease,
    server: &Connection,
) -> (RtcPathProbe, RtcPathProbe) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let (Ok(probe), Ok(remote_probe)) =
                (lease.start_probe(client), peer.start_probe(server))
            {
                break (probe, remote_probe);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ends can probe the original RTC path")
}

async fn deliver_datagram(sender: &Connection, receiver: &Connection, payload: &'static [u8]) {
    sender.send_datagram(payload.into()).unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), receiver.read_datagram())
        .await
        .expect("application datagram delivered")
        .unwrap();
    assert_eq!(&received[..], payload);
}

async fn assert_open_denied(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    connection: &Connection,
    route: &TransportAddr,
) {
    endpoint
        .open_data_transport_path(connection, route.clone())
        .await
        .expect_err("foreign or retired RTC path must not open");
}

#[tokio::test]
async fn rtc_route_is_owned_by_one_original_live_member_and_retirement_is_terminal() {
    let at = RtcTransport::new();
    let bt = RtcTransport::new();
    let a = endpoint(at.clone()).await;
    let b = endpoint(bt.clone()).await;
    let (first, remote) = pair(&a, &b).await;
    let (second, second_remote) = pair(&a, &b).await;
    let valid = Arc::new(AtomicBool::new(true));
    let current = valid.clone();
    let lease = at
        .reserve(&first, move || current.load(Ordering::Acquire))
        .unwrap();
    assert!(
        at.reserve(&first, || true).is_err(),
        "one association per M"
    );
    let peer = bt.reserve(&remote, || true).unwrap();
    lease.set_remote(peer.local_addr()).unwrap();
    peer.set_remote(lease.local_addr()).unwrap();
    lease.activate().unwrap();
    peer.activate().unwrap();
    let ab = forward(lease.io(), peer.io());
    let ba = forward(peer.io(), lease.io());
    let route = TransportAddr::Custom(peer.local_addr());
    a.open_data_transport_path(&first, route.clone())
        .await
        .unwrap();
    let (probe, remote_probe) = start_probes(&lease, &first, &peer, &remote).await;
    assert_open_denied(&a, &second, &route).await;
    assert!(lease.start_probe(&second).is_err());
    let owner = a.control_handle(&first);
    assert!(
        owner
            .retain_data_transport_path(peer.local_addr())
            .await
            .is_err()
    );

    deliver_datagram(&first, &remote, b"owner over IP").await;
    deliver_datagram(&second, &second_remote, b"other over IP").await;
    for connection in [&first, &second] {
        assert!(
            connection
                .paths()
                .iter()
                .any(|path| path.is_ip() && path.stats().frame_tx.datagram > 0)
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !probe.is_acknowledged().unwrap() || !remote_probe.is_acknowledged().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the pending RTC path carries authenticated probes");
    let paths = first.paths();
    let pending = paths
        .iter()
        .find(|path| path.remote_addr() == &route)
        .unwrap();
    assert!(!pending.is_selected());
    assert_eq!(pending.stats().frame_tx.datagram, 0);
    assert_eq!(pending.stats().frame_tx.stream, 0);

    lease.retain(&first, &probe).unwrap();
    peer.retain(&remote, &remote_probe).unwrap();
    owner
        .retain_data_transport_path(peer.local_addr())
        .await
        .unwrap();
    b.control_handle(&remote)
        .retain_data_transport_path(lease.local_addr())
        .await
        .unwrap();
    assert_open_denied(&a, &second, &route).await;
    assert!(
        second
            .paths()
            .iter()
            .all(|path| path.remote_addr() != &route)
    );

    // Remove the admitted IP alternative only on the owner. A successful
    // application read must now come from this exact RTC route.
    owner
        .test_limit_transport_paths(vec![route.clone()])
        .await
        .unwrap();
    for path in first.paths().iter().filter(|path| path.is_ip()) {
        path.close().unwrap();
    }
    deliver_datagram(&first, &remote, b"qualified RTC").await;
    assert!(pending.stats().frame_tx.datagram > 0);

    valid.store(false, Ordering::Release);
    assert_open_denied(&a, &first, &route).await;
    assert_eq!(at.active_associations(), 0);
    valid.store(true, Ordering::Release);
    assert_open_denied(&a, &first, &route).await;
    assert!(lease.retain(&first, &probe).is_err());
    peer.close();
    ab.await.unwrap();
    ba.await.unwrap();
    first.close(0u32.into(), b"fixture ended");
    remote.close(0u32.into(), b"fixture ended");
    let (later, later_remote) = pair(&a, &b).await;
    assert_open_denied(&a, &later, &route).await;
    deliver_datagram(&later, &later_remote, b"reconnected over IP").await;
    assert!(
        later
            .paths()
            .iter()
            .all(|path| path.remote_addr() != &route)
    );
    later.close(0u32.into(), b"fixture ended");
    later_remote.close(0u32.into(), b"fixture ended");
    second.close(0u32.into(), b"fixture ended");
    second_remote.close(0u32.into(), b"fixture ended");
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn pending_rtc_path_never_carries_stream_data_and_only_its_fresh_probe_can_retain_it() {
    let at = RtcTransport::new();
    let bt = RtcTransport::new();
    let a = endpoint(at.clone()).await;
    let b = endpoint(bt.clone()).await;
    let (client, server) = pair(&a, &b).await;
    let (other, other_server) = pair(&a, &b).await;
    let (mut send, mut reply) = client.open_bi().await.unwrap();
    send.write_all(b"zero").await.unwrap();
    let (mut response, mut incoming) = server.accept_bi().await.unwrap();
    let mut bytes = [0; 4];
    incoming.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"zero");
    response.write_all(b"zero").await.unwrap();
    reply.read_exact(&mut bytes).await.unwrap();

    let lease = at.reserve(&client, || true).unwrap();
    let peer = bt.reserve(&server, || true).unwrap();
    lease.set_remote(peer.local_addr()).unwrap();
    peer.set_remote(lease.local_addr()).unwrap();
    lease.activate().unwrap();
    peer.activate().unwrap();
    let ab = forward(lease.io(), peer.io());
    let ba = forward(peer.io(), lease.io());
    assert!(
        a.open_data_transport_path(&other, iroh::TransportAddr::Custom(peer.local_addr()))
            .await
            .is_err(),
        "another Ordinary M cannot inherit this association"
    );
    a.open_data_transport_path(&client, iroh::TransportAddr::Custom(peer.local_addr()))
        .await
        .unwrap();
    let (probe, remote_probe) = start_probes(&lease, &client, &peer, &server).await;
    assert!(
        lease.retain(&client, &remote_probe).is_err(),
        "the opposite local probe is not transferable"
    );
    assert!(
        lease.retain(&other, &probe).is_err(),
        "another M cannot use the original probe"
    );
    assert!(
        client
            .paths()
            .iter()
            .filter(|path| path.remote_addr().is_custom())
            .all(|path| !path.is_selected())
    );
    // Isolate loss of the previous carrier. The otherwise permitted QNT engine
    // can relearn the same loopback UDP address after Path::close().
    a.control_handle(&client)
        .test_limit_transport_paths(vec![iroh::TransportAddr::Custom(peer.local_addr())])
        .await
        .unwrap();
    b.control_handle(&server)
        .test_limit_transport_paths(vec![iroh::TransportAddr::Custom(lease.local_addr())])
        .await
        .unwrap();
    for path in client.paths().iter().filter(|path| path.is_ip()) {
        path.close().unwrap();
    }
    for path in server.paths().iter().filter(|path| path.is_ip()) {
        let _ = path.close();
    }
    send.write_all(b"next").await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), incoming.read_exact(&mut bytes))
            .await
            .is_err(),
        "pending RTC cannot be an ordinary-data fallback when all old paths close"
    );
    for path in client
        .paths()
        .iter()
        .filter(|path| path.remote_addr().is_custom())
    {
        assert_eq!(path.stats().frame_tx.stream, 0);
        assert_eq!(path.stats().frame_tx.datagram, 0);
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !probe.is_acknowledged().unwrap() || !remote_probe.is_acknowledged().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("path validation and ACK work while ordinary data is prohibited");
    lease.retain(&client, &probe).unwrap();
    peer.retain(&server, &remote_probe).unwrap();
    a.control_handle(&client)
        .retain_data_transport_path(peer.local_addr())
        .await
        .unwrap();
    b.control_handle(&server)
        .retain_data_transport_path(lease.local_addr())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), incoming.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        &bytes, b"next",
        "the original stream resumes only on the qualified path"
    );
    response.write_all(b"next").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), reply.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"next");
    assert!(
        other
            .paths()
            .iter()
            .all(|path| !path.remote_addr().is_custom())
    );
    let (later, later_server) = pair(&a, &b).await;
    assert!(
        later
            .paths()
            .iter()
            .all(|path| !path.remote_addr().is_custom()),
        "fresh M uses peer-wide bootstrap, never original RTC"
    );
    later.close(0u32.into(), b"fixture ended");
    later_server.close(0u32.into(), b"fixture ended");
    lease.close();
    peer.close();
    ab.abort();
    ba.abort();
    for connection in [&client, &server, &other, &other_server] {
        connection.close(0u32.into(), b"fixture ended");
    }
    tokio::join!(a.close(), b.close());
}

#[derive(Clone, Copy)]
enum RetireHeld {
    Resource,
    Qualification,
    OriginalClosed,
}
#[tokio::test]
async fn retiring_a_route_cancels_a_held_datagram_before_channel_capacity_returns() {
    held_datagram_retirement(RetireHeld::Resource).await;
}
#[tokio::test]
async fn qualification_change_wakes_a_backpressured_driver_without_capacity() {
    held_datagram_retirement(RetireHeld::Qualification).await;
}
#[tokio::test]
async fn original_member_close_wakes_a_backpressured_driver_without_capacity() {
    held_datagram_retirement(RetireHeld::OriginalClosed).await;
}
async fn held_datagram_retirement(trigger: RetireHeld) {
    let at = RtcTransport::new();
    let bt = RtcTransport::new();
    let a = endpoint(at.clone()).await;
    let b = endpoint(bt.clone()).await;
    let (client, server) = pair(&a, &b).await;
    let valid = Arc::new(AtomicBool::new(true));
    let current = valid.clone();
    let updates = n0_watcher::Watchable::new(0);
    let lease = at
        .reserve_with_updates(
            &client,
            move || current.load(Ordering::Acquire),
            updates.watch(),
        )
        .unwrap();
    let peer = bt.reserve(&server, || true).unwrap();
    lease.set_remote(peer.local_addr()).unwrap();
    peer.set_remote(lease.local_addr()).unwrap();
    lease.activate().unwrap();
    peer.activate().unwrap();
    a.open_data_transport_path(&client, iroh::TransportAddr::Custom(peer.local_addr()))
        .await
        .unwrap();
    let io = lease.io();
    // Capture a real authenticated QUIC path packet into the pump, then model
    // the channel's bounded send capacity while this packet is held outside IO.
    let packet = tokio::time::timeout(Duration::from_secs(1), poll_fn(|cx| io.poll_outbound(cx)))
        .await
        .unwrap()
        .unwrap();
    assert!(!packet.is_empty());
    let capacity = Arc::new(tokio::sync::Semaphore::new(0));
    let available = capacity.clone();
    let sent = Arc::new(AtomicBool::new(false));
    let observed = sent.clone();
    let task = tokio::spawn(async move {
        let _driver = io.pump_guard();
        io.while_active(async move {
            let _capacity = available.acquire().await.unwrap();
            assert!(!packet.is_empty());
            observed.store(true, Ordering::Release);
        })
        .await
    });
    tokio::task::yield_now().await;
    match trigger {
        RetireHeld::Resource => {
            at.set_resource_allowed(false);
            capacity.add_permits(1);
        }
        RetireHeld::Qualification => {
            valid.store(false, Ordering::Release);
            let _ = updates.set(1);
        }
        RetireHeld::OriginalClosed => {
            client.close(0u32.into(), b"original caller closed");
        }
    }
    let result = tokio::time::timeout(Duration::from_millis(100), task)
        .await
        .expect("retirement promptly wakes a backpressured pump")
        .unwrap();
    assert!(
        result.is_err(),
        "retirement takes priority even when capacity is also ready"
    );
    assert!(
        !sent.load(Ordering::Acquire),
        "held datagram cannot be sent after retirement"
    );
    assert_eq!(at.active_pumps(), 0);
    assert_eq!(lease.report().owned_pump_tasks, 0);
    assert!(!lease.report().active);
    assert_eq!(lease.report().tx_bytes + lease.report().rx_bytes, 0);
    if !matches!(trigger, RetireHeld::OriginalClosed) {
        assert!(
            client.close_reason().is_none(),
            "candidate retirement preserves the original approved carrier"
        );
    }
    client.close(0u32.into(), b"fixture ended");
    server.close(0u32.into(), b"fixture ended");
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn reserved_preparation_retirement_wakes_without_ready_or_pump_and_preserves_original_stream()
{
    for trigger in [
        RetireHeld::Resource,
        RetireHeld::Qualification,
        RetireHeld::OriginalClosed,
    ] {
        let at = RtcTransport::new();
        let bt = RtcTransport::new();
        let a = endpoint(at.clone()).await;
        let b = endpoint(bt.clone()).await;
        let (client, server) = pair(&a, &b).await;
        let (mut send, _) = client.open_bi().await.unwrap();
        send.write_all(b"before").await.unwrap();
        let (_, mut recv) = server.accept_bi().await.unwrap();
        let mut first = [0; 6];
        recv.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"before");
        let valid = Arc::new(AtomicBool::new(true));
        let current = valid.clone();
        let updates = n0_watcher::Watchable::new(0);
        let lease = at
            .reserve_with_updates(
                &client,
                move || current.load(Ordering::Acquire),
                updates.watch(),
            )
            .unwrap();
        let io = lease.io();
        let started = Arc::new(tokio::sync::Notify::new());
        let entered = started.clone();
        let task = tokio::spawn(async move {
            io.while_current(async move {
                entered.notify_one();
                std::future::pending::<()>().await;
            })
            .await
        });
        started.notified().await;
        assert!(!lease.report().active);
        assert_eq!(at.active_pumps(), 0);
        match trigger {
            RetireHeld::Resource => at.set_resource_allowed(false),
            RetireHeld::Qualification => {
                valid.store(false, Ordering::Release);
                let _ = updates.set(1);
            }
            RetireHeld::OriginalClosed => client.close(0u32.into(), b"original caller closed"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), task)
                .await
                .expect("Reserved retirement wakes preparation without channel readiness")
                .unwrap()
                .is_err()
        );
        if !matches!(trigger, RetireHeld::OriginalClosed) {
            assert!(client.close_reason().is_none());
            send.write_all(b"after").await.unwrap();
            let mut after = [0; 5];
            recv.read_exact(&mut after).await.unwrap();
            assert_eq!(&after, b"after");
        }
        drop(lease);
        client.close(0u32.into(), b"fixture ended");
        server.close(0u32.into(), b"fixture ended");
        tokio::join!(a.close(), b.close());
    }
}

#[tokio::test]
async fn full_rtc_queue_preserves_the_unsent_packet_while_udp_stream_keeps_progressing() {
    use miocube_native::{rtc_association::QUEUE_BYTES, rtc_transport::MAX_DATAGRAM};
    use std::task::{Context, Poll, Waker};

    let at = RtcTransport::new();
    let bt = RtcTransport::new();
    let bind = |transport: RtcTransport| async move {
        Endpoint::builder(presets::Minimal)
            .transport_config(
                iroh::endpoint::QuicTransportConfig::builder()
                    .initial_rtt(Duration::from_secs(1))
                    .build(),
            )
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap()
            .clear_relay_transports()
            .add_custom_transport(Arc::new(transport))
            .alpns(vec![ALPN.to_vec()])
            .restricted_application(admitted_ip::IpAdmission(vec![TRANSPORT_ID]))
            .bind()
            .await
            .unwrap()
    };
    let a = bind(at.clone()).await;
    let b = bind(bt.clone()).await;
    let (client, server) = pair(&a, &b).await;
    let stable = client.stable_id();
    let lease = at.reserve(&client, || true).unwrap();
    let peer = bt.reserve(&server, || true).unwrap();
    lease.set_remote(peer.local_addr()).unwrap();
    peer.set_remote(lease.local_addr()).unwrap();
    lease.activate().unwrap();
    peer.activate().unwrap();
    let ab = forward(lease.io(), peer.io());
    let ba = forward(peer.io(), lease.io());
    a.open_data_transport_path(&client, iroh::TransportAddr::Custom(peer.local_addr()))
        .await
        .unwrap();
    let initial = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(probe) = lease.start_probe(&client) {
                break probe;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !initial.is_acknowledged().unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(initial);
    ab.abort();
    let _ = ab.await;
    let io = lease.io();
    // Drain only the fixture's residual control packets, then fill the real
    // queue through the supported path-probe interface, without manufacturing
    // transport packets or exposing a constructor solely for this test.
    {
        let mut cx = Context::from_waker(Waker::noop());
        while let Poll::Ready(Ok(_)) = io.poll_outbound(&mut cx) {}
    }
    let before = io.report().sent_packets;
    let slots = (QUEUE_BYTES / MAX_DATAGRAM) as u64;
    tokio::time::timeout(Duration::from_secs(1), async {
        while io.report().sent_packets - before < slots {
            let _probe = lease.start_probe(&client).unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("real authenticated PINGs fill the bounded RTC queue");
    let queued = io.report();
    assert!(queued.tx_bytes > 0 && queued.tx_bytes <= QUEUE_BYTES);
    let _held_probe = lease.start_probe(&client).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        io.report().sent_packets,
        queued.sent_packets,
        "the next send really remains backpressured"
    );

    let (mut outgoing, mut response) = client.open_bi().await.unwrap();
    outgoing
        .write_all(b"healthy UDP before capacity")
        .await
        .unwrap();
    let (mut reply, mut incoming) =
        tokio::time::timeout(Duration::from_millis(250), server.accept_bi())
            .await
            .unwrap()
            .unwrap();
    let mut healthy = vec![0; b"healthy UDP before capacity".len()];
    tokio::time::timeout(
        Duration::from_millis(250),
        incoming.read_exact(&mut healthy),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(healthy, b"healthy UDP before capacity");

    // The fixture withholds these older PINGs. Capacity must immediately wake
    // the original pending packet, well before this path's initial RTT/PTO.
    for _ in 0..slots {
        assert!(!poll_fn(|cx| io.poll_outbound(cx)).await.unwrap().is_empty());
    }
    let packet = tokio::time::timeout(
        Duration::from_millis(250),
        poll_fn(|cx| io.poll_outbound(cx)),
    )
    .await
    .expect("the original authenticated path packet resumes on capacity, before its loss timeout")
    .unwrap();
    peer.io().receive(packet).unwrap();
    let ab = forward(lease.io(), peer.io());
    let (probe, remote_probe) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let (Ok(probe), Ok(remote_probe)) =
                (lease.start_probe(&client), peer.start_probe(&server))
            {
                break (probe, remote_probe);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !probe.is_acknowledged().unwrap() || !remote_probe.is_acknowledged().unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    lease.retain(&client, &probe).unwrap();
    peer.retain(&server, &remote_probe).unwrap();
    a.control_handle(&client)
        .retain_data_transport_path(peer.local_addr())
        .await
        .unwrap();
    b.control_handle(&server)
        .retain_data_transport_path(lease.local_addr())
        .await
        .unwrap();
    // Retaining a route grants eligibility; the healthy UDP path may still
    // win selection. Make the subsequent RTC delivery check explicit.
    a.control_handle(&client)
        .test_limit_transport_paths(vec![iroh::TransportAddr::Custom(peer.local_addr())])
        .await
        .unwrap();
    b.control_handle(&server)
        .test_limit_transport_paths(vec![iroh::TransportAddr::Custom(lease.local_addr())])
        .await
        .unwrap();
    for path in client.paths().iter().filter(|path| path.is_ip()) {
        path.close().unwrap();
    }
    for path in server.paths().iter().filter(|path| path.is_ip()) {
        let _ = path.close();
    }
    outgoing.write_all(b"same stream over RTC").await.unwrap();
    outgoing.finish().unwrap();
    reply.write_all(b"RTC reply").await.unwrap();
    reply.finish().unwrap();
    let (received, returned) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(incoming.read_to_end(1024), response.read_to_end(1024))
    })
    .await
    .unwrap();
    assert_eq!(received.unwrap(), b"same stream over RTC");
    assert_eq!(returned.unwrap(), b"RTC reply");
    assert_eq!(client.stable_id(), stable);
    assert!(
        client
            .paths()
            .iter()
            .filter(|path| path.remote_addr().is_custom())
            .any(|path| path.stats().frame_tx.stream > 0)
    );
    client.close(0u32.into(), b"fixture ended");
    server.close(0u32.into(), b"fixture ended");
    ab.abort();
    ba.abort();
    tokio::join!(a.close(), b.close());
}

const BLOCKED_CARRIER_ID: u64 = 0x626c6f636b6564;

#[derive(Clone, Debug)]
struct PendingCarrier(
    Arc<std::sync::atomic::AtomicUsize>,
    n0_watcher::Watchable<Vec<iroh_base::CustomAddr>>,
);

impl iroh::endpoint::transports::CustomTransport for PendingCarrier {
    fn bind(&self) -> std::io::Result<Box<dyn iroh::endpoint::transports::CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}
impl iroh::endpoint::transports::CustomEndpoint for PendingCarrier {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<iroh_base::CustomAddr>> {
        self.1.watch()
    }
    fn create_sender(&self) -> Arc<dyn iroh::endpoint::transports::CustomSender> {
        Arc::new(self.clone())
    }
    fn poll_recv(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        _bufs: &mut [std::io::IoSliceMut<'_>],
        _metas: &mut [noq_udp::RecvMeta],
        _infos: &mut [iroh::endpoint::transports::RecvInfo],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }
}
impl iroh::endpoint::transports::CustomSender for PendingCarrier {
    fn is_valid_send_addr(&self, addr: &iroh_base::CustomAddr) -> bool {
        addr.id() == BLOCKED_CARRIER_ID
    }
    fn poll_send(
        &self,
        _cx: &mut std::task::Context<'_>,
        _dst: &iroh_base::CustomAddr,
        _src: Option<&iroh_base::CustomAddr>,
        _transmit: &iroh::endpoint::transports::Transmit<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        std::task::Poll::Pending
    }
}

async fn udp_endpoint_with_optional_pending_carrier(
    carrier: Option<PendingCarrier>,
) -> iroh::endpoint::RestrictedEndpoint {
    let mut builder = Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .clear_relay_transports()
        .alpns(vec![ALPN.to_vec()]);
    if let Some(carrier) = carrier {
        builder = builder.add_custom_transport(Arc::new(carrier));
    }
    builder
        .restricted_application(admitted_ip::IpAdmission(vec![BLOCKED_CARRIER_ID]))
        .bind()
        .await
        .unwrap()
}

#[tokio::test]
async fn blocked_bootstrap_candidate_does_not_hold_the_same_peers_udp_connection() {
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let a = udp_endpoint_with_optional_pending_carrier(Some(PendingCarrier(
        polls.clone(),
        n0_watcher::Watchable::new(Vec::new()),
    )))
    .await;
    let b = udp_endpoint_with_optional_pending_carrier(None).await;
    let mut addrs: Vec<_> = b.addr().addrs.into_iter().collect();
    addrs.push(iroh::TransportAddr::Custom(
        iroh_base::CustomAddr::from_parts(BLOCKED_CARRIER_ID, &[1]),
    ));
    let target = iroh::EndpointAddr::new(b.id()).with_addrs(addrs);
    let (client, server) = tokio::time::timeout(Duration::from_secs(1), async {
        let (client, server) = tokio::join!(a.connect(target, ALPN), async {
            b.accept().await.unwrap().await
        });
        (client.unwrap(), server.unwrap())
    })
    .await
    .expect("a blocked candidate cannot hold AddConnection or the admitted UDP path");
    assert!(
        polls.load(Ordering::Relaxed) > 0,
        "the alternative really returned Pending"
    );
    let mut send = client.open_uni().await.unwrap();
    send.write_all(b"bootstrap alternative UDP").await.unwrap();
    send.finish().unwrap();
    let mut receive = server.accept_uni().await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), receive.read_to_end(1024))
            .await
            .unwrap()
            .unwrap(),
        b"bootstrap alternative UDP"
    );
    tokio::join!(a.close(), b.close());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn idle_custom_carrier_keeps_real_udp_gso_batches_and_exact_stream_delivery() {
    for idle_custom in [false, true] {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let carrier = idle_custom
            .then(|| PendingCarrier(polls.clone(), n0_watcher::Watchable::new(Vec::new())));
        let a = udp_endpoint_with_optional_pending_carrier(carrier.clone()).await;
        let b = udp_endpoint_with_optional_pending_carrier(carrier).await;
        let (client, server) = pair(&a, &b).await;
        let batches_before = a.metrics().socket.send_gso_batches.get();
        let datagrams_before = a.metrics().socket.send_gso_datagrams.get();
        let payload: Vec<_> = (0..256 * 1024).map(|n| (n % 251) as u8).collect();
        let expected = payload.clone();
        let (sent, received) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let mut send = client.open_uni().await.unwrap();
                    send.write_all(&payload).await.unwrap();
                    send.finish().unwrap();
                    send.stopped().await.unwrap()
                },
                async {
                    let mut receive = server.accept_uni().await.unwrap();
                    receive.read_to_end(expected.len()).await.unwrap()
                }
            )
        })
        .await
        .unwrap();
        assert_eq!(sent, None);
        assert_eq!(received, expected);
        assert_eq!(
            polls.load(Ordering::Relaxed),
            0,
            "the registered carrier stays idle"
        );
        let batches = a.metrics().socket.send_gso_batches.get() - batches_before;
        let datagrams = a.metrics().socket.send_gso_datagrams.get() - datagrams_before;
        assert!(
            batches > 0 && datagrams > batches,
            "idle_custom={idle_custom}: the physical UDP sender accepted multi-segment batches"
        );
        eprintln!(
            "UDP_GSO idle_custom={idle_custom} bytes={} gso_batches={batches} gso_datagrams={datagrams}",
            received.len()
        );
        tokio::join!(a.close(), b.close());
    }
}

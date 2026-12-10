//! Tests for multipath

use alloc::{boxed::Box, format, sync::Arc, vec, vec::Vec};
use core::{
    net::SocketAddr,
    num::{NonZeroU32, NonZeroUsize},
    time::Duration,
};
use std::dbg;

use assert_matches::assert_matches;
use testresult::TestResult;
use tracing::info;

use crate::connection::timer::{PathTimer, Timer};
use crate::{
    ClientConfig, ConnectionId, ConnectionIdGenerator, Endpoint, EndpointConfig, FourTuple,
    LOCAL_CID_COUNT, NetworkChangeHint, PathId, PathStatus, RandomConnectionIdGenerator,
    ServerConfig, Side::*, TransportConfig, cid_queue::CidQueue,
};
use crate::{
    ClosePathError, Dir, Event, PathAbandonReason, PathEvent, StreamAffinity, StreamEvent,
    TransportErrorCode, n0_nat_traversal,
};

use super::util::{
    ConnPair, ManyToManyRouting, Pair, SimpleFirewallRouting, client_config, min_opt,
    server_config, subscribe,
};

const MAX_PATHS: u32 = 3;

#[test]
fn non_zero_length_cids() {
    let _guard = subscribe();
    let multipath_transport_cfg = Arc::new(TransportConfig {
        max_concurrent_multipath_paths: NonZeroU32::new(3 as _),
        // Assume a low-latency connection so pacing doesn't interfere with the test
        initial_rtt: Duration::from_millis(10),
        ..TransportConfig::default()
    });
    let server_cfg = Arc::new(ServerConfig {
        transport: multipath_transport_cfg.clone(),
        ..server_config()
    });
    let server = Endpoint::new(Default::default(), Some(server_cfg), true);

    struct ZeroLenCidGenerator;

    impl ConnectionIdGenerator for ZeroLenCidGenerator {
        fn generate_cid(&mut self) -> ConnectionId {
            ConnectionId::new(&[])
        }

        fn cid_len(&self) -> usize {
            0
        }

        fn cid_lifetime(&self) -> Option<Duration> {
            None
        }
    }

    let mut ep_config = EndpointConfig::default();
    ep_config.cid_generator(Arc::new(|| Box::new(ZeroLenCidGenerator)));
    let client = Endpoint::new(Arc::new(ep_config), None, true);

    let mut pair = Pair::new_from_endpoint(client, server);
    let client_cfg = ClientConfig {
        transport: multipath_transport_cfg,
        ..client_config()
    };
    pair.begin_connect(client_cfg);
    pair.drive();
    let accept_err = pair
        .server
        .accepted
        .take()
        .expect("server didn't try connecting")
        .expect_err("server did not raise error for connection");
    match accept_err {
        crate::ConnectionError::TransportError(error) => {
            assert_eq!(error.code, TransportErrorCode::PROTOCOL_VIOLATION);
        }
        _ => panic!("Not a TransportError"),
    }
}

#[test]
fn path_acks() {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let stats = pair.stats(Client);
    assert!(stats.frame_rx.path_acks > 0);
    assert!(stats.frame_tx.path_acks > 0);
}

#[test]
fn path_status() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let prev_status = pair.set_path_status(Client, PathId::ZERO, PathStatus::Backup)?;
    assert_eq!(prev_status, PathStatus::Available);

    // Send the frame to the server
    pair.drive();

    assert_eq!(
        pair.remote_path_status(Server, PathId::ZERO),
        Some(PathStatus::Backup)
    );

    let client_stats = pair.stats(Client);
    assert_eq!(client_stats.frame_tx.path_status_available, 0);
    assert_eq!(client_stats.frame_tx.path_status_backup, 1);
    assert_eq!(client_stats.frame_rx.path_status_available, 0);
    assert_eq!(client_stats.frame_rx.path_status_backup, 0);

    let server_stats = pair.stats(Server);
    assert_eq!(server_stats.frame_tx.path_status_available, 0);
    assert_eq!(server_stats.frame_tx.path_status_backup, 0);
    assert_eq!(server_stats.frame_rx.path_status_available, 0);
    assert_eq!(server_stats.frame_rx.path_status_backup, 1);
    Ok(())
}

#[test]
fn path_status_explicit_initial_available_announces_once_and_is_idempotent() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // PathId::ZERO starts as Available locally, but has not been explicitly announced yet.
    // The first explicit set_path_status(Available) must transmit PATH_STATUS_AVAILABLE.
    let prev = pair.set_path_status(Client, PathId::ZERO, PathStatus::Available)?;
    assert_eq!(prev, PathStatus::Available);
    pair.drive();

    assert_eq!(
        pair.remote_path_status(Server, PathId::ZERO),
        Some(PathStatus::Available)
    );
    assert_eq!(pair.stats(Client).frame_tx.path_status_available, 1);
    assert_eq!(pair.stats(Server).frame_rx.path_status_available, 1);

    // Repeating set_path_status(Available) after announcement must be idempotent.
    let prev2 = pair.set_path_status(Client, PathId::ZERO, PathStatus::Available)?;
    assert_eq!(prev2, PathStatus::Available);
    pair.drive();
    assert_eq!(pair.stats(Client).frame_tx.path_status_available, 1);
    assert_eq!(pair.stats(Server).frame_rx.path_status_available, 1);
    Ok(())
}

#[test]
fn evicting_business_path_releases_bound_stream_to_healthy_path() -> TestResult {
    let _guard = subscribe();
    let (mut pair, alt_path) = backup_ack_pair();
    pair.set_path_status(Client, alt_path, PathStatus::Available)?;
    pair.set_path_status(Server, alt_path, PathStatus::Available)?;
    pair.drive();

    // Put both paths in business_paths, open two streams so the second binds onto alt_path.
    pair.conn_mut(Client)
        .set_business_paths(Some(PathId::ZERO), &[PathId::ZERO, alt_path]);
    let s1 = pair
        .conn_mut(Client)
        .streams()
        .open(Dir::Uni)
        .expect("open s1");
    let s2 = pair
        .conn_mut(Client)
        .streams()
        .open(Dir::Uni)
        .expect("open s2");
    pair.conn_mut(Client)
        .send_stream(s1)
        .write(b"first-stream")
        .unwrap();
    pair.conn_mut(Client)
        .send_stream(s2)
        .write(b"second-before-evict")
        .unwrap();
    pair.drive_client();

    // Evict alt_path from business_paths (e.g. degraded/backed off) and write more on s2.
    pair.conn_mut(Client)
        .set_business_paths(Some(PathId::ZERO), &[PathId::ZERO]);
    pair.conn_mut(Client)
        .send_stream(s2)
        .write(b"-after-evict")
        .unwrap();
    pair.conn_mut(Client).send_stream(s1).finish().unwrap();
    pair.conn_mut(Client).send_stream(s2).finish().unwrap();
    pair.drive();

    // Server must receive full data on both streams without s2 stalling on evicted alt_path.
    let mut received = Vec::new();
    while let Some(stream) = pair.conn_mut(Server).streams().accept(Dir::Uni) {
        let mut recv = pair.conn_mut(Server).recv_stream(stream);
        let mut chunks = recv.read(true).unwrap();
        let mut buf = Vec::new();
        while let Some(chunk) = chunks.next(usize::MAX).unwrap() {
            buf.extend_from_slice(&chunk.bytes);
        }
        chunks.finalize();
        received.push(buf);
    }
    received.sort();
    assert_eq!(
        received,
        vec![
            b"first-stream".to_vec(),
            b"second-before-evict-after-evict".to_vec()
        ]
    );
    Ok(())
}

#[test]
fn path_close_last_path() {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Closing the last path via the local API is not allowed.
    // Use Connection::close() to end the connection instead.
    assert_matches!(
        pair.close_path(Client, PathId::ZERO, 0u8.into()),
        Err(ClosePathError::LastOpenPath)
    );

    // Connection should still be alive
    assert!(!pair.is_closed(Client));
    assert!(!pair.is_closed(Server));
}

#[test]
fn cid_issued_multipath() {
    let _guard = subscribe();
    const ACTIVE_CID_LIMIT: u64 = CidQueue::LEN as _;
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let client_stats = pair.stats(Client);
    dbg!(&client_stats);

    // The client does not send NEW_CONNECTION_ID frames when multipath is enabled as they
    // are all sent after the handshake is completed.
    assert_eq!(client_stats.frame_tx.new_connection_id, 0);
    assert_eq!(
        client_stats.frame_tx.path_new_connection_id,
        MAX_PATHS as u64 * ACTIVE_CID_LIMIT
    );

    // The server sends NEW_CONNECTION_ID frames before the handshake is completed.
    // Multipath is only enabled *after* the handshake completes.  The first server-CID is
    // not issued but assigned by the client and changed by the server.
    assert_eq!(
        client_stats.frame_rx.new_connection_id,
        ACTIVE_CID_LIMIT - 1
    );
    assert_eq!(
        client_stats.frame_rx.path_new_connection_id,
        (MAX_PATHS - 1) as u64 * ACTIVE_CID_LIMIT
    );
}

#[test]
fn multipath_cid_rotation() {
    multipath_cid_rotation_with_limit(CidQueue::LEN as u32);
}

#[test]
fn reduced_cid_pool_rotation() {
    multipath_cid_rotation_with_limit(2);
}

fn multipath_cid_rotation_with_limit(limit: u32) {
    let _guard = subscribe();
    const CID_TIMEOUT: Duration = Duration::from_secs(2);

    let cid_generator_factory: fn() -> Box<dyn ConnectionIdGenerator> =
        || Box::new(*RandomConnectionIdGenerator::new(8).set_lifetime(CID_TIMEOUT));

    // Only test cid rotation on server side to have a clear output trace
    let mut builder = ConnPair::builder()
        .enable_multipath()
        .with_server_endpoint_cfg(EndpointConfig {
            connection_id_generator_factory: Arc::new(cid_generator_factory),
            ..Default::default()
        });
    builder
        .client_transport_cfg
        .active_connection_id_limit(limit);
    builder
        .server_transport_cfg
        .active_connection_id_limit(limit);
    let mut pair = builder.connect();

    let mut round: u64 = 1;
    let mut stop = pair.time;
    let end = pair.time + 5 * CID_TIMEOUT;

    let mut active_cid_num = limit as u64 + 1;
    active_cid_num = active_cid_num.min(LOCAL_CID_COUNT);
    let mut left_bound = 0;
    let mut right_bound = active_cid_num - 1;

    while pair.time < end {
        stop += CID_TIMEOUT;
        // Run a while until PushNewCID timer fires
        while pair.time < stop {
            if !pair.step()
                && let Some(time) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
            {
                pair.time = time;
            }
        }
        info!(
            "Checking active cid sequence range before {:?} seconds",
            round * CID_TIMEOUT.as_secs()
        );
        let _bound = (left_bound, right_bound);
        for path_id in 0..MAX_PATHS {
            assert_matches!(pair.conn(Server).active_local_path_cid_seq(path_id), _bound);
        }
        round += 1;
        left_bound += active_cid_num;
        right_bound += active_cid_num;
        pair.drive_server();
    }

    let stats = pair.stats(Server);

    // Server sends CIDs for PathId::ZERO before multipath is negotiated.
    assert_eq!(stats.frame_tx.new_connection_id, (limit - 1) as u64);

    // For the first batch the PathId::ZERO CIDs have already been sent.
    let initial_batch: u64 = (MAX_PATHS - 1) as u64 * limit as u64;
    // Each round expires all CIDs, so they all get re-issued.
    let each_round: u64 = MAX_PATHS as u64 * limit as u64;
    // The final round only pushes one set of CIDs with expires_before, the round is not run
    // to completion to wait for the expiry messages from the client.
    let final_round: u64 = MAX_PATHS as u64;
    let path_new_cids = initial_batch + (round - 2) * each_round + final_round;
    assert_eq!(stats.frame_tx.path_new_connection_id, path_new_cids);

    // We don't retire any CIDs before multipath is negotiated.
    assert_eq!(stats.frame_tx.retire_connection_id, 0);

    // Server expires the CID of the initial sent by the client.
    assert_eq!(stats.frame_tx.path_retire_connection_id, 1);

    // Client only sends CIDs after multipath is negotiated.
    assert_eq!(stats.frame_rx.new_connection_id, 0);

    // Client does not expire CIDs, only the initial set for all the paths.
    assert_eq!(
        stats.frame_rx.path_new_connection_id,
        MAX_PATHS as u64 * limit as u64
    );
    assert_eq!(stats.frame_rx.retire_connection_id, 0);

    // Test stops before last batch of retirements is sent.
    let path_retire_cids = MAX_PATHS as u64 * limit as u64 * (round - 2);
    assert_eq!(stats.frame_rx.path_retire_connection_id, path_retire_cids);
}

#[test]
fn reduced_cid_pool_preserves_eight_paths() -> TestResult {
    let _guard = subscribe();
    let mut builder = ConnPair::builder().enable_multipath();
    for config in [
        &mut builder.client_transport_cfg,
        &mut builder.server_transport_cfg,
    ] {
        config.max_concurrent_multipath_paths(8);
        config.active_connection_id_limit(2);
    }
    let mut pair = builder.connect();
    assert_eq!(pair.stats(Client).frame_tx.path_new_connection_id, 16);
    assert_eq!(pair.stats(Server).frame_tx.path_new_connection_id, 14);
    let server_addr = pair.routes.public_server_addr();
    for _ in 1..8 {
        pair.open_path(
            Client,
            FourTuple::from_remote(server_addr),
            PathStatus::Available,
        )?;
        pair.drive();
        assert!(!pair.is_closed(Client));
        assert!(!pair.is_closed(Server));
    }
    assert_eq!(pair.conn(Client).paths().len(), 8);
    assert_eq!(pair.conn(Server).paths().len(), 8);
    Ok(())
}

#[test]
fn issue_max_path_id() -> TestResult {
    let _guard = subscribe();

    // We enable multipath but initially do not allow any paths to be opened.
    // The client is allowed to create more paths immediately.
    let mut builder = ConnPair::builder().enable_multipath();
    builder
        .server_transport_cfg
        .max_concurrent_multipath_paths(1);
    let mut pair = builder.connect();

    pair.drive();
    info!("connected");

    // Server should only have sent NEW_CONNECTION_ID frames for now.
    let server_new_cids = CidQueue::LEN as u64 - 1;
    let mut server_path_new_cids = 0;
    let stats = pair.stats(Server);
    assert_eq!(stats.frame_tx.max_path_id, 0);
    assert_eq!(stats.frame_tx.new_connection_id, server_new_cids);
    assert_eq!(stats.frame_tx.path_new_connection_id, server_path_new_cids);

    // Client should have sent PATH_NEW_CONNECTION_ID frames for PathId::ZERO.
    let client_new_cids = 0;
    let mut client_path_new_cids = CidQueue::LEN as u64;
    assert_eq!(stats.frame_rx.new_connection_id, client_new_cids);
    assert_eq!(stats.frame_rx.path_new_connection_id, client_path_new_cids);

    // Server increases MAX_PATH_ID.
    pair.set_max_concurrent_paths(Server, MAX_PATHS)?;
    pair.drive();
    let stats = pair.stats(Server);

    // Server should have sent MAX_PATH_ID and new CIDs
    server_path_new_cids += (MAX_PATHS as u64 - 1) * CidQueue::LEN as u64;
    assert_eq!(stats.frame_tx.max_path_id, 1);
    assert_eq!(stats.frame_tx.new_connection_id, server_new_cids);
    assert_eq!(stats.frame_tx.path_new_connection_id, server_path_new_cids);

    // Client should have sent CIDs for new paths
    client_path_new_cids += (MAX_PATHS as u64 - 1) * CidQueue::LEN as u64;
    assert_eq!(stats.frame_rx.new_connection_id, client_new_cids);
    assert_eq!(stats.frame_rx.path_new_connection_id, client_path_new_cids);

    Ok(())
}

/// A copy of [`issue_max_path_id`], but reordering the `MAX_PATH_ID` frame
/// that's sent from the server to the client, so that some `NEW_CONNECTION_ID`
/// frames arrive with higher path IDs than the most recently received
/// `MAX_PATH_ID` frame on the client side.
#[test]
fn issue_max_path_id_reordered() -> TestResult {
    let _guard = subscribe();

    // We enable multipath but initially do not allow any paths to be opened.
    // The client is allowed to create more paths immediately.
    let mut builder = ConnPair::builder().enable_multipath();
    builder
        .server_transport_cfg
        .max_concurrent_multipath_paths(1);
    let mut pair = builder.connect();

    pair.drive();
    info!("connected");

    // Server should only have sent NEW_CONNECTION_ID frames for now.
    let server_new_cids = CidQueue::LEN as u64 - 1;
    let mut server_path_new_cids = 0;
    let stats = pair.stats(Server);
    assert_eq!(stats.frame_tx.max_path_id, 0);
    assert_eq!(stats.frame_tx.new_connection_id, server_new_cids);
    assert_eq!(stats.frame_tx.path_new_connection_id, server_path_new_cids);

    // Client should have sent PATH_NEW_CONNECTION_ID frames for PathId::ZERO.
    let client_new_cids = 0;
    let mut client_path_new_cids = CidQueue::LEN as u64;
    assert_eq!(stats.frame_rx.new_connection_id, client_new_cids);
    assert_eq!(stats.frame_rx.path_new_connection_id, client_path_new_cids);

    // Server increases MAX_PATH_ID, but we reorder the frame
    pair.set_max_concurrent_paths(Server, MAX_PATHS)?;
    pair.drive_server();
    // reorder the frames on the incoming side
    pair.reorder_inbound(Client);
    pair.drive();
    let stats = pair.stats(Server);

    // Server should have sent MAX_PATH_ID and new CIDs
    server_path_new_cids += (MAX_PATHS as u64 - 1) * CidQueue::LEN as u64;
    assert_eq!(stats.frame_tx.max_path_id, 1);
    assert_eq!(stats.frame_tx.new_connection_id, server_new_cids);
    assert_eq!(stats.frame_tx.path_new_connection_id, server_path_new_cids);

    // Client should have sent CIDs for new paths
    client_path_new_cids += (MAX_PATHS as u64 - 1) * CidQueue::LEN as u64;
    assert_eq!(stats.frame_rx.new_connection_id, client_new_cids);
    assert_eq!(stats.frame_rx.path_new_connection_id, client_path_new_cids);

    Ok(())
}

#[test]
fn open_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    Ok(())
}

#[test]
fn same_addresses_on_distinct_local_sockets_create_distinct_paths() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    pair.drive();
    let addresses = pair.network_path(Client, PathId::ZERO)?;
    let first_socket = crate::LocalSocketId::new(7);
    let second_socket = crate::LocalSocketId::new(8);
    let first_binding = addresses.with_local_socket(Some(first_socket));
    let second_binding = addresses.with_local_socket(Some(second_socket));
    let (first, reused) = pair.open_path_ensure(Client, first_binding, PathStatus::Backup)?;
    assert!(!reused);
    assert_eq!(
        pair.open_path_ensure(Client, first_binding, PathStatus::Backup)?,
        (first, true)
    );
    let (second, reused) = pair.open_path_ensure(Client, second_binding, PathStatus::Backup)?;
    assert!(!reused);
    assert_ne!(first, second);
    assert_ne!(first, PathId::ZERO);
    assert_eq!(pair.network_path(Client, first)?, first_binding);
    assert_eq!(pair.network_path(Client, second)?, second_binding);

    // Encoding each validation packet must retain its selected physical socket.
    // The ordinary test driver uses default sockets, so poll these explicitly.
    let now = pair.time;
    let mut seen = std::collections::HashSet::new();
    let mut buffer = Vec::new();
    for _ in 0..16 {
        buffer.clear();
        let Some(packet) = pair.conn_mut(Client).poll_transmit_with_socket(
            now,
            std::num::NonZeroUsize::MIN,
            &mut buffer,
        ) else {
            break;
        };
        if let Some(socket) = packet.local_socket_id() {
            assert_eq!(packet.transmit().src_ip, addresses.local_ip());
            assert_eq!(packet.transmit().destination, addresses.remote());
            seen.insert(socket);
        }
    }
    assert_eq!(seen, [first_socket, second_socket].into_iter().collect());
    Ok(())
}

#[test]
fn changed_receive_socket_cannot_hijack_existing_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    pair.drive();
    let path = PathId::ZERO;
    let (watermark, generation) = pair.conn_mut(Client).start_bound_path_probe(path)?;
    pair.drive();
    assert!(
        pair.conn(Client)
            .bound_path_probe_acknowledged(path, watermark, generation)?
    );
    let prior = pair.network_path(Client, path)?;
    assert_eq!(prior.local_socket_id(), None);

    // Deliver an authenticated stream packet with identical addresses but the
    // actual ingress socket changed. It must not move the existing QUIC PathId.
    let stream = pair.streams(Server).open(Dir::Uni).unwrap();
    pair.send_stream(Server, stream)
        .write(b"same session, new local socket")
        .unwrap();
    pair.send_stream(Server, stream).finish().unwrap();
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Server)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("stream packet");
    let socket = crate::LocalSocketId::new(9);
    let ingress = prior.with_local_socket(Some(socket));
    let mut response = Vec::new();
    let event = pair.client.endpoint.handle(
        now,
        ingress,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    );
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = event else {
        panic!("expected authenticated connection packet");
    };
    pair.conn_mut(Client).handle_event(event);
    assert_eq!(pair.network_path(Client, path)?, prior);
    assert!(
        pair.conn(Client)
            .bound_path_probe_acknowledged(path, watermark, generation)?
    );
    assert!(pair.streams(Client).accept(Dir::Uni).is_none());

    // The exact same authenticated packet must still work on the right socket:
    // rejecting the wrong socket must not consume its packet number or stream.
    let event = pair.client.endpoint.handle(
        now,
        prior,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    );
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = event else {
        panic!("expected original connection packet");
    };
    pair.conn_mut(Client).handle_event(event);
    assert_eq!(pair.streams(Client).accept(Dir::Uni), Some(stream));
    Ok(())
}

#[test]
fn peer_address_migration_invalidates_old_bound_probe() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    pair.drive();
    let path = PathId::ZERO;
    let (watermark, generation) = pair.conn_mut(Server).start_bound_path_probe(path)?;
    pair.drive();
    assert!(
        pair.conn(Server)
            .bound_path_probe_acknowledged(path, watermark, generation)?
    );
    let prior = pair.network_path(Server, path)?;
    assert_eq!(prior.local_socket_id(), None);

    // A real authenticated peer-address migration retains the local socket but
    // creates a new generation, invalidating the preceding probe proof.
    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, stream)
        .write(b"same session, new local socket")
        .unwrap();
    pair.send_stream(Client, stream).finish().unwrap();
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("stream packet");
    let moved_peer = std::net::SocketAddr::new(prior.remote().ip(), prior.remote().port() + 1);
    let ingress = FourTuple::new(moved_peer, prior.local_ip());
    let mut response = Vec::new();
    let event = pair.server.endpoint.handle(
        now,
        ingress,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    );
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = event else {
        panic!("expected authenticated connection packet");
    };
    pair.conn_mut(Server).handle_event(event);
    assert_eq!(pair.network_path(Server, path)?, ingress);
    assert!(
        pair.conn(Server)
            .bound_path_probe_acknowledged(path, watermark, generation)
            .is_err()
    );

    assert_eq!(
        pair.network_path(Server, path)?.local_socket_id(),
        prior.local_socket_id()
    );
    Ok(())
}

#[test]
fn open_path_key_update() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;

    // Do a key-update at the same time as opening the new path.
    pair.force_key_update(Client);

    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    Ok(())
}

/// Packet numbers are per path, so an old-key packet still in flight on one path can carry a
/// higher number than the first new-key packet on another. It must be decrypted with the previous
/// keys, not taken for a further key update and dropped.
#[test]
fn key_update_keeps_late_old_key_packets_on_another_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Number path 0's packets well past where the new path starts.
    for _ in 0..20 {
        pair.ping_path(Client, PathId::ZERO)?;
        pair.drive();
    }
    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == path_id
    );

    // An old-key packet on path 0, held back behind a new-key packet on the new path.
    pair.ping_path(Client, PathId::ZERO)?;
    let now = pair.time;
    pair.client.drive(now);
    pair.client.delay_outbound();
    pair.force_key_update(Client);
    pair.ping_path(Client, path_id)?;
    pair.client.drive(now);
    pair.client.finish_delay();
    pair.drive();

    assert_eq!(
        pair.path_stats(Client, PathId::ZERO).unwrap().lost_packets,
        0
    );
    assert_eq!(pair.path_stats(Client, path_id).unwrap().lost_packets, 0);
    Ok(())
}

/// Client starts opening a path but the server fails to validate the path
///
/// The client should receive an event closing the path.
#[test]
fn open_path_validation_fails_server_side() -> TestResult {
    let _guard = subscribe();
    let client_addr_two = "[::1:2]:1".parse()?;
    let server_addr_two = "[::2:2]:1".parse()?;
    let mut builder = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .with_routes(
            // server_addr_two can send to client_addr_two, but the reverse is broken.
            ManyToManyRouting::from_routes(
                [(Pair::CLIENT_ADDR, 0), (client_addr_two, 1)],
                [(Pair::SERVER_ADDR, 0), (server_addr_two, 0)],
            ),
        );
    builder
        .server_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(8)));
    builder
        .client_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(8)));
    let mut pair = builder.connect();

    // Open a path from ::1:2 to ::2:2. Client datagrams will arrive from ::1:2 which is not
    // allowed so they will be dropped.
    let network_path = FourTuple {
        local_socket: None,
        remote: server_addr_two,
        local_ip: Some(client_addr_two.ip()),
    };
    let path_id = pair.open_path(Client, network_path, PathStatus::Available)?;

    info!("client opens path, drive to just before idle");
    pair.drive();

    info!("manual keep-alive of PathId::ZERO");
    pair.ping_path(Client, PathId::ZERO)?;
    // Sent here, before the clock moves: `drive_until_timer` advances time before it
    // drives, so a queued keep-alive would otherwise go out at the deadline itself.
    pair.drive();

    info!("advancing time to past client path {path_id} idle");
    pair.drive_until_timer(Client, Timer::PerPath(path_id, PathTimer::PathIdle));
    // Deliver the abandonment to the server: the timer fires while driving the client, and
    // the loop drives the server before that packet arrives. Without this step the
    // `poll(Server)` check below would pass simply because the server never heard about it.
    pair.drive();

    // The client gave up first and timed out.
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned { id, reason: PathAbandonReason::TimedOut  }))
            if id == path_id
    );
    // The server sees a closed path being abandoned, never emits this to the application.
    assert_matches!(pair.poll(Server), None);
    Ok(())
}

/// Failed candidates that never reach the peer must not exhaust this connection's
/// lifetime path IDs. Their close handshake still runs on the surviving path.
#[test]
fn unreachable_candidates_do_not_exhaust_path_identifiers() -> TestResult {
    let _guard = subscribe();
    let client_direct = "[::1:2]:1".parse()?;
    let server_direct = "[::2:2]:1".parse()?;
    let mut builder = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .with_routes(ManyToManyRouting::simple_symmetric(
            [Pair::CLIENT_ADDR, client_direct],
            [Pair::SERVER_ADDR, server_direct],
        ));
    for transport in [
        &mut builder.client_transport_cfg,
        &mut builder.server_transport_cfg,
    ] {
        transport.default_path_max_idle_timeout(Some(Duration::from_secs(8)));
    }
    let mut pair = builder.connect();

    // Neither candidate address is in the routing table, so the server will
    // never create a PathState for either ID.
    let failed: Vec<_> = ["[::2:3]:1", "[::2:4]:1"]
        .into_iter()
        .map(|address| {
            pair.open_path(
                Client,
                FourTuple::from_remote(address.parse().unwrap()),
                PathStatus::Available,
            )
        })
        .collect::<Result<_, _>>()?;
    pair.drive();
    pair.ping_path(Client, PathId::ZERO)?;
    pair.drive();
    drive_until_paths_expire(&mut pair, &failed);

    let mut abandoned = Vec::new();
    let mut discarded = Vec::new();
    while let Some(event) = pair.poll(Client) {
        match event {
            Event::Path(PathEvent::Abandoned { id, .. }) => abandoned.push(id),
            Event::Path(PathEvent::Discarded { id, .. }) => discarded.push(id),
            event => panic!("unexpected client event: {event:?}"),
        }
    }
    assert_eq!(abandoned, failed);
    assert_matches!(pair.poll(Server), None);

    // This is the same connection: the original path remains usable while the
    // now-reachable candidate gets a fresh ID, rather than reusing failed IDs.
    let direct = pair.open_path(
        Client,
        FourTuple {
            local_socket: None,
            local_ip: Some(client_direct.ip()),
            remote: server_direct,
        },
        PathStatus::Available,
    )?;
    assert!(failed.iter().all(|id| direct > *id));
    pair.drive();
    assert_matches!(pair.poll(Client), Some(Event::Path(PathEvent::Established { id })) if id == direct);
    assert_matches!(pair.poll(Server), Some(Event::Path(PathEvent::Established { id })) if id == direct);
    assert_eq!(discarded, failed);
    assert!(pair.paths(Client).contains(&PathId::ZERO));
    assert!(pair.paths(Server).contains(&PathId::ZERO));

    for side in [Client, Server] {
        pair.set_path_status(side, PathId::ZERO, PathStatus::Backup)?;
    }
    pair.drive();
    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    const MESSAGE: &[u8] = b"business after unreachable candidates";
    pair.send_stream(Client, stream).write(MESSAGE)?;
    pair.send_stream(Client, stream).finish()?;
    pair.drive();
    assert_matches!(pair.streams(Server).accept(Dir::Uni), Some(id) if id == stream);
    let mut received = pair.recv_stream(Server, stream);
    let mut chunks = received.read(false)?;
    assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MESSAGE);
    let _ = chunks.finalize();
    assert!(pair.path_stats(Client, direct).unwrap().frame_tx.stream > 0);
    assert!(!pair.is_closed(Client));
    assert!(!pair.is_closed(Server));
    Ok(())
}

fn drive_until_paths_expire(pair: &mut ConnPair, candidates: &[PathId]) {
    // An unrelated timer (such as key discard) may fire before candidate expiry.
    while candidates
        .iter()
        .any(|&id| pair.path_status(Client, id).is_ok())
    {
        assert!(pair.path_status(Client, PathId::ZERO).is_ok());
        assert!(pair.advance_time(), "candidate has a pending timeout");
        pair.drive();
    }
}

#[test]
fn duplicate_abandon_of_unopened_path_replenishes_credit_once() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let server = pair.routes.public_server_addr();
    let abandoned = pair.open_path(
        Client,
        FourTuple::from_remote(server),
        PathStatus::Available,
    )?;
    // Close before sending its first probe: only the close frame on path 0
    // reaches the peer, which has never created this path.
    pair.close_path(Client, abandoned, 0u8.into())?;
    pair.drive();
    assert_matches!(pair.poll(Server), None);
    let before = pair.stats(Server);

    // New packets carrying the same close frame exercise protocol duplicate
    // handling, rather than the packet-number duplicate filter.
    for _ in 0..2 {
        pair.conn_mut(Client).queue_path_abandon(abandoned);
        pair.drive();
    }
    let after = pair.stats(Server);
    assert_eq!(
        after.frame_rx.path_abandon,
        before.frame_rx.path_abandon + 2
    );
    assert_eq!(after.frame_tx.path_abandon, before.frame_tx.path_abandon);
    assert_eq!(after.frame_tx.max_path_id, before.frame_tx.max_path_id);
    assert_matches!(pair.poll(Server), None);

    // One abandoned path permits one replacement, not another replacement
    // for every repeated close frame.
    for _ in 0..MAX_PATHS - 1 {
        pair.open_path(
            Client,
            FourTuple::from_remote(server),
            PathStatus::Available,
        )?;
    }
    assert_matches!(
        pair.open_path(
            Client,
            FourTuple::from_remote(server),
            PathStatus::Available
        ),
        Err(crate::PathError::MaxPathIdReached)
    );
    Ok(())
}

#[test]
fn path_abandon_above_advertised_limit_is_rejected() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    // Initial IDs are 0..MAX_PATHS; no MAX_PATH_ID has raised that limit.
    pair.conn_mut(Client)
        .queue_path_abandon(PathId::from(MAX_PATHS));
    pair.drive();
    assert_matches!(
        pair.poll(Server),
        Some(Event::ConnectionLost {
            reason: crate::ConnectionError::TransportError(error)
        }) if error.code == TransportErrorCode::PROTOCOL_VIOLATION
    );
    assert_eq!(pair.stats(Server).frame_tx.max_path_id, 0);
    assert_eq!(pair.stats(Server).frame_tx.path_abandon, 0);
    Ok(())
}

/// client starts opening a path but the client fails to validate the path
///
/// The server should receive an event close the path
#[test]
fn open_path_validation_fails_client_side() -> TestResult {
    let _guard = subscribe();
    let client_addr_two = "[::1:2]:1".parse()?;
    let server_addr_two = "[::2:2]:1".parse()?;
    let mut builder = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .with_routes(
            // client_addr_two can send to server_addr_two, but the reverse is broken.
            ManyToManyRouting::from_routes(
                [(Pair::CLIENT_ADDR, 0), (client_addr_two, 0)],
                [(Pair::SERVER_ADDR, 0), (server_addr_two, 1)],
            ),
        );
    builder
        .server_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(30)));
    builder
        .client_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(30)));
    let mut pair = builder.connect();

    // Open a path from ::1:2 to ::2:2. Client datagrams can be routed. Server datagrams
    // will arrive at ::1:2 from ::2:2, but only ::2:1 is allowed to send to ::1:2, so
    // server datagrams will be dropped.
    let network_path = FourTuple {
        local_socket: None,
        remote: server_addr_two,
        local_ip: None,
    };
    let path_id = pair.open_path(Client, network_path, PathStatus::Available)?;

    info!("client opens path, drive to just before idle");
    pair.drive();

    info!("manual keep-alive of PathId::ZERO");
    pair.ping_path(Client, PathId::ZERO)?;

    info!("drive past new path idle");
    pair.drive();

    // The client gave up first and timed out.
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned { id, reason: PathAbandonReason::TimedOut  }))
            if id == path_id
    );
    // Server would also fail to validate, but the client already abandoned.
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::RemoteAbandoned { .. }
        }))
        if id == path_id
    );
    Ok(())
}

/// Client opens a path, then abandons, then calls open_path_ensure.
///
/// In the end there should be an open path.
#[test]
fn open_path_ensure_after_abandon() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let mut second_client_addr = pair.routes.as_basic().client_addr;
    let mut second_server_addr = pair.routes.as_basic().server_addr;
    second_client_addr.set_port(second_client_addr.port() + 1);
    second_server_addr.set_port(second_server_addr.port() + 1);
    pair.routes = ManyToManyRouting::simple_symmetric(
        [pair.routes.as_basic().client_addr, second_client_addr],
        [pair.routes.as_basic().server_addr, second_server_addr],
    )
    .into();

    let second_path = FourTuple {
        local_socket: None,
        local_ip: Some(second_client_addr.ip()),
        remote: second_server_addr,
    };

    info!("opening path 1");
    let path_id = pair.open_path(Client, second_path, PathStatus::Available)?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    info!("closing path {path_id}");
    pair.close_path(Client, path_id, 0u8.into())?;
    pair.drive();

    // The path should be closed:
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::ApplicationClosed { error_code }
        }))
            if id == path_id && error_code == 0u8.into()
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::RemoteAbandoned { error_code }
        }))
            if id == path_id && error_code == 0u8.into()
    );

    pair.drive();

    // The path should be discarded:
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Discarded { id, .. })) if id == path_id
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Discarded { id, .. })) if id == path_id
    );

    info!("opening path 2");
    let (path_id, existed) = pair.open_path_ensure(Client, second_path, PathStatus::Available)?;
    pair.drive();

    assert!(!existed);

    // The path should have been opened:
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    Ok(())
}

#[test]
fn close_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    assert_ne!(path_id, PathId::ZERO);

    let stats0 = pair.stats(Client);
    assert_eq!(stats0.frame_tx.path_abandon, 0);
    assert_eq!(stats0.frame_rx.path_abandon, 0);
    assert_eq!(stats0.frame_tx.max_path_id, 0);
    assert_eq!(stats0.frame_rx.max_path_id, 0);

    info!("closing path 0");
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();

    let stats1 = pair.stats(Client);
    assert_eq!(stats1.frame_tx.path_abandon, 1);
    assert_eq!(stats1.frame_rx.path_abandon, 1);
    assert_eq!(stats1.frame_tx.max_path_id, 1);
    assert_eq!(stats1.frame_rx.max_path_id, 1);
    assert!(stats1.frame_tx.path_new_connection_id > stats0.frame_tx.path_new_connection_id);
    assert!(stats1.frame_rx.path_new_connection_id > stats0.frame_rx.path_new_connection_id);
    Ok(())
}

/// Regression: We never emit [`PathEvent::Established`] after [`PathEvent::Abandoned`].
///
/// It may happen that a PATH_RESPONSE validating a path is received after a
/// PATH_ABANDON (due to reordering or the different path latencies). We used to
/// emit a [`PathEvent::Establish`] *after* [`PathEvent::Abandoned`], which makes
/// no sense. This was fixed, and this test ensures that this doesn't happen again.
#[test]
fn no_establish_after_abandon() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    assert_ne!(path_id, PathId::ZERO);

    // Client sends PATH_CHALLENGE
    pair.drive_client();
    pair.advance_time();
    // Server receives PATH_CHALLENGE and replies with PATH_RESPONSE and its
    // own PATH_CHALLENGE. Server has *not* validated the path yet.
    pair.drive_server();
    pair.advance_time();
    // Client receives PATH_RESPONSE and PATH_CHALLENGE. It has now validated
    // the path, and sends a PATH_RESPONSE. We hold back the packet containing
    // the PATH_RESPONSE.
    pair.drive_client();
    let withheld: Vec<_> = pair.server.inbound.drain().collect();
    assert!(
        !withheld.is_empty(),
        "expected the client's PATH_RESPONSE to be in flight"
    );

    // Now abandon the path on the client and deliver the PATH_ABANDON frame to
    // the server.
    pair.close_path(Client, path_id, 0u8.into())?;
    pair.advance_time();
    pair.drive_client();
    pair.drive_server();

    // Now deliver the withheld PATH_RESPONSE. It validates the *already
    // abandoned* path.
    let now = pair.time;
    for (_, pkt) in withheld {
        pair.server.inbound.push(now, pkt);
    }
    pair.advance_time();
    pair.drive_client();
    pair.drive_server();

    // On the client, we get Established and then Abandoned
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id }))
        if id == path_id
    );
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::ApplicationClosed { .. }
        }))
        if id == path_id
    );
    assert_matches!(pair.poll(Client), None);

    // Server only gets a PathEvent::Abandoned. This is the actual regression test:
    // Before the fix, we would get a PathEvent::Established after Abandoned.
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::RemoteAbandoned { .. }
        }))
        if id == path_id
    );
    assert_matches!(pair.poll(Server), None);

    Ok(())
}

#[test]
fn close_last_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    assert_ne!(path_id, PathId::ZERO);

    info!("client closes path 0");
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;

    info!("server closes path 1");
    pair.close_path(Server, PathId(1), 0u8.into())?;

    pair.drive();

    assert!(pair.is_closed(Server));
    assert!(pair.is_closed(Client));
    Ok(())
}

#[test]
fn per_path_observed_address() -> TestResult {
    let _guard = subscribe();
    // create the endpoint pair with both address discovery and multipath enabled
    let transport_cfg = TransportConfig {
        max_concurrent_multipath_paths: NonZeroU32::new(MAX_PATHS),
        address_discovery_role: crate::address_discovery::Role::both(),
        ..TransportConfig::default()
    };
    let (mut pair, client_events, _server_events) = ConnPair::builder()
        .with_transport_cfg(transport_cfg)
        .lax_connect();

    info!("connected");
    pair.drive();

    let first_addr = pair.routes.as_basic().client_addr;
    let first_server_addr = pair.routes.as_basic().server_addr;
    let mut second_client_addr = first_addr;
    let mut second_server_addr = first_server_addr;
    second_client_addr.set_port(second_client_addr.port() + 1);
    second_server_addr.set_port(second_server_addr.port() + 1);
    pair.routes = ManyToManyRouting::simple_symmetric(
        [first_addr, second_client_addr],
        [first_server_addr, second_server_addr],
    )
    .into();

    let second_path = FourTuple {
        local_socket: None,
        local_ip: Some(second_client_addr.ip()),
        remote: second_server_addr,
    };
    let path_id = pair.open_path(Client, second_path, PathStatus::Available)?;
    pair.drive();

    let mut found_first = false;
    let mut found_second = false;
    let post_connect_events = core::iter::from_fn(|| pair.poll(Client));
    for event in client_events.into_iter().chain(post_connect_events) {
        if let Event::Path(PathEvent::ObservedAddr { id, addr }) = event {
            if id == PathId::ZERO && addr == first_addr {
                found_first = true;
            } else if id == path_id && addr == second_client_addr {
                found_second = true;
            }
        }
    }
    assert!(found_first);
    assert!(found_second);

    Ok(())
}

#[test]
fn mtud_on_two_paths() -> TestResult {
    let _guard = subscribe();

    let mut builder = ConnPair::builder()
        .with_mtu(1200) // Start with a small MTU
        .enable_multipath();
    builder.server_transport_cfg.max_idle_timeout = None;
    builder.client_transport_cfg.max_idle_timeout = None;
    let mut pair = builder.connect();

    assert_eq!(pair.conn(Client).path_mtu(PathId::ZERO), 1200);

    // Open a 2nd path.
    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    // Ensure the path opened correctly.
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );

    // MTU should be 1200 for both paths.
    assert_eq!(pair.conn(Client).path_mtu(PathId::ZERO), 1200);
    assert_eq!(pair.conn(Client).path_mtu(path_id), 1200);

    // The default MtuDiscoveryConfig::upper_bound is 1452, the default
    // MtuDiscoveryConfig::interval is 600s.
    pair.mtu = 1452;
    pair.time += Duration::from_secs(600);
    info!("Bumping MTU to: {}", pair.mtu);
    pair.drive();

    info!("MTU Path 0: {}", pair.conn(Client).path_mtu(PathId::ZERO));
    info!(
        "MTU Path {}: {}",
        path_id,
        pair.conn(Client).path_mtu(path_id)
    );

    // Both paths should have found the new MTU.
    assert_eq!(pair.conn(Client).path_mtu(PathId::ZERO), 1452);
    assert_eq!(pair.conn(Client).path_mtu(path_id), 1452);
    Ok(())
}

/// Closing a path locally may be rejected if this leaves the endpoint without validated paths. For
/// paths closed by the remote, however, a `PATH_ABANDON` frame must be accepted. In
/// particular, it should not kill the connection.
///
/// This is a regression test.
#[test]
fn remote_can_close_last_validated_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    pair.routes.as_basic_mut().passive_migration(Client);
    let route = FourTuple {
        local_socket: None,
        remote: pair.routes.public_server_addr(),
        local_ip: None,
    };
    pair.open_path(Client, route, PathStatus::Available)?;
    pair.drive_client();
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();

    // Neither side of the connection should error on close
    let mut close = None;
    for side in [Client, Server] {
        while let Some(event) = pair.poll(side) {
            if let Event::ConnectionLost { reason } = event {
                close = Some(reason);
            }
        }
        assert_eq!(close, None);
    }

    Ok(())
}

/// With multipath and hint=None, the client defaults to non-recoverable: the old path is closed
/// with PATH_UNSTABLE_OR_POOR and a new path is opened. Data still flows on the new path.
#[test]
fn network_change_multipath_no_hint_replaces_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Simulate a passive migration + network change with no hint
    pair.routes.as_basic_mut().passive_migration(Client);
    pair.handle_network_change(Client, None);

    pair.drive();

    // A new path should be opened and the old one should be closed
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned {
            id: PathId(0),
            reason: PathAbandonReason::UnusableAfterNetworkChange
        }))
    );
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id: PathId(1) }))
    );

    // The server sees the old path closed with PATH_UNSTABLE_OR_POOR
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned {
            id: PathId::ZERO,
            reason: PathAbandonReason::RemoteAbandoned { error_code }
        }))
        if error_code == TransportErrorCode::PATH_UNSTABLE_OR_POOR.into()
    );
    // And then sees the new path
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id: PathId(1) }))
    );
    // Both client and server see the old path as discarded
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Discarded {
            id: PathId::ZERO,
            ..
        }))
    );
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Discarded {
            id: PathId::ZERO,
            ..
        }))
    );

    // Data should flow on the new path
    let s = pair.streams(Client).open(Dir::Uni).unwrap();
    const MSG: &[u8] = b"after network change";
    pair.send_stream(Client, s).write(MSG).unwrap();
    pair.send_stream(Client, s).finish().unwrap();
    pair.drive();

    assert_matches!(
        pair.poll(Server),
        Some(Event::Stream(StreamEvent::Opened { dir: Dir::Uni }))
    );
    assert_matches!(pair.streams(Server).accept(Dir::Uni), Some(stream) if stream == s);
    let mut recv = pair.recv_stream(Server, s);
    let mut chunks = recv.read(false).unwrap();
    assert_matches!(
        chunks.next(usize::MAX),
        Ok(Some(chunk)) if chunk.bytes == MSG
    );
    let _ = chunks.finalize();

    Ok(())
}

/// With two paths open and a selective hint, only the non-recoverable path gets replaced.
/// The recoverable path is kept and pinged for liveness.
#[test]
fn network_change_selective_hint() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open a second path
    let server_addr = pair.routes.public_server_addr();
    let second_path = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );

    // A hint that says PathId::ZERO is recoverable but the second path is not
    #[derive(Debug)]
    struct SelectiveHint(PathId);
    impl NetworkChangeHint for SelectiveHint {
        fn is_path_recoverable(&self, path_id: PathId, _network_path: FourTuple) -> bool {
            path_id == self.0
        }
    }
    let hint = SelectiveHint(PathId::ZERO);

    pair.routes.as_basic_mut().passive_migration(Client);
    pair.handle_network_change(Client, Some(&hint));

    pair.drive();

    // The second path (non-recoverable) should be replaced: a new path opens
    // PathId::ZERO (recoverable) should stay open (no Closed event for it)
    let mut client_events = Vec::new();
    while let Some(event) = pair.poll(Client) {
        client_events.push(event);
    }

    // There should be an Opened event for the replacement path
    assert!(
        client_events
            .iter()
            .any(|e| matches!(e, Event::Path(PathEvent::Established { .. }))),
        "expected an Opened event for the replacement path, got: {client_events:?}"
    );
    // PathId::ZERO should NOT have been closed
    assert!(
        !client_events.iter().any(|e| matches!(
            e,
            Event::Path(PathEvent::Discarded {
                id: PathId::ZERO,
                ..
            })
        )),
        "PathId::ZERO should not have been closed: {client_events:?}"
    );

    Ok(())
}

/// Server-side network change with two paths and a selective hint.
///
/// The non-recoverable path is abandoned, leaving only the recoverable one.
#[test]
fn network_change_server_two_paths_selective_hint() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open a second path from the client side.
    let server_addr = pair.routes.public_server_addr();
    let second_path = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );

    // Hint: The provided PathId is recoverable, others are not.
    #[derive(Debug)]
    struct SelectiveHint(PathId);
    impl NetworkChangeHint for SelectiveHint {
        fn is_path_recoverable(&self, path_id: PathId, _network_path: FourTuple) -> bool {
            path_id == self.0
        }
    }

    // Signal network change without actually changing the server's local address. This
    // means the client will not see an actual network change and keep accepting the packets
    // from the server. If the server's address would change it would discard the server's
    // packets since the server may not migrate.
    pair.handle_network_change(Server, Some(&SelectiveHint(second_path)));

    pair.drive();

    // The non-recoverable path is abandoned on the server. No replacement opens because
    // servers cannot call open_path.
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned {
            id,
            reason: PathAbandonReason::UnusableAfterNetworkChange,
        })) if id == PathId::ZERO
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Discarded { id, .. })) if id == PathId::ZERO
    );
    assert_matches!(pair.poll(Server), None);

    // The client sees PathId::ZERO abandoned by the remote, then discards it.
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned {
            id: PathId::ZERO,
            reason: PathAbandonReason::RemoteAbandoned { .. },
        }))
    );
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Discarded {
            id: PathId::ZERO,
            ..
        }))
    );
    assert_matches!(pair.poll(Client), None);

    Ok(())
}

/// Server-side network change with a single path and a non-recoverable hint.
///
/// The path cannot be closed because it is the last one.
#[test]
fn network_change_server_single_path_non_recoverable_falls_back() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Hint that says all paths are non-recoverable
    #[derive(Debug)]
    struct NonRecoverableHint;
    impl NetworkChangeHint for NonRecoverableHint {
        fn is_path_recoverable(&self, _path_id: PathId, _network_path: FourTuple) -> bool {
            false
        }
    }

    // Signal network change without actually changing the server's local address. This
    // means the client will not see an actual network change and keep accepting the packets
    // from the server. If the server's address would change it would discard the server's
    // packets since the server may not migrate.
    pair.handle_network_change(Server, Some(&NonRecoverableHint));
    pair.drive();

    // The path should NOT be abandoned. The last open path cannot be closed.
    assert_matches!(pair.poll(Server), None);
    assert_matches!(pair.poll(Client), None);

    Ok(())
}

/// Server-side network change with no hint defaults to recoverable. Both paths stay open.
#[test]
fn network_change_server_no_hint_recovers() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open a second path from the client side.
    let server_addr = pair.routes.public_server_addr();
    let second_path = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id })) if id == second_path
    );

    // Signal network change without actually changing the server's local address. This
    // means the client will not see an actual network change and keep accepting the packets
    // from the server. If the server's address would change it would discard the server's
    // packets since the server may not migrate.
    pair.handle_network_change(Server, None);
    pair.drive();

    // No path events: the server defaults to recoverable when no hint is provided.
    // Neither path should be abandoned.
    assert_matches!(pair.poll(Server), None);
    assert_matches!(pair.poll(Client), None);

    Ok(())
}

/// Checks that the deadline given before a path fails to be considered open start only when the
/// first packet is sent.
///
/// This is a regression test. See <https://github.com/n0-computer/noq/issues/435>
#[test]
fn path_open_deadline_is_set_on_send() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;

    // Fast-forward time well past 3×PTO without letting any transmit happen on the new
    // path.
    let far_future = pair.time + Duration::from_secs(5);
    pair.handle_timeout(Client, far_future);

    assert!(
        pair.poll(Client).is_none(),
        "path was abandoned before any challenge was sent (issue #456)"
    );

    // Now let the challenge be sent and the path to be opened.
    pair.time = far_future;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == path_id,
        "path should open successfully after the challenge is sent"
    );

    Ok(())
}

#[test]
fn path_scheduling_path_status() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    info!("Setting Path 0 to PathStatus::Backup");
    let prev_status = pair.set_path_status(Client, PathId::ZERO, PathStatus::Backup)?;
    assert_eq!(prev_status, PathStatus::Available);

    // Send the frame to the server
    pair.drive();

    assert_eq!(
        pair.remote_path_status(Server, PathId::ZERO),
        Some(PathStatus::Backup)
    );

    info!("Opening Path 1 with PathStatus::Available");
    let server_addr = pair.routes.public_server_addr();
    let path_1 = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    let stats_path0_t0 = pair.conn_mut(Client).path_stats(PathId::ZERO).unwrap();
    let stats_path1_t0 = pair.conn_mut(Client).path_stats(path_1).unwrap();

    info!("Sending STREAM frame");
    let s = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, s).write(b"hello").unwrap();
    pair.drive();

    let stats_path0_t1 = pair.conn_mut(Client).path_stats(PathId::ZERO).unwrap();
    let stats_path1_t1 = pair.conn_mut(Client).path_stats(path_1).unwrap();

    info!("assert");
    assert!((stats_path0_t1.udp_tx.datagrams - stats_path0_t0.udp_tx.datagrams) == 0);
    assert!((stats_path1_t1.udp_tx.datagrams - stats_path1_t0.udp_tx.datagrams) > 0);

    Ok(())
}

#[test]
fn stream_affinity_overrides_backup_status() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let available = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let backup = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == backup
    );

    let ordinary = pair.streams(Client).open(Dir::Uni).unwrap();
    let pinned = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, pinned)
        .set_affinity(StreamAffinity::Sticky(backup))?;

    // Send separately so each path's STREAM counter identifies the stream it carried.
    for (stream, expected_path, other_path) in
        [(ordinary, available, backup), (pinned, backup, available)]
    {
        let expected_before = pair
            .path_stats(Client, expected_path)
            .unwrap()
            .frame_tx
            .stream;
        let other_before = pair.path_stats(Client, other_path).unwrap().frame_tx.stream;

        const MSG: &[u8] = b"stream affinity";
        pair.send_stream(Client, stream).write(MSG)?;
        pair.send_stream(Client, stream).finish()?;
        pair.drive();

        assert_eq!(
            pair.path_stats(Client, expected_path)
                .unwrap()
                .frame_tx
                .stream,
            expected_before + 1,
            "stream {stream} should use path {expected_path}"
        );
        assert_eq!(
            pair.path_stats(Client, other_path).unwrap().frame_tx.stream,
            other_before,
            "stream {stream} should not use path {other_path}"
        );
        assert_eq!(pair.conn(Client).path_status(backup)?, PathStatus::Backup);

        assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
        let mut recv = pair.recv_stream(Server, stream);
        let mut chunks = recv.read(true)?;
        assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MSG);
        assert_matches!(chunks.next(usize::MAX), Ok(None));
        let _ = chunks.finalize();
    }

    Ok(())
}

#[test]
fn stream_affinity_selects_second_available_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let first = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let second = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    assert!(second > first);
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == second
    );

    // First establish the default choice, then override it for another stream.
    for (affinity, expected_path, other_path) in [
        (StreamAffinity::Any, first, second),
        (StreamAffinity::Sticky(second), second, first),
    ] {
        let expected_before = pair
            .path_stats(Client, expected_path)
            .unwrap()
            .frame_tx
            .stream;
        let other_before = pair.path_stats(Client, other_path).unwrap().frame_tx.stream;

        let stream = pair.streams(Client).open(Dir::Uni).unwrap();
        pair.send_stream(Client, stream).set_affinity(affinity)?;
        const MSG: &[u8] = b"choose the second available path";
        pair.send_stream(Client, stream).write(MSG)?;
        pair.send_stream(Client, stream).finish()?;
        pair.drive();

        assert_eq!(
            pair.path_stats(Client, expected_path)
                .unwrap()
                .frame_tx
                .stream,
            expected_before + 1,
            "stream {stream} should use path {expected_path}"
        );
        assert_eq!(
            pair.path_stats(Client, other_path).unwrap().frame_tx.stream,
            other_before,
            "stream {stream} should not use path {other_path}"
        );
        for path in [first, second] {
            assert_eq!(pair.conn(Client).path_status(path)?, PathStatus::Available);
        }

        assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
        let mut recv = pair.recv_stream(Server, stream);
        let mut chunks = recv.read(true)?;
        assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MSG);
        assert_matches!(chunks.next(usize::MAX), Ok(None));
        let _ = chunks.finalize();
    }

    Ok(())
}

#[test]
fn stream_affinity_block_and_resume() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let first = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let backup = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();

    // A blocked high-priority stream must not prevent an ordinary stream from sending.
    let blocked = pair.streams(Client).open(Dir::Uni).unwrap();
    let ordinary = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, blocked).set_priority(1)?;
    pair.send_stream(Client, blocked)
        .set_affinity(StreamAffinity::Block)?;
    pair.send_stream(Client, blocked).write(b"blocked")?;
    pair.send_stream(Client, blocked).finish()?;
    pair.send_stream(Client, ordinary).write(b"ordinary")?;
    pair.send_stream(Client, ordinary).finish()?;

    let first_before = pair.path_stats(Client, first).unwrap().frame_tx.stream;
    let backup_before = pair.path_stats(Client, backup).unwrap().frame_tx.stream;
    pair.drive();
    assert_eq!(
        pair.path_stats(Client, first).unwrap().frame_tx.stream,
        first_before + 1
    );
    assert_eq!(
        pair.path_stats(Client, backup).unwrap().frame_tx.stream,
        backup_before
    );
    {
        let mut recv = pair.recv_stream(Server, ordinary);
        let mut chunks = recv.read(true)?;
        assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b"ordinary"[..]);
        assert_matches!(chunks.next(usize::MAX), Ok(None));
        let _ = chunks.finalize();
    }

    // No new write is needed to resume the buffered data and FIN on the backup path.
    pair.send_stream(Client, blocked)
        .set_affinity(StreamAffinity::Sticky(backup))?;
    pair.drive();
    assert_eq!(
        pair.path_stats(Client, first).unwrap().frame_tx.stream,
        first_before + 1
    );
    assert_eq!(
        pair.path_stats(Client, backup).unwrap().frame_tx.stream,
        backup_before + 1
    );
    let mut recv = pair.recv_stream(Server, blocked);
    let mut chunks = recv.read(true)?;
    assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b"blocked"[..]);
    assert_matches!(chunks.next(usize::MAX), Ok(None));
    let _ = chunks.finalize();
    Ok(())
}

#[test]
fn stream_affinity_persists_across_packets() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let available = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let backup = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id })) if id == backup
    );

    // Too large for one packet, so the stream is requeued after each packet it fills.
    // The backup path cannot send unpinned data, so a requeue that drops the affinity would
    // move the remaining data to the available path.
    let pinned = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, pinned)
        .set_affinity(StreamAffinity::Sticky(backup))?;

    let available_before = pair.path_stats(Client, available).unwrap().frame_tx.stream;
    let backup_before = pair.path_stats(Client, backup).unwrap().frame_tx.stream;

    const MSG: &[u8] = &[42u8; 10_000];
    assert_eq!(pair.send_stream(Client, pinned).write(MSG)?, MSG.len());
    pair.send_stream(Client, pinned).finish()?;
    pair.drive();

    assert_eq!(
        pair.path_stats(Client, available).unwrap().frame_tx.stream,
        available_before,
        "stream {pinned} should not use path {available}"
    );
    assert!(
        pair.path_stats(Client, backup).unwrap().frame_tx.stream > backup_before + 1,
        "stream {pinned} should need more than one packet on path {backup}"
    );

    // sanity check that the data transferred
    assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(pinned));
    let mut recv = pair.recv_stream(Server, pinned);
    let mut chunks = recv.read(true)?;
    let mut received = Vec::new();
    while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
        received.extend_from_slice(&chunk.bytes);
    }
    let _ = chunks.finalize();
    assert_eq!(received, MSG);

    Ok(())
}

#[test]
fn stream_affinity_moves_buffered_data() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let first = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let second = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();

    let affinities = [
        StreamAffinity::Any,
        StreamAffinity::Sticky(first),
        StreamAffinity::Sticky(second),
        StreamAffinity::Block,
    ];
    for old in affinities {
        for new in affinities {
            let stream = pair.streams(Client).open(Dir::Uni).unwrap();
            pair.send_stream(Client, stream).set_affinity(old)?;
            pair.send_stream(Client, stream).write(b"move me")?;
            pair.send_stream(Client, stream).finish()?;
            pair.send_stream(Client, stream).set_affinity(new)?;

            let first_before = pair.path_stats(Client, first).unwrap().frame_tx.stream;
            let second_before = pair.path_stats(Client, second).unwrap().frame_tx.stream;
            pair.drive();
            if new == StreamAffinity::Block {
                assert_eq!(
                    pair.path_stats(Client, first).unwrap().frame_tx.stream,
                    first_before
                );
                assert_eq!(
                    pair.path_stats(Client, second).unwrap().frame_tx.stream,
                    second_before
                );
                pair.send_stream(Client, stream)
                    .set_affinity(StreamAffinity::Any)?;
                pair.drive();
            }

            let use_second = new == StreamAffinity::Sticky(second);
            assert_eq!(
                pair.path_stats(Client, first).unwrap().frame_tx.stream,
                first_before + u64::from(!use_second)
            );
            assert_eq!(
                pair.path_stats(Client, second).unwrap().frame_tx.stream,
                second_before + u64::from(use_second)
            );
            assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
            let mut recv = pair.recv_stream(Server, stream);
            let mut chunks = recv.read(true)?;
            assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b"move me"[..]);
            assert_matches!(chunks.next(usize::MAX), Ok(None));
            let _ = chunks.finalize();
        }
    }
    Ok(())
}

#[test]
fn stream_affinity_retransmit_on_new_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let first = PathId::ZERO;
    let server_addr = pair.routes.public_server_addr();
    let second = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Backup,
    )?;
    pair.drive();

    // Exercise both data retransmission and a FIN-only retransmission.
    for msg in [&b"retransmitted"[..], &b""[..]] {
        let stream = pair.streams(Client).open(Dir::Uni).unwrap();
        pair.send_stream(Client, stream)
            .set_affinity(StreamAffinity::Sticky(first))?;
        if !msg.is_empty() {
            pair.send_stream(Client, stream).write(msg)?;
        }
        pair.send_stream(Client, stream).finish()?;
        let first_before = pair.path_stats(Client, first).unwrap().frame_tx.stream;
        let second_before = pair.path_stats(Client, second).unwrap().frame_tx.stream;
        pair.drive_client();
        assert_eq!(
            pair.path_stats(Client, first).unwrap().frame_tx.stream,
            first_before + 1
        );
        pair.server.inbound.clear();

        pair.send_stream(Client, stream)
            .set_affinity(StreamAffinity::Sticky(second))?;
        pair.drive();
        assert_eq!(
            pair.path_stats(Client, first).unwrap().frame_tx.stream,
            first_before + 1
        );
        assert!(pair.path_stats(Client, second).unwrap().frame_tx.stream > second_before);
        assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
        let mut recv = pair.recv_stream(Server, stream);
        let mut chunks = recv.read(true)?;
        if !msg.is_empty() {
            assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == msg);
        }
        assert_matches!(chunks.next(usize::MAX), Ok(None));
        let _ = chunks.finalize();
    }
    Ok(())
}

#[test]
fn sticky_stream_retransmits_when_its_path_is_abandoned() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    let server_addr = pair.routes.public_server_addr();
    let alternate = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, stream)
        .set_affinity(StreamAffinity::Sticky(alternate))?;
    const MSG: &[u8] = b"retransmit after path retirement";
    pair.send_stream(Client, stream).write(MSG)?;
    pair.send_stream(Client, stream).finish()?;
    let before = pair.path_stats(Client, alternate).unwrap().frame_tx.stream;
    pair.drive_client();
    assert!(pair.path_stats(Client, alternate).unwrap().frame_tx.stream > before);
    pair.server.inbound.clear(); // The sent STREAM and FIN have not been acknowledged.

    pair.close_path(Client, alternate, 0u8.into())?;
    pair.drive();
    assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
    let mut recv = pair.recv_stream(Server, stream);
    let mut chunks = recv.read(true)?;
    assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MSG);
    assert_matches!(chunks.next(usize::MAX), Ok(None));
    let _ = chunks.finalize();
    Ok(())
}

#[test]
fn server_abandon_last_verified_path() -> TestResult {
    // The client abandons the last verified path the server has. The server is expected to
    // send PATH_ABANDON on the abandoned path itself in this case.

    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Passively migrate the client and immediately open a second path. This way the client
    // will assume the 2nd path is validated but to the server it will be
    // un-validated. Otherwise the client would not allow closing path 0 since there would
    // be no validated path left over.
    pair.routes.as_basic_mut().passive_migration(Client);
    let route = FourTuple {
        local_socket: None,
        remote: pair.routes.public_server_addr(),
        local_ip: None,
    };
    pair.open_path(Client, route, PathStatus::Available)?;
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();

    // We need to move past the Abandoned and Open events, we really only care about getting
    // the stats from the abandoned path.
    let evt = pair.poll(Server);
    assert!(matches!(
        evt,
        Some(Event::Path(PathEvent::Abandoned { .. }))
    ));
    let evt = pair.poll(Server);
    assert!(matches!(
        evt,
        Some(Event::Path(PathEvent::Established { .. }))
    ));

    let evt = pair.poll(Server);
    let Some(Event::Path(PathEvent::Discarded { path_stats, .. })) = evt else {
        panic!("did not get path discarded event");
    };

    assert_eq!(path_stats.frame_tx.path_abandon, 1);

    Ok(())
}

/// Remote abandons a non-last path: error code is propagated in the event.
#[test]
fn remote_path_abandon_with_remaining_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let _path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    pair.close_path(Server, PathId::ZERO, 42u8.into())?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned {
            id: PathId::ZERO,
            reason: PathAbandonReason::RemoteAbandoned { error_code }
        })) if error_code == 42u8.into()
    );
    assert!(!pair.is_closed(Client));
    assert!(!pair.is_closed(Server));

    Ok(())
}

/// Remote abandons the last path, no new path opened: connection closes after grace period.
#[test]
fn remote_path_abandon_last_path_closes_connection() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open a second path so we can close path 0 normally
    let server_addr = pair.routes.public_server_addr();
    let _path1 = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Close path 0 normally (path 1 remains)
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Simulate remote abandoning path 1 (now the client's last path)
    // We use force_remote_abandon because in a real scenario the PATH_ABANDON
    // arrives via a packet on the same path, which auto-creates the path on
    // the receiver if it doesn't exist, making packet-dropping approaches
    // unable to create a true last-path scenario in tests.
    pair.force_remote_abandon(Client, PathId::from(1u8));
    pair.drive();

    // After the grace period (no new path opened), the client should be closed.
    assert!(
        pair.is_closed(Client),
        "client should be closed after grace period expired"
    );

    // Verify the client saw the abandon and connection close events.
    let mut saw_abandon = false;
    let mut saw_close = false;
    while let Some(event) = pair.poll(Client) {
        match event {
            Event::Path(PathEvent::Abandoned {
                reason: PathAbandonReason::RemoteAbandoned { .. },
                ..
            }) => saw_abandon = true,
            Event::ConnectionLost { .. } => saw_close = true,
            _ => {}
        }
    }
    assert!(
        saw_abandon,
        "client should see path abandon event for last path"
    );
    assert!(saw_close, "client should see connection lost event");

    Ok(())
}

/// Remote abandons the last path, client opens a new path within grace period: connection survives.
#[test]
fn remote_path_abandon_last_path_client_opens_new() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open path 1, close path 0 normally
    let server_addr = pair.routes.public_server_addr();
    let _path1 = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Simulate remote abandoning path 1 (client's last path)
    pair.force_remote_abandon(Client, PathId::from(1u8));

    // Client opens a new path within the grace period
    let new_path = pair.routes.public_server_addr();
    let new_path_id = pair.open_path(
        Client,
        FourTuple::from_remote(new_path),
        PathStatus::Available,
    )?;
    pair.drive();

    assert!(!pair.is_closed(Client), "client should survive");
    assert!(!pair.is_closed(Server), "server should survive");

    let mut saw_abandon = false;
    let mut saw_opened = false;
    while let Some(event) = pair.poll(Client) {
        match event {
            Event::Path(PathEvent::Abandoned {
                reason: PathAbandonReason::RemoteAbandoned { .. },
                ..
            }) => saw_abandon = true,
            Event::Path(PathEvent::Established { id }) if id == new_path_id => saw_opened = true,
            _ => {}
        }
    }
    assert!(saw_abandon, "client should see abandon for last path");
    assert!(saw_opened, "client should see new path opened");

    Ok(())
}

#[test]
fn abandon_path_data_continues() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Open a second path
    let server_addr = pair.routes.public_server_addr();
    let path1 = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    // Drain open events
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Client abandons path 0 (picoquic: `picoquic_abandon_path(cnx_client, 0, 0, "test", time)`)
    info!("client abandons path 0");
    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive();

    // Drain abandon + discard events
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Picoquic verification: both sides should have exactly 1 path remaining.
    // In noq, we check that path 0 is abandoned and path 1 is still alive.
    assert!(
        pair.path_status(Client, path1).is_ok(),
        "client should still have path 1"
    );
    assert!(
        pair.path_status(Server, path1).is_ok(),
        "server should still have path 1"
    );

    // Data should still flow on the remaining path (picoquic sends test_scenario_multipath)
    let s = pair.streams(Client).open(Dir::Uni).unwrap();
    const MSG: &[u8] = b"data after path abandon";
    pair.send_stream(Client, s).write(MSG).unwrap();
    pair.send_stream(Client, s).finish().unwrap();
    pair.drive();

    assert_matches!(
        pair.poll(Server),
        Some(Event::Stream(StreamEvent::Opened { dir: Dir::Uni }))
    );
    assert_matches!(pair.streams(Server).accept(Dir::Uni), Some(stream) if stream == s);
    let mut recv = pair.recv_stream(Server, s);
    let mut chunks = recv.read(false).unwrap();
    assert_matches!(
        chunks.next(usize::MAX),
        Ok(Some(chunk)) if chunk.bytes == MSG
    );
    let _ = chunks.finalize();

    // Connection alive
    assert!(!pair.is_closed(Client));
    assert!(!pair.is_closed(Server));

    Ok(())
}

/// Regression test: a NewIdentifiers reply arriving after a path is abandoned
/// must not result in the frames being queued for transmission in
/// `pending.new_cids`.
#[test]
fn new_identifiers_after_abandon_does_not_panic() -> TestResult {
    use crate::shared::{ConnectionEvent, ConnectionEventInner, IssuedCid};
    use crate::token::ResetToken;

    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // A second path is needed so close_path(0) is not the last open path.
    let server_addr = pair.routes.public_server_addr();
    let _path1 = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    let cid_seq_before = pair.conn(Client).active_local_path_cid_seq(0);

    pair.close_path(Client, PathId::ZERO, 0u8.into())?;
    pair.drive_client();
    pair.drive_server();
    pair.drive_client();

    // Inject a NewIdentifiers reply for the just-abandoned path.
    let synthetic_seq = cid_seq_before.1 + 1;
    let issued = vec![IssuedCid {
        path_id: PathId::ZERO,
        sequence: synthetic_seq,
        id: ConnectionId::new(&[0xAAu8; 8]),
        reset_token: ResetToken::from([0u8; crate::RESET_TOKEN_SIZE]),
    }];
    let late_event = ConnectionEvent(ConnectionEventInner::NewIdentifiers(
        issued, pair.time, 8, None,
    ));
    pair.handle_event(Client, late_event);

    // The CID must not have been added to local_cid_state, otherwise it would be
    // queued in `pending.new_cids` and later sent as a NEW_CONNECTION_ID frame
    // for an abandoned path.
    let cid_seq_after = pair.conn(Client).active_local_path_cid_seq(0);
    assert_eq!(cid_seq_before, cid_seq_after);

    Ok(())
}

/// Ported from picoquic `multipath_test_ab1`. Abandon + reopen cycle, 3 rounds.
#[test]
fn abandon_cycle() -> TestResult {
    let _guard = subscribe();

    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Set up addresses for multiple paths
    let routing = pair.routes.as_basic();
    let mut addrs_client = vec![routing.client_addr];
    let mut addrs_server = vec![routing.server_addr];
    for i in 1..6u16 {
        let mut ca = routing.client_addr;
        ca.set_port(ca.port() + i);
        addrs_client.push(ca);
        let mut sa = routing.server_addr;
        sa.set_port(sa.port() + i);
        addrs_server.push(sa);
    }
    pair.routes =
        ManyToManyRouting::simple_symmetric(addrs_client.clone(), addrs_server.clone()).into();

    // Cycle: open a second path, abandon path 0, verify cleanup, repeat with new paths.
    // Each cycle uses a fresh pair of addresses.
    let mut current_path = PathId::ZERO;
    for cycle in 0..3u16 {
        let addr_idx = (cycle as usize) + 1;
        let new_path_net = FourTuple {
            local_socket: None,
            local_ip: Some(addrs_client[addr_idx].ip()),
            remote: addrs_server[addr_idx],
        };

        info!("cycle {cycle}: opening new path on addr index {addr_idx}");
        let new_path = pair.open_path(Client, new_path_net, PathStatus::Available)?;
        pair.drive();

        // Drain events
        while pair.poll(Client).is_some() {}
        while pair.poll(Server).is_some() {}

        info!("cycle {cycle}: abandoning path {current_path}");
        pair.close_path(Client, current_path, 0u8.into())?;
        pair.drive();

        // Drain events (abandon + discard)
        while pair.poll(Client).is_some() {}
        while pair.poll(Server).is_some() {}

        // Verify the abandoned path is gone and the new path remains
        assert!(
            pair.path_status(Client, current_path).is_err(),
            "cycle {cycle}: abandoned path should be gone"
        );
        assert!(
            pair.path_status(Client, new_path).is_ok(),
            "cycle {cycle}: new path should be alive"
        );

        // Verify connection is alive
        assert!(
            !pair.is_closed(Client),
            "cycle {cycle}: client should be alive"
        );
        assert!(
            !pair.is_closed(Server),
            "cycle {cycle}: server should be alive"
        );

        // Picoquic verifies CID stash has >= 2 entries; we verify data still works.
        let s = pair.streams(Client).open(Dir::Uni).unwrap();
        let msg = format!("cycle {cycle}");
        pair.send_stream(Client, s).write(msg.as_bytes()).unwrap();
        pair.send_stream(Client, s).finish().unwrap();
        pair.drive();

        // Server should receive the data
        assert_matches!(
            pair.poll(Server),
            Some(Event::Stream(StreamEvent::Opened { dir: Dir::Uni }))
        );
        assert_matches!(pair.streams(Server).accept(Dir::Uni), Some(stream) if stream == s);
        let mut recv = pair.recv_stream(Server, s);
        let mut chunks = recv.read(false).unwrap();
        assert_matches!(
            chunks.next(usize::MAX),
            Ok(Some(chunk)) if chunk.bytes == msg.as_bytes()
        );
        let _ = chunks.finalize();

        current_path = new_path;
    }

    Ok(())
}

/// NAT traversal round revalidates an existing path via new PATH_CHALLENGE.
#[test]
fn nat_traversal_revalidates_existing_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .connect();

    let server_addr = pair.routes.as_basic().server_addr;
    let client_addr = pair.routes.as_basic().client_addr;

    pair.add_nat_traversal_address(Server, server_addr)?;
    pair.add_nat_traversal_address(Client, client_addr)?;
    pair.drive();

    let probed = pair.initiate_nat_traversal_round(Client)?;
    assert_eq!(probed.len(), 1);
    assert_eq!(probed[0], server_addr);
    pair.drive();

    assert_eq!(
        pair.path_status(Client, PathId::ZERO)?,
        PathStatus::Available
    );

    let challenges_before = pair.stats(Client).frame_tx.path_challenge;

    // Second round with the same addresses should trigger revalidation
    let probed = pair.initiate_nat_traversal_round(Client)?;
    assert_eq!(probed.len(), 1);
    pair.drive_bounded(20);

    let challenges_after = pair.stats(Client).frame_tx.path_challenge;
    assert!(
        challenges_after > challenges_before,
        "expected new PATH_CHALLENGE for existing path \
         (before={challenges_before}, after={challenges_after})"
    );

    Ok(())
}

/// After a silent gap, PTO backs off exponentially and can reach minutes.
/// The 2s PTO cap ensures recovery happens promptly once connectivity returns.
#[test]
fn path_recovers_after_silent_gap_via_keepalive() -> TestResult {
    let _guard = subscribe();

    let mut builder = ConnPair::builder().enable_multipath();
    builder
        .server_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(60)));
    builder
        .client_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(60)));
    let mut pair = builder.connect();

    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    let s = pair.streams(Server).open(Dir::Uni).unwrap();
    pair.send_stream(Server, s).write(&[42u8; 5000]).unwrap();
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Stream(StreamEvent::Opened { dir: Dir::Uni }))
    );
    assert_matches!(pair.streams(Client).accept(Dir::Uni), Some(stream) if stream == s);
    let mut recv = pair.recv_stream(Client, s);
    let mut chunks = recv.read(false).unwrap();
    let mut total_read = 0;
    while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
        total_read += chunk.bytes.len();
    }
    let _ = chunks.finalize();
    info!("read {total_read} bytes before gap");
    assert!(total_read > 0, "should have received initial data");

    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    pair.send_stream(Server, s).write(&[43u8; 5000]).unwrap();

    info!("starting silent gap");
    let gap_start = pair.time;
    for _ in 0..10 {
        if !pair.blackhole_step(true, true) {
            break;
        }
    }
    let gap_duration = pair.time - gap_start;
    info!("gap lasted {:?}", gap_duration);

    pair.send_stream(Server, s).write(b"after gap").unwrap();
    pair.send_stream(Server, s).finish().unwrap();

    info!("gap ended, driving to recovery");
    let mut received_post_gap = false;
    for i in 0..50 {
        if pair.is_closed(Client) || pair.is_closed(Server) {
            info!("connection died at step {i}");
            break;
        }
        pair.step();

        while let Some(event) = pair.poll(Client) {
            if matches!(&event, Event::Stream(StreamEvent::Readable { .. })) {
                info!("client received data at step {i}");
                received_post_gap = true;
            }
        }
        if received_post_gap {
            break;
        }
    }

    assert!(!pair.is_closed(Client), "client should survive the gap");
    assert!(!pair.is_closed(Server), "server should survive the gap");
    assert!(
        received_post_gap,
        "client should receive data after the gap recovers"
    );

    Ok(())
}

fn assert_nat_path_established(pair: &mut ConnPair, advertised_client: SocketAddr) {
    let client_path = assert_matches!(
        pair.poll(Client), Some(Event::Path(PathEvent::Established { id })) => id
    );
    assert_ne!(client_path, PathId::ZERO);
    // REACH_OUT announces the client's candidate before validation establishes the path.
    assert_matches!(
        pair.poll(Server),
        Some(Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(addr))) if addr == advertised_client
    );
    assert_matches!(
        pair.poll(Server), Some(Event::Path(PathEvent::Established { id })) if id == client_path
    );
}

#[test]
fn late_ack_does_not_extend_path_idle_timeout() {
    let _guard = subscribe();
    let mut builder = ConnPair::builder()
        .with_latency(Duration::from_millis(1))
        .enable_multipath();
    builder
        .server_transport_cfg
        .default_path_max_idle_timeout(Some(Duration::from_secs(25)));
    let mut pair = builder.connect();

    pair.routes.set_latency(Duration::from_secs(10));
    pair.ping(Server);
    pair.drive();
    let rtt = pair.conn(Server).rtt(PathId::ZERO).unwrap();
    assert!(rtt > Duration::from_secs(2), "the smoothed RTT is {rtt:?}");

    let idle = pair
        .conn(Server)
        .timer_pending(Timer::PerPath(PathId::ZERO, PathTimer::PathIdle))
        .unwrap();
    assert!(
        idle - pair.time <= Duration::from_secs(60),
        "path idle timer in {:?}",
        idle - pair.time
    );
}

/// Tests NAT traversal manages to open a 2nd path.
#[test]
fn test_simple_nat_traveral_opens_path() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .with_routes(SimpleFirewallRouting::new())
        .connect();

    info!("adding addrs");
    pair.add_nat_traversal_address(Server, SimpleFirewallRouting::SERVER_FW_ADDR)?;
    pair.add_nat_traversal_address(Client, SimpleFirewallRouting::CLIENT_FW_ADDR)?;
    pair.drive();

    let event = pair.poll(Client).expect("should have event");
    assert_matches!(
        event,
        Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(_))
    );

    info!("init NAT traversal");
    pair.initiate_nat_traversal_round(Client)?;

    // Ensure we have no more events queued
    assert_matches!(pair.poll(Client), None);
    assert_matches!(pair.poll(Server), None);

    pair.drive();

    assert_nat_path_established(&mut pair, SimpleFirewallRouting::CLIENT_FW_ADDR);

    Ok(())
}

#[test]
fn ipv4_probe_pause_preserves_queued_ipv6_probes_and_retries() -> TestResult {
    check_probe_pause(false)
}

#[test]
fn ipv6_probe_pause_preserves_queued_ipv4_probes_and_retries() -> TestResult {
    check_probe_pause(true)
}

/// Verify the transmit queue across a pause, a retry and a resume.
fn check_probe_pause(pause_ipv6: bool) -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .connect();
    let ipv4: SocketAddr = "192.0.2.1:42000".parse()?;
    let ipv6: SocketAddr = "[2001:db8::1]:42000".parse()?;
    let (paused, running) = if pause_ipv6 {
        (ipv6, ipv4)
    } else {
        (ipv4, ipv6)
    };
    let withdrawn = SocketAddr::new(paused.ip(), paused.port() + 1);
    pair.add_nat_traversal_address(Server, ipv4)?;
    pair.add_nat_traversal_address(Server, ipv6)?;
    pair.add_nat_traversal_address(Server, withdrawn)?;
    pair.add_nat_traversal_address(Client, Pair::CLIENT_ADDR)?;
    pair.drive();
    assert_eq!(pair.initiate_nat_traversal_round(Client)?.len(), 3);

    let probe_targets = |pair: &mut ConnPair| {
        let mut targets = Vec::new();
        let mut buf = Vec::new();
        while let Some(packet) = pair.poll_transmit(Client, NonZeroUsize::MIN, &mut buf) {
            let target = packet.destination;
            let target = SocketAddr::new(target.ip().to_canonical(), target.port());
            if [ipv4, ipv6, withdrawn].contains(&target) {
                targets.push(target);
            }
            buf.clear();
        }
        targets
    };
    pair.conn_mut(Client)
        .set_nat_traversal_probes_paused(pause_ipv6, true);
    assert_eq!(probe_targets(&mut pair), [running]);

    let retry = pair.poll_timeout(Client).unwrap();
    pair.time = retry;
    pair.handle_timeout(Client, retry);
    assert_eq!(probe_targets(&mut pair), [running]);

    pair.remove_nat_traversal_address(Server, withdrawn)?;
    pair.drive_server();
    pair.drive_client();
    assert!(
        !pair
            .get_remote_nat_traversal_addresses(Client)?
            .contains(&withdrawn)
    );
    pair.conn_mut(Client)
        .set_nat_traversal_probes_paused(pause_ipv6, false);
    assert_eq!(probe_targets(&mut pair), [paused]);
    Ok(())
}

/// Test that a PATH_CHALLENGE is added to a PATH_RESPONSE for NAT traversal.
#[test]
fn test_simple_nat_traversal_challenge_with_response() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .connect();

    info!("setting routes, adding addrs");
    pair.routes = SimpleFirewallRouting::new().into();
    pair.add_nat_traversal_address(Server, SimpleFirewallRouting::SERVER_FW_ADDR)?;
    pair.add_nat_traversal_address(Client, SimpleFirewallRouting::CLIENT_FW_ADDR)?;
    pair.drive();

    let event = pair.poll(Client).expect("should have event");
    assert_matches!(
        event,
        Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(_))
    );

    info!("init NAT traversal");
    pair.initiate_nat_traversal_round(Client)?;

    // Ensure we have no more events queued
    assert_matches!(pair.poll(Client), None);
    assert_matches!(pair.poll(Server), None);

    // Client sends probe (blocked) + REACH_OUT, server send probe. Both firewalls open.
    pair.step();

    // An occupied physical exit holds the off-path response itself, not just
    // its reciprocal challenge. Releasing it preserves the queued response.
    pair.conn_mut(Client)
        .set_nat_traversal_probe_gate(Some(Arc::new(|_| false)));
    let occupied = pair.stats(Client);
    pair.step();
    let blocked = pair.stats(Client);
    assert_eq!(
        blocked.frame_tx.path_response,
        occupied.frame_tx.path_response
    );
    assert_eq!(
        blocked.frame_tx.path_challenge,
        occupied.frame_tx.path_challenge
    );
    pair.conn_mut(Client).set_nat_traversal_probe_gate(None);

    // Client receives probe, includes its own challenge with the response.
    let stats0 = pair.stats(Client);
    pair.step();
    let stats1 = pair.stats(Client);

    // Without the challenge-with-response only a PATH_RESPONSE would have been sent.
    assert_eq!(
        stats1.frame_tx.path_response - stats0.frame_tx.path_response,
        1
    );
    assert_eq!(
        stats1.frame_tx.path_challenge - stats0.frame_tx.path_challenge,
        1
    );

    // Continue till the end.
    pair.drive();

    assert_nat_path_established(&mut pair, SimpleFirewallRouting::CLIENT_FW_ADDR);

    Ok(())
}

/// Tests a "very easy NAT" for the server with a "hard NAT" for the client.
///
/// Here "very easy NAT" is an EIM+EIF NAT. The port is opened by the QAD probe. "hard NAT"
/// is an EDM NAT.
#[test]
fn test_hard_nat_client_opens_path() -> TestResult {
    let _guard = subscribe();
    let mut routing = SimpleFirewallRouting::new();
    // By configuring the server side to be open it emulates an EIM+EIF NAT: the QAD probe
    // already opened the firewall.
    routing.server_firewall_open = true;
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .with_routes(routing)
        .connect();

    info!("adding addrs");
    pair.add_nat_traversal_address(Server, SimpleFirewallRouting::SERVER_FW_ADDR)?;
    // By adding a dummy address the client can start NAT traversal but does not advertise
    // its real public interface, thus emulating a hard NAT. Choose the last addr in the
    // client subnet.
    let dummy_addr: SocketAddr = "[::1:ffff]:1".parse()?;
    pair.add_nat_traversal_address(Client, dummy_addr)?;
    pair.drive();

    let event = pair.poll(Client).expect("should have event");
    assert_matches!(
        event,
        Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(_))
    );

    info!("init NAT traversal");
    pair.initiate_nat_traversal_round(Client)?;

    // Ensure we have no more events queued
    assert_matches!(pair.poll(Client), None);
    assert_matches!(pair.poll(Server), None);

    pair.drive();

    assert_nat_path_established(&mut pair, dummy_addr);

    Ok(())
}

/// Tests a "very easy NAT" for the client with a "hard NAT" for the server.
///
/// Here "very easy NAT" is an EIM+EIF NAT. The port is opened by the QAD probe. "hard NAT"
/// is an EDM NAT.
#[test]
fn test_hard_nat_server_opens_path() -> TestResult {
    let _guard = subscribe();
    let mut routing = SimpleFirewallRouting::new();
    // By configuring the client side to be open it emulates an EIM+EIF NAT: the QAD probe
    // already opened the firewall.
    routing.client_firewall_open = true;
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .with_routes(routing)
        .connect();

    info!("adding addrs");
    // By adding a dummy address the client can start NAT traversal but does not advertise
    // its real public interface, thus emulating a hard NAT. Choose the last addr in the
    // server subnet.
    let dummy_addr: SocketAddr = "[::2:ffff]:1".parse()?;
    pair.add_nat_traversal_address(Server, dummy_addr)?;
    pair.add_nat_traversal_address(Client, SimpleFirewallRouting::CLIENT_FW_ADDR)?;
    pair.drive();

    let event = pair.poll(Client).expect("should have event");
    assert_matches!(
        event,
        Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(_))
    );

    info!("init NAT traversal");
    pair.initiate_nat_traversal_round(Client)?;

    // Ensure we have no more events queued
    assert_matches!(pair.poll(Client), None);
    assert_matches!(pair.poll(Server), None);

    pair.drive();

    assert_nat_path_established(&mut pair, SimpleFirewallRouting::CLIENT_FW_ADDR);

    Ok(())
}

/// If the client is not allowed to migrate, it should still be allowed to send NAT
/// traversal probes and be able to hole-punch.
#[test]
fn test_peer_may_probe() -> TestResult {
    let _guard = subscribe();

    let builder = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .disable_mtud_discovery()
        .with_routes(SimpleFirewallRouting::new());
    let server_cfg = ServerConfig {
        transport: Arc::new(builder.server_transport_cfg.clone()),
        migration: false,
        ..server_config()
    };
    let mut pair = builder.with_server_cfg(server_cfg).connect();

    pair.add_nat_traversal_address(Server, SimpleFirewallRouting::SERVER_FW_ADDR)?;
    pair.add_nat_traversal_address(Client, SimpleFirewallRouting::CLIENT_FW_ADDR)?;
    pair.drive();

    let event = pair.poll(Client).expect("should have event");
    assert_matches!(
        event,
        Event::NatTraversal(n0_nat_traversal::Event::AddressAdded(_))
    );

    info!("init NAT traversal");
    pair.initiate_nat_traversal_round(Client)?;

    // Ensure we have no more events queued
    assert_matches!(pair.poll(Client), None);
    assert_matches!(pair.poll(Server), None);

    pair.drive();

    assert_nat_path_established(&mut pair, SimpleFirewallRouting::CLIENT_FW_ADDR);

    Ok(())
}

#[test]
fn path_open_challenge_lost() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .connect();

    info!("opening path");
    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    let first_challenge = pair.time;
    pair.drive_client();

    // Drop the 1st PATH_CHALLENGE
    let client_stats = pair.path_stats(Client, path_id).unwrap();
    assert_eq!(client_stats.frame_tx.path_challenge, 1);
    assert!(pair.path_stats(Server, path_id).is_none());
    info!("dropping client's packet");
    pair.server.inbound.clear();

    // Drop the 2nd PATH_CHALLENGE
    pair.time = pair
        .client
        .next_wakeup()
        .expect("couldn't drive client forward");
    info!("advancing to {:?} for client", pair.time - pair.epoch);
    let second_challenge = pair.time;
    pair.drive_client();
    let client_stats = pair.path_stats(Client, path_id).unwrap();
    assert_eq!(client_stats.frame_tx.path_challenge, 2);
    assert!(pair.path_stats(Server, path_id).is_none());
    info!("dropping client's packet");
    pair.server.inbound.clear();

    // Send the 3rd PATH_CHALLENGE
    pair.time = pair
        .client
        .next_wakeup()
        .expect("couldn't drive client forward");
    info!("advancing to {:?} for client", pair.time - pair.epoch);
    let third_challenge = pair.time;
    pair.drive_client();
    let client_stats = pair.path_stats(Client, path_id).unwrap();
    assert_eq!(client_stats.frame_tx.path_challenge, 3);
    assert!(pair.path_stats(Server, path_id).is_none());

    let first_delay = second_challenge - first_challenge;
    let second_delay = third_challenge - second_challenge;
    assert!(
        first_delay < second_delay,
        "delays must monotonically increase"
    );

    // Open path, drive to completion
    pair.drive_server();
    let server_stats = pair.path_stats(Server, path_id).unwrap();
    assert_eq!(server_stats.frame_rx.path_challenge, 1);
    pair.advance_time();
    pair.drive();
    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Established { id  })) if id == path_id
    );
    Ok(())
}

#[test]
fn paths_blocked_retransmission() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    for _ in 1..MAX_PATHS {
        pair.open_path(
            Client,
            FourTuple::from_remote(server_addr),
            PathStatus::Available,
        )?;
    }
    pair.drive_client(); // Open all the paths we are allowed to open
    pair.drive_server(); // Let the server process all these newly opened paths
    pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )
    .expect_err("expected PathError::MaxPathIdReached");
    pair.drive_client(); // Let the client produce the PATHS_BLOCKED frame
    assert_eq!(pair.stats(Client).frame_tx.paths_blocked, 1);
    pair.server.inbound.clear(); // We drop the PATHS_BLOCKED frame
    pair.drive();
    assert_eq!(pair.stats(Client).frame_tx.paths_blocked, 2);
    Ok(())
}

#[test]
fn tentative_path_waits_for_peer_cids_and_leaves_a_spare() -> TestResult {
    let (mut pair, client_cfg) = ConnPair::builder().enable_multipath().build_pair();
    let client_ch = pair.begin_connect(client_cfg);
    pair.drive_client();
    pair.drive_server();
    pair.drive_client();
    pair.drive_server();
    // Hold the authenticated PATH_NEW_CONNECTION_ID packet while the rest of
    // the handshake completes, then deliver that original packet.
    let (_, delayed_cids) = pair.client.inbound.pop_last().unwrap();
    pair.drive_client();
    let server_ch = pair.server.assert_accept();
    pair.finish_connect(client_ch, server_ch);
    let mut pair = ConnPair::new(pair, client_ch, server_ch);
    let server = pair.routes.public_server_addr();
    let address = |i| FourTuple::from_remote(std::net::SocketAddr::new(server.ip(), i));
    let now = pair.time;
    assert_matches!(
        pair.conn_mut(Client)
            .open_path_ensure_with_spare(address(12000), PathStatus::Backup, now),
        Err(crate::PathError::RemoteCidsExhausted)
    );

    pair.client.inbound.push(now, delayed_cids);
    pair.drive_client();
    for (expected, port) in (1u8..MAX_PATHS as u8 - 1).zip(12000..) {
        let (id, existed) = pair.conn_mut(Client).open_path_ensure_with_spare(
            address(port),
            PathStatus::Backup,
            now,
        )?;
        assert_eq!(id, PathId::ZERO.saturating_add(expected));
        assert!(!existed);
    }
    assert_matches!(
        pair.conn_mut(Client)
            .open_path_ensure_with_spare(address(13000), PathStatus::Backup, now),
        Err(crate::PathError::MaxPathIdReached)
    );
    assert_eq!(
        pair.open_path(Client, address(13000), PathStatus::Backup)?,
        PathId::ZERO.saturating_add(MAX_PATHS as u8 - 1)
    );
    Ok(())
}

/// This test used to generate a PROTOCOL_VIOLATION error from just packet loss and delayed packets.
///
/// The problem was receiving a PATH_CIDS_BLOCKED frame with path_id=1 and next_seq=1 when the
/// server side had already abandoned and discarded path 1.
/// In that case, we assumed the other side would violate the protocol, whereas in reality it's just
/// a (very) delayed packet.
///
/// The fix was to properly check if the path was already abandoned that the PATH_CIDS_BLOCKED frame
/// referred to.
#[test]
fn regression_delayed_path_cids_blocked() -> TestResult {
    let _guard = subscribe();

    let (mut pair, client_cfg) = ConnPair::builder().enable_multipath().build_pair();
    info!("connecting");
    let client_ch = pair.begin_connect(client_cfg);
    pair.drive_client(); // Client sends Initial
    pair.drive_server(); // Server receives Initial, sends Handshake
    pair.drive_client(); // Client receives Handshake, sends handshake confirmed
    pair.drive_server(); // Server receives handshake confirmed, sends
    // PATH_NEW_CONNECTION_ID and confirms handshake itself Capture the server's
    // PATH_NEW_CONNECTION_ID frames so the client generates a PATH_CIDS_BLOCKED frame on
    // the next open_path call. This only works, because the server's outbound packet is
    // constructed inefficiently: The PATH_NEW_CONNECTION_ID frames should *actually* be
    // coaleced together with the server's handshake response instead of being put into a
    // separate datagram. See also <https://github.com/n0-computer/noq/issues/66>
    let (_, captured_server_cids) = pair.client.inbound.pop_last().unwrap();
    pair.drive_client(); // Client receives confirmed handshake, but not PATH_NEW_CONNECTION_ID frames
    let server_ch = pair.server.assert_accept();
    pair.finish_connect(client_ch, server_ch);

    // Attempting to open a path on the client side will fail, because we're missing the CIDs for
    // path 1 and more
    let mut pair = ConnPair::new(pair, client_ch, server_ch);
    let server_addr = pair.routes.public_server_addr();
    pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )
    .expect_err("expected RemoteCidsExhausted error");

    pair.drive_client(); // Client generates PATH_CIDS_BLOCKED
    // We intentionally drop the client's PATH_CIDS_BLOCKED frame.
    pair.server.inbound.pop_last().unwrap();
    // After the client has sent the PATH_CIDS_BLOCKED frame, we give it all the server's CIDs.
    let now = pair.time;
    pair.client.inbound.push(now, captured_server_cids);
    pair.drive_client(); // Client processes the delayed server's PATH_NEW_CONNECTION_ID

    info!("Skipping forward 80ms");
    pair.time += Duration::from_millis(80); // Trigger the client's loss detection timer for the PATH_CIDS_BLOCKED frame
    pair.drive_client(); // Client generates another PATH_CIDS_BLOCKED
    // This is now an encrypted datagram containing a PATH_CIDS_BLOCKED path_id=1 next_seq=1 frame.
    let (_, captured_client_cids_blocked) = pair.server.inbound.pop_last().unwrap();

    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive(); // Fully open the path on both ends
    pair.close_path(Client, path_id, 42u32.into())?;
    pair.drive(); // Fully process closing the path on both ends, including discarding path state

    // Now we send the delayed PATH_CIDS_BLOCKED frame, and it'll trigger a protocol violation
    let now = pair.time;
    pair.server.inbound.push(now, captured_client_cids_blocked);
    pair.drive();

    // The server must not close the connection over the stale frame.
    while let Some(event) = pair.poll(Server) {
        if let Event::ConnectionLost {
            reason: crate::ConnectionError::TransportError(error),
        } = event
        {
            assert_ne!(
                error.code,
                TransportErrorCode::PROTOCOL_VIOLATION,
                "stale PATH_CIDS_BLOCKED should not trigger PROTOCOL_VIOLATION: {}",
                error.reason
            );
        }
    }
    Ok(())
}

#[test]
fn regression_discarded_path_stats_are_up_to_date() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    let server_addr = pair.routes.public_server_addr();
    let path_id = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();

    // Drain establishment events.
    while pair.poll(Client).is_some() {}
    while pair.poll(Server).is_some() {}

    // Close the path and drive until both sides discard it.
    pair.close_path(Client, path_id, 0u8.into())?;
    pair.drive();

    assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Abandoned { id, .. })) if id == path_id
    );
    assert_matches!(
        pair.poll(Server),
        Some(Event::Path(PathEvent::Abandoned { id, .. })) if id == path_id
    );

    pair.drive();

    let discarded_stats = assert_matches!(
        pair.poll(Client),
        Some(Event::Path(PathEvent::Discarded { id, path_stats })) if id == path_id
        => *path_stats
    );

    // After a full handshake + MTU probing on the second path, these must be non-zero.
    assert_ne!(discarded_stats.cwnd, 0);
    assert_ne!(discarded_stats.current_mtu, 0);

    Ok(())
}

#[test]
fn fresh_path_probe_rejects_old_acks_and_closed_paths() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();
    pair.drive();
    let path = PathId::ZERO;
    let probe = pair.conn_mut(Client).start_path_probe(path)?;
    assert!(!pair.conn(Client).path_probe_acknowledged(path, probe)?);
    pair.drive();
    assert!(pair.conn(Client).path_probe_acknowledged(path, probe)?);

    // A later attempt must not reuse the preceding attempt's acknowledgment.
    let next_probe = pair.conn_mut(Client).start_path_probe(path)?;
    assert!(next_probe > probe);
    assert!(
        !pair
            .conn(Client)
            .path_probe_acknowledged(path, next_probe)?
    );
    pair.drive();
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(path, next_probe)?
    );

    let server_addr = pair.routes.public_server_addr();
    let other = pair.open_path(
        Client,
        FourTuple::from_remote(server_addr),
        PathStatus::Available,
    )?;
    pair.drive();
    let other_probe = pair.conn_mut(Client).start_path_probe(other)?;
    assert!(
        !pair
            .conn(Client)
            .path_probe_acknowledged(other, other_probe)?
    );
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(path, next_probe)?
    );
    pair.drive();
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(other, other_probe)?
    );
    pair.close_path(Client, other, 0u8.into())?;
    // Abandonment rejects evidence immediately, before path-drain expiry.
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(other, other_probe)
            .is_err()
    );
    assert!(pair.conn_mut(Client).start_path_probe(other).is_err());
    pair.close(Client, 0, b"probe connection ended");
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(path, next_probe)
            .is_err()
    );
    assert!(pair.conn_mut(Client).start_path_probe(path).is_err());
    Ok(())
}

#[test]
fn ordinary_backup_ping_returns_same_path_ack_without_data_leak() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

#[test]
fn path_send_options_skip_blocked_binding_and_apply_its_own_batch_limit() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    let primary = PathId::ZERO;
    pair.conn_mut(Client)
        .set_business_paths(Some(primary), &[primary, backup]);
    for _ in 0..2 {
        let stream = pair.streams(Client).open(Dir::Uni).unwrap();
        let mut send = pair.send_stream(Client, stream);
        send.mark_business()?;
        send.write(&[7; 16_384])?;
        send.finish()?;
    }
    let primary_binding = pair.network_path(Client, primary)?;
    let backup_binding = pair.network_path(Client, backup)?;
    let primary_before = pair.path_stats(Client, primary).unwrap().frame_tx.stream;
    let now = pair.time + Duration::from_millis(100);
    let mut bytes = Vec::new();
    let transmit = pair
        .conn_mut(Client)
        .poll_transmit_with_socket_options(
            now,
            NonZeroUsize::new(10).unwrap(),
            &mut bytes,
            &mut |binding| (binding != primary_binding).then_some(NonZeroUsize::new(4).unwrap()),
        )
        .expect("the unblocked assigned stream remains sendable");
    assert_eq!(transmit.network_path(), backup_binding);
    let transmit = transmit.transmit();
    let datagrams = transmit
        .segment_size
        .map_or(1, |size| transmit.size.div_ceil(size));
    assert!(
        (2..=4).contains(&datagrams),
        "this path retains batching independently of the blocked path"
    );
    assert_eq!(
        pair.path_stats(Client, primary).unwrap().frame_tx.stream,
        primary_before
    );

    bytes.clear();
    let transmit = pair
        .conn_mut(Client)
        .poll_transmit_with_socket_options(
            now,
            NonZeroUsize::new(10).unwrap(),
            &mut bytes,
            &mut |_| Some(NonZeroUsize::MIN),
        )
        .expect("the first stream resumes when its binding becomes writable");
    assert_eq!(transmit.network_path(), primary_binding);
    assert!(transmit.transmit().segment_size.is_none());
    Ok(())
}

#[test]
fn probing_one_backup_keeps_other_backup_same_path_ack_routing() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let address = pair.network_path(Client, backup)?;
    let other = pair.open_path(Client, address, PathStatus::Backup)?;
    pair.drive();
    pair.set_path_status(Server, other, PathStatus::Backup)?;
    pair.conn_mut(Server).start_path_probe(other)?;
    pair.drive();
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

fn backup_ack_pair() -> (ConnPair, PathId) {
    let client_backup = "[::1:2]:1".parse().unwrap();
    let server_backup = "[::2:2]:1".parse().unwrap();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .with_routes(ManyToManyRouting::simple_symmetric(
            [Pair::CLIENT_ADDR, client_backup],
            [Pair::SERVER_ADDR, server_backup],
        ))
        .connect();
    pair.drive();
    let backup = pair
        .open_path(
            Client,
            FourTuple {
                local_socket: None,
                remote: server_backup,
                local_ip: Some(client_backup.ip()),
            },
            PathStatus::Backup,
        )
        .unwrap();
    pair.drive();
    pair.set_path_status(Server, backup, PathStatus::Backup)
        .unwrap();
    pair.drive();
    (pair, backup)
}

fn assert_ordinary_backup_ack_on_backup(pair: &mut ConnPair, backup: PathId) {
    let backup_before = pair.path_stats(Server, backup).unwrap();
    let (available, backup_acks) = backup_ping_ack_counts(pair, backup);
    let backup_after = pair.path_stats(Server, backup).unwrap();
    assert_eq!(
        available, 0,
        "healthy validated backup must return its own PATH_ACK without Available hijacking it"
    );
    assert!(
        backup_acks > 0,
        "ordinary backup PING must receive a same-path PATH_ACK by default"
    );
    assert_eq!(
        backup_after.frame_tx.stream, backup_before.frame_tx.stream,
        "same-path backup PATH_ACK must not leak STREAM frames"
    );
    assert_eq!(
        backup_after.frame_tx.datagram, backup_before.frame_tx.datagram,
        "same-path backup PATH_ACK must not leak DATAGRAM frames"
    );
}

#[test]
fn pto_reports_path_ack_progress_across_network_reset() -> TestResult {
    #[derive(Debug)]
    struct KeepBindings;
    impl NetworkChangeHint for KeepBindings {
        fn is_path_recoverable(&self, _: PathId, _: FourTuple) -> bool {
            true
        }
        fn local_ip_for_recovery(&self, network: FourTuple) -> Option<std::net::IpAddr> {
            network.local_ip()
        }
    }

    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let original = PathId::ZERO;
    let idle = pair.path_stats(Client, original).unwrap();
    assert_eq!(idle.pto_count, 0);
    assert_eq!(idle.ack_pending_since, None);
    pair.time += 2 * idle.probe_timeout;
    pair.drive();
    let after_idle = pair.path_stats(Client, original).unwrap();
    assert_eq!(after_idle.pto_count, 0);
    assert_eq!(after_idle.ack_pending_since, None);

    let client_backup = pair.network_path(Server, backup)?.remote();
    let server_backup = pair.network_path(Client, backup)?.remote();
    pair.routes = ManyToManyRouting::simple_symmetric([client_backup], [server_backup]).into();
    pair.ping_path(Client, original)?;
    let mut first_pto = false;
    for _ in 0..50 {
        pair.step();
        let stats = pair.path_stats(Client, original).unwrap();
        first_pto |= stats.pto_count == 1;
        if stats.pto_count >= 2 {
            break;
        }
    }
    let suspect = pair.path_stats(Client, original).unwrap();
    assert!(first_pto && suspect.pto_count >= 2);
    assert!(suspect.ack_pending_since.is_some());
    assert_eq!(suspect.acknowledgment, after_idle.acknowledgment);

    pair.conn_mut(Server).start_path_probe(backup)?;
    let after_cut = pair.time;
    pair.conn_mut(Client).start_path_probe(backup)?;
    for _ in 0..30 {
        pair.step();
        if pair
            .path_stats(Client, backup)
            .unwrap()
            .acknowledgment
            .is_some_and(|ack| ack.sent_at >= after_cut)
        {
            break;
        }
    }
    let relay = pair.path_stats(Client, backup).unwrap();
    assert!(
        relay
            .acknowledgment
            .is_some_and(|ack| ack.sent_at >= after_cut)
    );
    assert_eq!(relay.pto_count, 0);
    assert!(pair.path_stats(Client, original).unwrap().pto_count >= 2);

    pair.handle_network_change(Client, Some(&KeepBindings));
    let reset = pair.path_stats(Client, original).unwrap();
    assert_eq!(reset.pto_count, 0);
    assert_eq!(reset.acknowledgment, suspect.acknowledgment);

    pair.routes = ManyToManyRouting::simple_symmetric(
        [Pair::CLIENT_ADDR, client_backup],
        [Pair::SERVER_ADDR, server_backup],
    )
    .into();
    let released = pair.time;
    pair.ping_path(Client, original)?;
    pair.drive();
    let recovered = pair.path_stats(Client, original).unwrap();
    assert_eq!(recovered.pto_count, 0);
    assert!(
        recovered
            .acknowledgment
            .is_some_and(|ack| ack.sent_at >= released)
    );
    Ok(())
}

#[test]
fn rescheduled_stream_accepts_late_original_ack_and_keeps_fin() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let original = PathId::ZERO;
    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    let original_ack = pair.path_stats(Client, original).unwrap().acknowledgment;
    pair.send_stream(Client, stream).write(b"original bytes")?;
    pair.drive_client();
    let mut delayed = super::util::InboundQueue::new();
    std::mem::swap(&mut delayed, &mut pair.server.inbound);
    assert!(
        delayed.len() > 0,
        "the original packet stays in flight on its own path"
    );

    for side in [Client, Server] {
        pair.set_path_status(side, backup, PathStatus::Available)?;
        pair.set_path_status(side, original, PathStatus::Backup)?;
    }
    pair.conn_mut(Client)
        .requeue_unacknowledged_stream_frames(original);
    pair.drive();
    assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
    {
        let mut stream = pair.recv_stream(Server, stream);
        let mut reader = stream.read(true)?;
        assert_matches!(reader.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b"original bytes"[..]);
        let _ = reader.finalize();
    }
    assert!(pair.path_stats(Client, backup).unwrap().frame_tx.stream > 0);

    let arrival = pair.time;
    while let Some((_, packet)) = delayed.pop_first() {
        pair.server.inbound.push(arrival, packet);
    }
    pair.drive();
    assert_ne!(
        pair.path_stats(Client, original).unwrap().acknowledgment,
        original_ack
    );

    pair.send_stream(Client, stream).write(b" and FIN")?;
    pair.send_stream(Client, stream).finish()?;
    pair.drive();
    let mut stream = pair.recv_stream(Server, stream);
    let mut reader = stream.read(true)?;
    assert_matches!(reader.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b" and FIN"[..]);
    assert_matches!(reader.next(usize::MAX), Ok(None));
    let _ = reader.finalize();
    Ok(())
}

fn backup_ping_ack_counts(pair: &mut ConnPair, backup: PathId) -> (u64, u64) {
    let available_before = pair.path_stats(Server, PathId::ZERO).unwrap();
    let backup_before = pair.path_stats(Server, backup).unwrap();
    pair.conn_mut(Client).ping_path(backup).unwrap();
    pair.drive();
    let available_after = pair.path_stats(Server, PathId::ZERO).unwrap();
    let backup_after = pair.path_stats(Server, backup).unwrap();
    (
        available_after.frame_tx.path_acks - available_before.frame_tx.path_acks,
        backup_after.frame_tx.path_acks - backup_before.frame_tx.path_acks,
    )
}

#[test]
fn one_peer_can_confirm_the_backup_with_its_available_path_blackholed() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    let before = pair.path_stats(Server, backup).unwrap().frame_tx;
    let client_backup = pair.network_path(Server, backup)?.remote();
    let server_backup = pair.network_path(Client, backup)?.remote();
    pair.routes = ManyToManyRouting::simple_symmetric([client_backup], [server_backup]).into();
    let started = pair.time;
    let binding = pair.network_path(Client, backup)?;
    pair.conn_mut(Client).start_path_confirmation(
        backup,
        binding,
        started,
        started + Duration::from_secs(1),
    )?;
    pair.drive();
    let (actual, confirmed) = pair
        .conn(Client)
        .path_confirmation(backup)
        .expect("unilateral challenge returns on backup");
    assert_eq!(actual, binding);
    assert!(confirmed > started);
    assert_eq!(
        pair.conn(Server).path_status(PathId::ZERO)?,
        PathStatus::Available
    );
    assert_eq!(pair.conn(Server).path_confirmation(backup), None);
    // Both PATH_RESPONSE and the packet's PATH_ACK return on the validated Backup
    // path without leaking business STREAM/DATAGRAM traffic.
    let after = pair.path_stats(Server, backup).unwrap().frame_tx;
    assert!(after.path_response > before.path_response);
    assert!(after.path_acks > before.path_acks);
    assert_eq!(after.stream, before.stream);
    assert_eq!(after.datagram, before.datagram);
    Ok(())
}

#[test]
fn expired_path_confirmation_ignores_a_late_response() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    pair.routes.set_latency(Duration::from_millis(50));
    let started = pair.time;
    let binding = pair.network_path(Client, backup)?;
    pair.conn_mut(Client).start_path_confirmation(
        backup,
        binding,
        started,
        started + Duration::from_millis(20),
    )?;
    pair.drive();
    assert_eq!(pair.conn(Client).path_confirmation(backup), None);
    let now = pair.time;
    pair.conn_mut(Client).start_path_confirmation(
        backup,
        binding,
        now,
        now + Duration::from_secs(1),
    )?;
    pair.drive();
    assert!(
        pair.conn(Client)
            .path_confirmation(backup)
            .is_some_and(|(actual, at)| actual == binding && at > now)
    );
    #[derive(Debug)]
    struct ClearLocalIp;
    impl NetworkChangeHint for ClearLocalIp {
        fn is_path_recoverable(&self, _: PathId, _: FourTuple) -> bool {
            true
        }
        fn local_ip_for_recovery(&self, _: FourTuple) -> Option<std::net::IpAddr> {
            None
        }
    }
    pair.handle_network_change(Client, Some(&ClearLocalIp));
    assert_eq!(pair.conn(Client).path_return_evidence(backup), None);
    let now = pair.time;
    assert!(
        pair.conn_mut(Client)
            .start_path_confirmation(backup, binding, now, now + Duration::from_secs(1))
            .is_err()
    );
    Ok(())
}

#[test]
fn scoped_return_probes_keep_same_path_acks_before_and_after_drop() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    let ordinary = pair
        .conn_mut(Server)
        .start_fresh_path_probe(backup, false)?;
    pair.drive();
    assert!(pair.conn(Server).fresh_path_probe_acknowledged(&ordinary)?);
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);

    let first = pair.conn_mut(Server).start_fresh_path_probe(backup, true)?;
    let second = pair.conn_mut(Server).start_fresh_path_probe(backup, true)?;
    pair.drive();
    // Under ADR 0026 default same-path PATH_ACK, the client returns the server's
    // backup PING ACK on the same backup path immediately without requiring an opt-in.
    assert!(pair.conn(Server).fresh_path_probe_acknowledged(&second)?);
    drop(first);
    let reverse = pair.conn_mut(Client).start_fresh_path_probe(backup, true)?;
    pair.drive();
    assert!(pair.conn(Client).fresh_path_probe_acknowledged(&reverse)?);
    let (available, own) = backup_ping_ack_counts(&mut pair, backup);
    assert_eq!(available, 0);
    assert!(own > 0);
    drop(second);
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

#[test]
fn scoped_and_strict_probes_succeed_under_default_same_path_ack_routing() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    let scoped = pair.conn_mut(Server).start_scoped_path_probe(backup)?;
    pair.drive();
    assert!(pair.conn(Server).fresh_path_probe_acknowledged(&scoped)?);

    let strict = pair.conn_mut(Server).start_fresh_path_probe(backup, true)?;
    pair.drive();
    assert!(pair.conn(Server).fresh_path_probe_acknowledged(&strict)?);
    drop(scoped);
    let (available, own) = backup_ping_ack_counts(&mut pair, backup);
    assert_eq!(available, 0);
    assert!(own > 0);
    drop(strict);
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

#[test]
fn scoped_probes_confirm_backup_while_the_available_carrier_is_blackholed() -> TestResult {
    let (mut pair, backup) = backup_ack_pair();
    let client_backup = pair.network_path(Server, backup)?.remote();
    let server_backup = pair.network_path(Client, backup)?.remote();
    pair.routes = ManyToManyRouting::simple_symmetric([client_backup], [server_backup]).into();
    let client = pair.conn_mut(Client).start_scoped_path_probe(backup)?;
    let server = pair.conn_mut(Server).start_scoped_path_probe(backup)?;
    pair.drive();
    assert!(pair.conn(Client).fresh_path_probe_acknowledged(&client)?);
    assert!(pair.conn(Server).fresh_path_probe_acknowledged(&server)?);
    drop(client);
    drop(server);
    pair.routes = ManyToManyRouting::simple_symmetric(
        [Pair::CLIENT_ADDR, client_backup],
        [Pair::SERVER_ADDR, server_backup],
    )
    .into();
    pair.drive();
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

#[test]
fn cancelling_an_old_binding_probe_preserves_the_new_return_route() -> TestResult {
    #[derive(Debug)]
    struct ClearLocal;
    impl NetworkChangeHint for ClearLocal {
        fn is_path_recoverable(&self, _: PathId, _: FourTuple) -> bool {
            true
        }
        fn local_ip_for_recovery(&self, _: FourTuple) -> Option<std::net::IpAddr> {
            None
        }
    }
    let (mut pair, backup) = backup_ack_pair();
    let stale = pair.conn_mut(Server).start_fresh_path_probe(backup, true)?;
    pair.handle_network_change(Server, Some(&ClearLocal));
    pair.drive();
    let current = pair.conn_mut(Server).start_fresh_path_probe(backup, true)?;
    assert!(
        pair.conn(Server)
            .fresh_path_probe_acknowledged(&stale)
            .is_err()
    );
    drop(stale);
    pair.drive();
    let (available, own) = backup_ping_ack_counts(&mut pair, backup);
    assert_eq!(available, 0);
    assert!(own > 0);
    drop(current);
    assert_ordinary_backup_ack_on_backup(&mut pair, backup);
    Ok(())
}

#[test]
fn recoverable_network_change_keeps_same_path_ack_routing_for_validated_backup() -> TestResult {
    #[derive(Debug)]
    struct RecoverableHint {
        clear_backup: bool,
        backup_remote: SocketAddr,
    }
    impl NetworkChangeHint for RecoverableHint {
        fn is_path_recoverable(&self, _path: PathId, _network: FourTuple) -> bool {
            true
        }
        fn local_ip_for_recovery(&self, network: FourTuple) -> Option<std::net::IpAddr> {
            if self.clear_backup && network.remote() == self.backup_remote {
                None
            } else {
                network.local_ip()
            }
        }
    }
    let _guard = subscribe();
    for clear_backup in [false, true] {
        let (mut pair, backup) = backup_ack_pair();
        pair.conn_mut(Server).start_path_probe(backup)?;
        pair.drive();
        let hint = RecoverableHint {
            clear_backup,
            backup_remote: pair.network_path(Server, backup)?.remote(),
        };
        pair.handle_network_change(Server, Some(&hint));
        pair.drive();
        let (available_acks, backup_acks) = backup_ping_ack_counts(&mut pair, backup);
        assert_eq!(available_acks, 0);
        assert!(
            backup_acks > 0,
            "a validated non-abandoned backup path keeps same-path PATH_ACK after recoverable change"
        );
    }
    Ok(())
}

#[test]
fn repeated_unknown_local_binding_keeps_same_path_ack_routing() -> TestResult {
    #[derive(Debug)]
    struct RecoverableUnknown;
    impl NetworkChangeHint for RecoverableUnknown {
        fn is_path_recoverable(&self, _path: PathId, _network: FourTuple) -> bool {
            true
        }
        fn local_ip_for_recovery(&self, _network: FourTuple) -> Option<std::net::IpAddr> {
            None
        }
    }
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    pair.handle_network_change(Client, Some(&RecoverableUnknown));
    assert_eq!(pair.network_path(Client, backup)?.local_ip(), None);
    pair.conn_mut(Client).start_path_probe(backup)?;
    pair.handle_network_change(Client, Some(&RecoverableUnknown));
    assert_eq!(pair.network_path(Client, backup)?.local_ip(), None);
    let unknown = pair.network_path(Client, backup)?;
    assert_backup_ping_ack_on_backup(&mut pair, backup, unknown);
    Ok(())
}

#[test]
fn passive_local_ip_migration_keeps_same_path_ack_routing() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    pair.conn_mut(Client).start_path_probe(backup)?;
    pair.drive();
    let original = pair.network_path(Client, backup)?;
    let migrated = FourTuple::new(original.remote(), Some("::1:3".parse()?));
    assert_backup_ping_ack_on_backup(&mut pair, backup, migrated);
    assert_eq!(pair.network_path(Client, backup)?, migrated);
    Ok(())
}

fn assert_backup_ping_ack_on_backup(pair: &mut ConnPair, backup: PathId, incoming: FourTuple) {
    pair.conn_mut(Server).ping_path(backup).unwrap();
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Server)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("actual authenticated backup PING");
    let before_available = pair.path_stats(Client, PathId::ZERO).unwrap();
    let before_backup = pair.path_stats(Client, backup).unwrap();
    let mut response = Vec::new();
    let event = pair.client.endpoint.handle(
        now,
        incoming,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    );
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = event else {
        panic!("expected original connection's authenticated packet");
    };
    pair.conn_mut(Client).handle_event(event);
    let after_ack_deadline = now + Duration::from_millis(50);
    pair.handle_timeout(Client, after_ack_deadline);
    for _ in 0..8 {
        if pair
            .conn_mut(Client)
            .poll_transmit_with_socket(
                after_ack_deadline,
                std::num::NonZeroUsize::MIN,
                &mut Vec::new(),
            )
            .is_none()
        {
            break;
        }
    }
    assert_eq!(
        pair.path_stats(Client, PathId::ZERO)
            .unwrap()
            .frame_tx
            .path_acks,
        before_available.frame_tx.path_acks
    );
    assert!(
        pair.path_stats(Client, backup).unwrap().frame_tx.path_acks
            > before_backup.frame_tx.path_acks
    );
}

#[test]
fn unqualified_backup_allows_fresh_probes_without_application_data() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};

    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let allowed = Arc::new(AtomicBool::new(false));
    for side in [Client, Server] {
        let binding = pair.network_path(side, backup)?;
        let allowed = allowed.clone();
        pair.conn_mut(side)
            .restrict_application_data_paths(move |path| path != binding || allowed.load(Ordering::SeqCst));
    }
    let client_before = pair.path_stats(Client, backup).unwrap();
    let server_before = pair.path_stats(Server, backup).unwrap();
    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, stream)
        .set_affinity(StreamAffinity::Sticky(backup))?;
    pair.send_stream(Client, stream).write(b"pending business")?;
    pair.send_stream(Client, stream).finish()?;
    let client_probe = pair.conn_mut(Client).start_path_probe(backup)?;
    let server_probe = pair.conn_mut(Server).start_path_probe(backup)?;
    pair.drive();
    assert!(pair.conn(Client).path_probe_acknowledged(backup, client_probe)?);
    assert!(pair.conn(Server).path_probe_acknowledged(backup, server_probe)?);
    for (side, before) in [(Client, client_before), (Server, server_before)] {
        let after = pair.path_stats(side, backup).unwrap();
        assert!(after.frame_rx.path_acks > before.frame_rx.path_acks);
        assert_eq!(after.frame_tx.stream, before.frame_tx.stream);
        assert_eq!(after.frame_tx.datagram, before.frame_tx.datagram);
    }
    assert_eq!(pair.streams(Server).accept(Dir::Uni), None);
    allowed.store(true, Ordering::SeqCst);
    pair.drive();
    assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
    let mut received = pair.recv_stream(Server, stream);
    let mut chunks = received.read(true)?;
    assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == b"pending business"[..]);
    let _ = chunks.finalize();
    Ok(())
}

#[test]
fn backup_returns_fresh_probe_acks_with_blackholed_available_primary_without_data() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let client_backup = pair.network_path(Server, backup)?.remote();
    let server_backup = pair.network_path(Client, backup)?.remote();
    let before_client = pair.path_stats(Client, backup).unwrap();
    let before_server = pair.path_stats(Server, backup).unwrap();
    // The primary remains Available in QUIC, but its real simulated carrier
    // no longer routes packets. Only the already validated backup still works.
    pair.routes = ManyToManyRouting::simple_symmetric([client_backup], [server_backup]).into();
    let client_probe = pair.conn_mut(Client).start_path_probe(backup)?;
    let server_probe = pair.conn_mut(Server).start_path_probe(backup)?;
    for side in [Client, Server] {
        let stream = pair.streams(side).open(Dir::Uni).unwrap();
        pair.send_stream(side, stream)
            .write(b"queued primary data")?;
    }
    let started = pair.time;
    let mut confirmed = false;
    for _ in 0..50 {
        pair.step();
        confirmed = pair
            .conn(Client)
            .path_probe_acknowledged(backup, client_probe)?
            && pair
                .conn(Server)
                .path_probe_acknowledged(backup, server_probe)?;
        if confirmed || pair.time.duration_since(started) > Duration::from_secs(1) {
            break;
        }
    }
    assert!(
        confirmed,
        "fresh backup probes must return before primary idle expiry"
    );
    for (side, before) in [(Client, before_client), (Server, before_server)] {
        let after = pair.path_stats(side, backup).unwrap();
        assert_eq!(after.frame_tx.stream, before.frame_tx.stream);
        assert_eq!(after.frame_rx.stream, before.frame_rx.stream);
        assert_eq!(after.frame_tx.datagram, before.frame_tx.datagram);
        assert_eq!(after.frame_rx.datagram, before.frame_rx.datagram);
        assert!(after.frame_rx.path_acks > before.frame_rx.path_acks);
    }
    Ok(())
}

#[test]
fn explicit_probe_never_acknowledges_gate_dropped_stream_packet() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};

    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    pair.set_path_status(Client, backup, PathStatus::Available)?;
    pair.set_path_status(Client, PathId::ZERO, PathStatus::Backup)?;
    pair.conn_mut(Server).start_path_probe(backup)?;
    pair.drive();
    let allowed = Arc::new(AtomicBool::new(false));
    let check = allowed.clone();
    pair.conn_mut(Server)
        .restrict_application_data_paths(move |_| check.load(Ordering::SeqCst));
    let stream = pair.streams(Client).open(Dir::Uni).unwrap();
    const MESSAGE: &[u8] = b"ordinary stream must survive a rejected probe packet";
    pair.send_stream(Client, stream).write(MESSAGE)?;
    pair.send_stream(Client, stream).finish()?;
    let watermark = pair.conn_mut(Client).start_path_probe(backup)?;
    let before = pair.path_stats(Client, backup).unwrap();
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("actual ordinary STREAM and fresh PING packet");
    assert!(pair.path_stats(Client, backup).unwrap().frame_tx.stream > before.frame_tx.stream);
    let ingress = pair.network_path(Server, backup)?;
    let mut response = Vec::new();
    let mut deliver = |pair: &mut ConnPair, when| {
        let event = pair.server.endpoint.handle(
            when,
            ingress,
            packet.transmit().ecn,
            bytes::BytesMut::from(&wire[..packet.transmit().size]),
            &mut response,
        );
        let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = event else {
            panic!("expected original connection's authenticated packet");
        };
        pair.conn_mut(Server).handle_event(event);
    };
    deliver(&mut pair, now);
    assert!(pair.streams(Server).accept(Dir::Uni).is_none());
    let after_ack_deadline = now + Duration::from_millis(50);
    pair.handle_timeout(Server, after_ack_deadline);
    assert!(
        pair.conn_mut(Server)
            .poll_transmit_with_socket(
                after_ack_deadline,
                std::num::NonZeroUsize::MIN,
                &mut Vec::new(),
            )
            .is_none(),
        "rejecting the whole STREAM/PING packet must not schedule an ACK"
    );
    assert!(
        !pair
            .conn(Client)
            .path_probe_acknowledged(backup, watermark)?
    );

    // A later qualification permits replay of the exact encrypted packet.
    // Rejection must not have consumed its packet number or ordinary data.
    allowed.store(true, Ordering::SeqCst);
    deliver(&mut pair, after_ack_deadline);
    assert_eq!(pair.streams(Server).accept(Dir::Uni), Some(stream));
    {
        let mut recv = pair.recv_stream(Server, stream);
        let mut chunks = recv.read(false)?;
        assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MESSAGE);
        let _ = chunks.finalize();
    }
    pair.time = after_ack_deadline;
    pair.drive();
    assert!(
        pair.conn(Client)
            .path_probe_acknowledged(backup, watermark)?
    );
    Ok(())
}

#[test]
fn default_same_path_path_ack_on_available_and_backup_without_business_leak() -> TestResult {
    let _guard = subscribe();
    let client_second = "[::1:2]:1".parse().unwrap();
    let server_second = "[::2:2]:1".parse().unwrap();
    let client_backup = "[::1:3]:1".parse().unwrap();
    let server_backup = "[::2:3]:1".parse().unwrap();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .disable_mtud_discovery()
        .with_routes(ManyToManyRouting::simple_symmetric(
            [Pair::CLIENT_ADDR, client_second, client_backup],
            [Pair::SERVER_ADDR, server_second, server_backup],
        ))
        .connect();
    pair.drive();

    let second = pair.open_path(
        Client,
        FourTuple {
            local_socket: None,
            remote: server_second,
            local_ip: Some(client_second.ip()),
        },
        PathStatus::Available,
    )?;
    let backup = pair.open_path(
        Client,
        FourTuple {
            local_socket: None,
            remote: server_backup,
            local_ip: Some(client_backup.ip()),
        },
        PathStatus::Backup,
    )?;
    pair.drive();
    pair.set_path_status(Server, second, PathStatus::Available)?;
    pair.set_path_status(Server, backup, PathStatus::Backup)?;
    pair.drive();

    // Queue business data on the server to verify Backup never leaks STREAM frames
    // when returning its own PATH_ACK.
    let srv_stream = pair.streams(Server).open(Dir::Uni).unwrap();
    pair.send_stream(Server, srv_stream)
        .write(b"server business payload")?;
    pair.send_stream(Server, srv_stream).finish()?;
    pair.drive();

    for target in [PathId::ZERO, second, backup] {
        let before: Vec<_> = [PathId::ZERO, second, backup]
            .into_iter()
            .map(|id| (id, pair.path_stats(Server, id).unwrap().frame_tx))
            .collect();
        pair.conn_mut(Client).ping_path(target)?;
        pair.drive();
        for (id, prev) in before {
            let after = pair.path_stats(Server, id).unwrap().frame_tx;
            if id == target {
                assert!(
                    after.path_acks > prev.path_acks,
                    "path {target} must emit its own same-path PATH_ACK"
                );
            } else {
                assert_eq!(
                    after.path_acks, prev.path_acks,
                    "path {id} must not hijack PATH_ACK belonging to healthy path {target}"
                );
            }
            if id == backup {
                assert_eq!(after.stream, prev.stream, "backup must not leak STREAM");
                assert_eq!(
                    after.datagram, prev.datagram,
                    "backup must not leak DATAGRAM"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn cross_path_ack_fallback_on_draining_and_abandoned_path() -> TestResult {
    let _guard = subscribe();
    let (mut pair, second) = backup_ack_pair();
    pair.set_path_status(Client, second, PathStatus::Available)?;
    pair.set_path_status(Server, second, PathStatus::Available)?;
    pair.drive();

    // Client sends an ack-eliciting packet on `second` and delivers it to Server.
    pair.conn_mut(Client).ping_path(second)?;
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("client ping on second path");
    let ingress = pair.network_path(Server, second)?;
    let mut response = Vec::new();
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        now,
        ingress,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated packet");
    };
    pair.conn_mut(Server).handle_event(event);

    // Server immediately abandons `second` before its delayed ACK fires.
    let before_primary = pair
        .path_stats(Server, PathId::ZERO)
        .unwrap()
        .frame_tx
        .path_acks;
    pair.conn_mut(Server)
        .close_path(now, second, crate::VarInt::from_u32(0))?;
    let after_ack_deadline = now + Duration::from_millis(30);
    pair.handle_timeout(Server, after_ack_deadline);
    let mut sent_on_primary = false;
    let primary_binding = pair.network_path(Server, PathId::ZERO)?;
    for _ in 0..8 {
        let mut buf = Vec::new();
        let Some(tx) = pair.conn_mut(Server).poll_transmit_with_socket(
            after_ack_deadline,
            std::num::NonZeroUsize::MIN,
            &mut buf,
        ) else {
            break;
        };
        if tx.network_path() == primary_binding {
            sent_on_primary = true;
        }
    }
    assert!(sent_on_primary);
    assert!(
        pair.path_stats(Server, PathId::ZERO)
            .unwrap()
            .frame_tx
            .path_acks
            > before_primary,
        "abandoning/draining path must allow PathId::ZERO to piggyback fallback PATH_ACK"
    );
    Ok(())
}

#[test]
fn cross_path_ack_fallback_on_stalled_path_without_premature_hijack() -> TestResult {
    let _guard = subscribe();
    let (mut pair, backup) = backup_ack_pair();
    let primary_binding = pair.network_path(Server, PathId::ZERO)?;
    let backup_binding = pair.network_path(Server, backup)?;

    // Deliver one ack-eliciting packet on `backup` to the server.
    pair.conn_mut(Client).ping_path(backup)?;
    let now = pair.time;
    let mut wire = Vec::new();
    let packet = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("client ping on backup");
    assert_eq!(packet.network_path(), pair.network_path(Client, backup)?);
    let mut response = Vec::new();
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        now,
        backup_binding,
        packet.transmit().ecn,
        bytes::BytesMut::from(&wire[..packet.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated backup packet");
    };
    pair.conn_mut(Server).handle_event(event);

    // Block `backup` writes transiently while `PathId::ZERO` remains writable.
    // Before the stall timeout expires, `PathId::ZERO` must NOT hijack `backup`'s PATH_ACK.
    let before_primary_acks = pair
        .path_stats(Server, PathId::ZERO)
        .unwrap()
        .frame_tx
        .path_acks;
    let before_backup_acks = pair.path_stats(Server, backup).unwrap().frame_tx.path_acks;
    let early = now + Duration::from_millis(25);
    pair.handle_timeout(Server, early);
    let mut buf = Vec::new();
    let early_tx = pair.conn_mut(Server).poll_transmit_with_socket_options(
        early,
        NonZeroUsize::new(1).unwrap(),
        &mut buf,
        &mut |binding| (binding == primary_binding).then_some(NonZeroUsize::MIN),
    );
    assert!(
        early_tx.is_none(),
        "transient send blockage before stall threshold must not trigger cross-path ACK hijack"
    );
    assert_eq!(
        pair.path_stats(Server, PathId::ZERO)
            .unwrap()
            .frame_tx
            .path_acks,
        before_primary_acks
    );

    // An AckFallback timer must be armed so a permanently stalled backup cannot deadlock.
    let stall_deadline = pair
        .conn(Server)
        .poll_timeout()
        .expect("AckFallback timer must be armed for pending stalled PATH_ACK");
    assert!(
        stall_deadline >= now + Duration::from_millis(50),
        "fallback timer must wait at least 2 * max_ack_delay"
    );
    pair.handle_timeout(Server, stall_deadline);
    buf.clear();
    let fallback_tx = pair
        .conn_mut(Server)
        .poll_transmit_with_socket_options(
            stall_deadline,
            NonZeroUsize::new(1).unwrap(),
            &mut buf,
            &mut |binding| (binding == primary_binding).then_some(NonZeroUsize::MIN),
        )
        .expect("once stalled past threshold, healthy PathId::ZERO must emit fallback PATH_ACK");
    assert_eq!(fallback_tx.network_path(), primary_binding);
    assert!(
        pair.path_stats(Server, PathId::ZERO)
            .unwrap()
            .frame_tx
            .path_acks
            > before_primary_acks
    );
    assert_eq!(
        pair.path_stats(Server, backup).unwrap().frame_tx.path_acks,
        before_backup_acks
    );

    // Deliver the fallback PATH_ACK to the client on PathId::ZERO and verify
    // the backup packet is acknowledged with no deadlock.
    let client_primary_binding = pair.network_path(Client, PathId::ZERO)?;
    response.clear();
    let Some(crate::DatagramEvent::ConnectionEvent(_, client_event)) = pair.client.endpoint.handle(
        stall_deadline + Duration::from_millis(1),
        client_primary_binding,
        fallback_tx.transmit().ecn,
        bytes::BytesMut::from(&buf[..fallback_tx.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated fallback ACK");
    };
    pair.conn_mut(Client).handle_event(client_event);
    assert_eq!(
        pair.path_stats(Client, backup).unwrap().bytes_in_flight,
        0,
        "client must clear in-flight bytes upon cross-path fallback PATH_ACK"
    );
    Ok(())
}

#[test]
fn backup_path_does_not_steal_stalled_path_ack() -> TestResult {
    // Keep the Backup below the PTO threshold to exercise the status gate independently.
    assert_stalled_path_sends_own_ack(PathStatus::Backup, 0)
}

#[test]
fn stalled_available_path_does_not_steal_stalled_path_ack() -> TestResult {
    assert_stalled_path_sends_own_ack(PathStatus::Available, 2)
}

fn assert_stalled_path_sends_own_ack(primary_status: PathStatus, primary_pto: u32) -> TestResult {
    let _guard = subscribe();
    let (mut pair, second) = backup_ack_pair();
    assert_eq!(second, PathId(1));
    pair.set_path_status(Client, second, PathStatus::Available)?;
    pair.set_path_status(Server, second, PathStatus::Available)?;
    pair.set_path_status(Server, PathId::ZERO, primary_status)?;
    pair.drive();

    // Deliver a PING on path 1 without polling the server's transmit loop yet.
    let now = pair.time;
    let second_binding = pair.network_path(Server, second)?;
    let mut wire = Vec::new();
    pair.conn_mut(Client).ping_path(second)?;
    let ping = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, NonZeroUsize::MIN, &mut wire)
        .expect("client ping on path 1");
    assert_eq!(ping.network_path(), pair.network_path(Client, second)?);
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        now,
        second_binding,
        ping.transmit().ecn,
        bytes::BytesMut::from(&wire[..ping.transmit().size]),
        &mut Vec::new(),
    ) else {
        panic!("expected authenticated ping on path 1");
    };
    pair.conn_mut(Server).handle_event(event);
    let ack_time = now + Duration::from_millis(25);
    pair.handle_timeout(Server, ack_time);
    pair.conn_mut(Server)
        .set_path_pto_count_for_test(PathId::ZERO, primary_pto);
    pair.conn_mut(Server).set_path_pto_count_for_test(second, 2);

    let primary_before = pair
        .path_stats(Server, PathId::ZERO)
        .unwrap()
        .frame_tx
        .path_acks;
    let second_before = pair.path_stats(Server, second).unwrap().frame_tx.path_acks;
    // Both bindings remain writable, and path 0 is visited first in the regular send loop.
    wire.clear();
    let ack = pair
        .conn_mut(Server)
        .poll_transmit_with_socket(ack_time, NonZeroUsize::MIN, &mut wire)
        .expect("path 1 still has an ACK to send");
    assert_eq!(
        pair.path_stats(Server, PathId::ZERO)
            .unwrap()
            .frame_tx
            .path_acks,
        primary_before,
        "path 0 must not consume path 1's ACK"
    );
    assert_eq!(ack.network_path(), second_binding);
    assert_eq!(
        pair.path_stats(Server, second).unwrap().frame_tx.path_acks,
        second_before + 1,
        "path 1 must send its own PATH_ACK"
    );
    Ok(())
}

#[test]
fn cross_path_ack_isolates_rtt_and_bbr3_without_packet_leak() -> TestResult {
    let _guard = subscribe();
    let client_fast = "[::1:2]:1".parse().unwrap();
    let server_fast = "[::2:2]:1".parse().unwrap();
    let mut bbr_transport = TransportConfig::default();
    bbr_transport.max_concurrent_multipath_paths(4);
    bbr_transport.mtu_discovery_config(None);
    bbr_transport.congestion_controller_factory(Arc::new(crate::congestion::Bbr3Config::default()));

    let mut routes = ManyToManyRouting::simple_symmetric(
        [Pair::CLIENT_ADDR, client_fast],
        [Pair::SERVER_ADDR, server_fast],
    );
    routes.set_latency(Duration::from_millis(10));

    let mut pair = ConnPair::builder()
        .with_transport_cfg(bbr_transport)
        .with_routes(routes)
        .connect();
    pair.drive();

    // Open a clean Data-only Available path `fast` and route business traffic over it
    // while keeping `fallback = PathId::ZERO` healthy as the cross-path fallback carrier.
    let fallback = PathId::ZERO;
    let fast = pair.open_path(
        Client,
        FourTuple {
            local_socket: None,
            remote: server_fast,
            local_ip: Some(client_fast.ip()),
        },
        PathStatus::Available,
    )?;
    pair.drive();
    pair.set_path_status(Server, fast, PathStatus::Available)?;
    pair.set_path_status(Client, fallback, PathStatus::Backup)?;
    pair.set_path_status(Server, fallback, PathStatus::Backup)?;
    pair.drive();

    // Establish stable 20ms RTT and clean BBRv3 baseline on `fast`.
    let warmup_stream = pair.streams(Client).open(Dir::Uni).unwrap();
    pair.send_stream(Client, warmup_stream)
        .write(&[0x5a; 4_096])?;
    pair.send_stream(Client, warmup_stream).finish()?;
    pair.drive();

    let baseline = pair.path_stats(Client, fast).unwrap();
    assert_eq!(baseline.bytes_in_flight, 0);
    assert_eq!(
        pair.conn(Client).path_congestion_tracked_packets_len(fast),
        Some(0)
    );
    assert!(
        baseline
            .min_rtt
            .is_some_and(|r| r <= Duration::from_millis(30)),
        "fast path baseline min_rtt should reflect 20ms RTT, got {:?}",
        baseline.min_rtt
    );

    // Promote `fallback` back to Available so it can carry fallback PATH_ACKs.
    pair.set_path_status(Client, fallback, PathStatus::Available)?;
    pair.set_path_status(Server, fallback, PathStatus::Available)?;
    pair.drive();

    // Send a new ack-eliciting packet exclusively on `fast` and deliver it to Server.
    let send_time = pair.time;
    pair.conn_mut(Client).ping_path(fast)?;
    let mut wire = Vec::new();
    let tx = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(send_time, std::num::NonZeroUsize::MIN, &mut wire)
        .expect("fast path ping");
    let client_fast_binding = pair.network_path(Client, fast)?;
    assert_eq!(tx.network_path(), client_fast_binding);

    let before_cross_ack = pair.path_stats(Client, fast).unwrap();
    assert!(before_cross_ack.bytes_in_flight > 0);
    assert_eq!(
        pair.conn(Client).path_congestion_tracked_packets_len(fast),
        Some(1)
    );

    let server_recv_time = send_time + Duration::from_millis(10);
    let server_fast_binding = pair.network_path(Server, fast)?;
    let server_fallback_binding = pair.network_path(Server, fallback)?;
    let mut response = Vec::new();
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        server_recv_time,
        server_fast_binding,
        tx.transmit().ecn,
        bytes::BytesMut::from(&wire[..tx.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated fast path ping");
    };
    pair.conn_mut(Server).handle_event(event);

    // First timer is MaxAckDelay (before AckFallback): `fallback` must still not hijack.
    let first_deadline = pair
        .conn(Server)
        .poll_timeout()
        .expect("server must arm MaxAckDelay timer");
    pair.handle_timeout(Server, first_deadline);
    let mut ack_wire = Vec::new();
    assert!(
        pair.conn_mut(Server)
            .poll_transmit_with_socket_options(
                first_deadline,
                NonZeroUsize::new(1).unwrap(),
                &mut ack_wire,
                &mut |binding| (binding == server_fallback_binding).then_some(NonZeroUsize::MIN),
            )
            .is_none(),
        "MaxAckDelay alone must not trigger premature cross-path fallback ACK"
    );

    // Next timer is AckFallback: once expired, Server emits `fast`'s PATH_ACK on `fallback`.
    let fallback_deadline = pair
        .conn(Server)
        .poll_timeout()
        .expect("server must arm AckFallback timer");
    pair.handle_timeout(Server, fallback_deadline);
    ack_wire.clear();
    let fallback_ack = pair
        .conn_mut(Server)
        .poll_transmit_with_socket_options(
            fallback_deadline,
            NonZeroUsize::new(1).unwrap(),
            &mut ack_wire,
            &mut |binding| (binding == server_fallback_binding).then_some(NonZeroUsize::MIN),
        )
        .expect("server must emit fallback PATH_ACK on fallback path");
    assert_eq!(fallback_ack.network_path(), server_fallback_binding);

    // Inject severe 400ms cross-path latency/jitter when delivering the fallback PATH_ACK
    // on `fallback` to Client.
    let delayed_arrival = send_time + Duration::from_millis(400);
    let client_fallback_binding = pair.network_path(Client, fallback)?;
    response.clear();
    let Some(crate::DatagramEvent::ConnectionEvent(_, ack_event)) = pair.client.endpoint.handle(
        delayed_arrival,
        client_fallback_binding,
        fallback_ack.transmit().ecn,
        bytes::BytesMut::from(&ack_wire[..fallback_ack.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated cross-path fallback PATH_ACK");
    };
    pair.conn_mut(Client).handle_event(ack_event);

    let after_cross_ack = pair.path_stats(Client, fast).unwrap();
    assert_eq!(
        after_cross_ack.bytes_in_flight, 0,
        "cross-path PATH_ACK must still release in-flight bytes on fast path"
    );
    assert_eq!(
        pair.conn(Client).path_congestion_tracked_packets_len(fast),
        Some(0),
        "Bbr3::packets must reclaim cross-path acknowledged packets without leaking"
    );
    assert_eq!(
        after_cross_ack.rtt, before_cross_ack.rtt,
        "400ms cross-path fallback PATH_ACK must not pollute fast path sRTT"
    );
    assert_eq!(
        after_cross_ack.min_rtt, before_cross_ack.min_rtt,
        "400ms cross-path fallback PATH_ACK must not pollute fast path min_rtt"
    );
    assert_eq!(
        after_cross_ack.cwnd, before_cross_ack.cwnd,
        "400ms cross-path fallback PATH_ACK must not pollute fast path BBRv3 cwnd"
    );

    // Verify fast path continues healthy same-path RTT/BBRv3 operation afterward.
    pair.time = delayed_arrival + Duration::from_millis(1);
    pair.conn_mut(Client).ping_path(fast)?;
    pair.drive();
    let after_same_path = pair.path_stats(Client, fast).unwrap();
    assert_eq!(after_same_path.bytes_in_flight, 0);
    assert_eq!(
        pair.conn(Client).path_congestion_tracked_packets_len(fast),
        Some(0)
    );
    assert!(
        after_same_path.rtt < Duration::from_millis(50),
        "fast path sRTT must remain ~20ms after subsequent same-path ACK, got {:?}",
        after_same_path.rtt
    );
    Ok(())
}

#[test]
fn path_status_seq_survives_cross_ip_migration() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder().enable_multipath().connect();

    // Advance both local and remote PATH_STATUS sequences on PathId::ZERO before migration.
    pair.set_path_status(Server, PathId::ZERO, PathStatus::Backup)?;
    pair.drive();
    pair.set_path_status(Server, PathId::ZERO, PathStatus::Available)?;
    pair.drive();
    pair.set_path_status(Server, PathId::ZERO, PathStatus::Backup)?;
    pair.drive();

    pair.set_path_status(Client, PathId::ZERO, PathStatus::Backup)?;
    pair.drive();
    pair.set_path_status(Client, PathId::ZERO, PathStatus::Available)?;
    pair.drive();

    assert_eq!(
        pair.remote_path_status(Client, PathId::ZERO),
        Some(PathStatus::Backup)
    );
    assert_eq!(
        pair.remote_path_status(Server, PathId::ZERO),
        Some(PathStatus::Available)
    );

    // Deliver an authenticated packet from a different client IP to Server, forcing
    // Server's `migrate()` onto the cross-IP `PathData::new` branch.
    let prior = pair.network_path(Server, PathId::ZERO)?;
    let migrated_ip = match prior.remote().ip() {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d.wrapping_add(1)))
        }
        std::net::IpAddr::V6(_) => "::2".parse()?,
    };
    let migrated_remote = SocketAddr::new(migrated_ip, prior.remote().port());
    let migrated_tuple = FourTuple::new(migrated_remote, prior.local_ip());
    assert_ne!(prior.remote().ip(), migrated_remote.ip());

    pair.conn_mut(Client).ping_path(PathId::ZERO)?;
    let now = pair.time;
    let mut ping_wire = Vec::new();
    let ping_tx = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, NonZeroUsize::MIN, &mut ping_wire)
        .expect("client ping packet");
    let mut response = Vec::new();
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        now,
        migrated_tuple,
        ping_tx.transmit().ecn,
        bytes::BytesMut::from(&ping_wire[..ping_tx.transmit().size]),
        &mut response,
    ) else {
        panic!("expected authenticated connection event on migrated client IP");
    };
    pair.conn_mut(Server).handle_event(event);
    assert_eq!(
        pair.network_path(Server, PathId::ZERO)?.remote(),
        migrated_remote
    );

    // Server must preserve both local and remote PATH_STATUS state across cross-IP migration.
    assert_eq!(pair.path_status(Server, PathId::ZERO)?, PathStatus::Backup);
    assert_eq!(
        pair.remote_path_status(Server, PathId::ZERO),
        Some(PathStatus::Available)
    );

    // Subsequent status update from Server must carry a higher sequence number than the
    // pre-migration sequence so Client accepts it rather than dropping it as stale.
    // Exchange Server's PATH_CHALLENGE and Client's PATH_RESPONSE so the migrated address
    // passes validation and lifts anti-amplification before Server sends PATH_STATUS_AVAILABLE.
    pair.set_path_status(Server, PathId::ZERO, PathStatus::Available)?;
    let client_incoming = pair.network_path(Client, PathId::ZERO)?;
    for _round in 0..4 {
        let mut progressed = false;
        while let Some(tx) = {
            let mut wire = Vec::new();
            pair.conn_mut(Server)
                .poll_transmit_with_socket(now, NonZeroUsize::MIN, &mut wire)
                .map(|t| (t.transmit().size, t.transmit().ecn, wire))
        } {
            let (size, ecn, wire) = tx;
            let mut resp = Vec::new();
            if let Some(crate::DatagramEvent::ConnectionEvent(_, ev)) = pair.client.endpoint.handle(
                now,
                client_incoming,
                ecn,
                bytes::BytesMut::from(&wire[..size]),
                &mut resp,
            ) {
                pair.conn_mut(Client).handle_event(ev);
                progressed = true;
            }
        }
        while let Some(tx) = {
            let mut wire = Vec::new();
            pair.conn_mut(Client)
                .poll_transmit_with_socket(now, NonZeroUsize::MIN, &mut wire)
                .map(|t| (t.transmit().size, t.transmit().ecn, wire))
        } {
            let (size, ecn, wire) = tx;
            let mut resp = Vec::new();
            if let Some(crate::DatagramEvent::ConnectionEvent(_, ev)) = pair.server.endpoint.handle(
                now,
                migrated_tuple,
                ecn,
                bytes::BytesMut::from(&wire[..size]),
                &mut resp,
            ) {
                pair.conn_mut(Server).handle_event(ev);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    assert_eq!(
        pair.remote_path_status(Client, PathId::ZERO),
        Some(PathStatus::Available),
        "post-migration PATH_STATUS update must not be dropped due to reset local_seq"
    );
    Ok(())
}

#[test]
fn independent_family_out_of_order_reach_out_arms_retry_timer() -> TestResult {
    let _guard = subscribe();
    let mut pair = ConnPair::builder()
        .enable_multipath()
        .enable_nat_traversal()
        .connect();
    pair.conn_mut(Client).defer_probes_for_new_nat_addresses();
    pair.conn_mut(Server).defer_probes_for_new_nat_addresses();

    let client_v6: SocketAddr = "[2001:db8::10]:4000".parse()?;
    let client_v4: SocketAddr = "198.51.100.10:4000".parse()?;
    pair.add_nat_traversal_address(Client, client_v6)?;
    pair.add_nat_traversal_address(Client, client_v4)?;
    pair.drive();

    // Round 1 (IPv6): capture the wire datagram carrying REACH_OUT(round=1, v6) without
    // delivering it to Server yet.
    let now = pair.time;
    pair.conn_mut(Client)
        .initiate_nat_traversal_round_for_family(now, true, |_| false)?;
    let mut delayed_v6_wire = Vec::new();
    let delayed_v6_tx = pair
        .conn_mut(Client)
        .poll_transmit_with_socket(now, NonZeroUsize::MIN, &mut delayed_v6_wire)
        .expect("client must transmit round-1 IPv6 REACH_OUT");
    let delayed_v6_size = delayed_v6_tx.transmit().size;
    let delayed_v6_ecn = delayed_v6_tx.transmit().ecn;

    // Round 2 (IPv4): let Server receive REACH_OUT(round=2, v4) first and exhaust its
    // IPv4 probe retries so `server.current_round() == 2` and retry timer is disarmed.
    pair.conn_mut(Client)
        .initiate_nat_traversal_round_for_family(now, false, |_| false)?;
    pair.drive();
    let server_challenges_after_v4 = pair.stats(Server).frame_tx.path_challenge;

    // Deliver the delayed round-1 IPv6 REACH_OUT out of order to Server.
    let server_incoming = pair.network_path(Server, PathId::ZERO)?;
    let deliver_time = pair.time;
    let mut response = Vec::new();
    let Some(crate::DatagramEvent::ConnectionEvent(_, event)) = pair.server.endpoint.handle(
        deliver_time,
        server_incoming,
        delayed_v6_ecn,
        bytes::BytesMut::from(&delayed_v6_wire[..delayed_v6_size]),
        &mut response,
    ) else {
        panic!("expected authenticated connection event for delayed REACH_OUT");
    };
    pair.conn_mut(Server).handle_event(event);

    // Server must send the initial probe AND arm NatTraversalProbeRetry so all retry
    // attempts fire for the out-of-order IPv6 family round.
    pair.drive();
    let v6_probes_sent = pair.stats(Server).frame_tx.path_challenge - server_challenges_after_v4;
    assert!(
        v6_probes_sent > 1,
        "out-of-order family REACH_OUT must arm NatTraversalProbeRetry and send retries, got {v6_probes_sent}"
    );
    Ok(())
}

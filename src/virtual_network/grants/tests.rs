use super::*;
use crate::{
    native_member_services::{
        datagram_scheduler::test_support::{MockSink, frame, next},
        tests::member_pair,
    },
    virtual_network::tests::{approve_test_route, policy_fixture},
};
use tokio::time::timeout;

#[tokio::test]
async fn restored_pin_needs_service_and_losing_it_recalls_both_roles() {
    let (client, server, _tx, rx) = member_pair().await;
    let peer = rx.remote_id();
    let stable = rx.stable_id();
    let consumer = crate::genesis_recovery::endpoint_key(peer).unwrap();
    let (anchor, mut access, signer) = policy_fixture(consumer);
    let id = approve_test_route(anchor, &mut access, &signer, "office");
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    let (driver, host) = tun::InMemoryTun::new(TunConfig::default());
    let lan = tun::PhysicalSubnetInfo {
        cidr: "192.168.1.0/24".parse().unwrap(),
        interface_name: "test-lan".into(),
        interface_index: 42,
        local_ip: Ipv4Addr::new(192, 168, 1, 20),
        on_link: true,
        metric: 10,
    };
    host.set_physical_subnets(vec![lan.clone()]).unwrap();
    let pin = LanInterfaceBinding::from(&tun::ExitCandidate::from(lan));
    let settings = LocalSettings {
        enabled: true,
        offer_interfaces: BTreeMap::from([(id.to_hex(), pin)]),
        ..Default::default()
    };
    let image = serde_json::json!({"records": [], "local": {"virtual_network": settings}});
    std::fs::write(node.directory.join("services.records"), image.to_string()).unwrap();
    let vn = NativeVirtualNetwork::open(&node, &access, false, false).unwrap();
    vn.state.lock().unwrap().requires_service = true;
    vn.gate.update_authorization(
        [
            *node.status().node_id.as_bytes(),
            *access.local.as_bytes(),
            *peer.as_bytes(),
        ],
        [],
    );
    let (started, mut attempts) = mpsc::unbounded_channel();
    let scheduler = DatagramScheduler::spawn(
        MockSink {
            started,
            recalled: Arc::default(),
        },
        CancellationToken::new(),
    );
    vn.register_peer_connection(peer, &rx, scheduler.clone());
    let snapshot = || vn.control_snapshot(peer, stable).unwrap();
    vn.install_test_tun(Arc::new(driver), false).await;
    assert!(vn.status().enabled);
    assert!(!vn.status().running);
    assert!(!vn.state.lock().unwrap().exits.has_leases());
    assert!(!snapshot().advertises_handles());

    vn.set_service_mode(true);
    vn.reconcile_after_update().await.unwrap();
    let active = snapshot();
    assert!(active.l1_handle.is_some());
    assert!(active.ready_offers.contains(&id));
    let tag = VnSendTag {
        policy_epoch: vn.policy_epoch.load(Ordering::Acquire),
        offer_id: Some(id),
        route_id: Some("office".into()),
        lan_target: Some((Ipv4Addr::new(192, 168, 1, 9), VnProto::Udp, Some(53))),
        l1_flow: None,
    };
    assert!(scheduler.enqueue_normal(vec![frame(b"provider reply")], tag.clone()));
    let (_, mut pending) = next(&mut attempts).await;
    assert!(scheduler.enqueue_normal(
        vec![frame(b"consumer request")],
        VnSendTag {
            offer_id: None,
            route_id: None,
            lan_target: None,
            ..tag
        }
    ));
    vn.set_service_mode(false);
    assert!(!snapshot().advertises_handles());
    assert!(!vn.state.lock().unwrap().exits.has_leases());
    timeout(Duration::from_secs(2), pending.closed())
        .await
        .unwrap();
    let stats = scheduler.stats();
    assert_eq!(stats.normal_cancelled_inflight, 1);
    assert_eq!(stats.normal_purged_revoked, 1);
    assert_eq!(stats.normal_queued_packets, 0);
    vn.close().await;
    tokio::join!(client.close(), server.close());
}

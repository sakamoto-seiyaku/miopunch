//! Exercise the public active lookup with real, changing mDNS advertisements.
use std::{net::Ipv4Addr, time::Duration};

use futures_util::StreamExt;
use iroh::address_lookup::{AddressLookup, Error, Item};
use iroh_base::{EndpointId, SecretKey};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout, timeout_at},
};

// Public RFC 8032 test-vector identity, encoded as the mDNS peer label.
const PEER: &str = "25njqamcweflpvkl73j4szahhihoc4xt3ktcgjnpaingr5yhkena";

#[tokio::test]
async fn stopped_discovery_instances_leave_no_gc_retry_tasks_in_the_same_runtime() {
    let runtime = tokio::runtime::Handle::current();
    let before = runtime.metrics().num_alive_tasks();
    for round in 0..4 {
        let lookup = MdnsAddressLookup::builder()
            .service_name(format!("gc-stop-{}-{round}", std::process::id()))
            .advertise(false)
            .build(SecretKey::from_bytes(&[round; 32]).public())
            .unwrap();
        let subscription = lookup.subscribe().await;
        // Let the guardian and its updater start before shutting down each
        // public discovery instance, while retaining this runtime.
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(subscription);
        drop(lookup);
    }
    // This exceeds both the ordinary 10s cadence and the interactive cadence.
    // A leaked GC timer would retry its dead mailbox every 10ms indefinitely.
    tokio::time::sleep(Duration::from_secs(13)).await;
    let after = runtime.metrics().num_alive_tasks();
    eprintln!("MDNS_STOP_GC instances=4 waited_ms=13000 tasks_before={before} tasks_after={after}");
    assert_eq!(after, before, "stopped discovery must leave no timer tasks");
}

#[tokio::test]
async fn active_discovery_still_expires_a_peer_after_other_instances_stop() {
    let service = format!("gc-live-{}", std::process::id());
    let lookup = MdnsAddressLookup::builder()
        .service_name(&service)
        .advertise(false)
        .build(SecretKey::from_bytes(&[3; 32]).public())
        .unwrap();
    let mut subscription = lookup.subscribe().await;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    socket.set_multicast_loop_v4(true).unwrap();
    socket.send_to(&advertisement(&service, 10000), (Ipv4Addr::new(224, 0, 0, 251), 5353)).await.unwrap();
    let peer: EndpointId = PEER.parse().unwrap();
    assert!(matches!(timeout(Duration::from_secs(2), subscription.next()).await.unwrap().unwrap(),
        DiscoveryEvent::Discovered { endpoint_info, .. } if endpoint_info.endpoint_id == peer));
    // Fill many active resolver mailboxes while the cleanup deadline is live.
    let mut queries = Vec::new();
    for _ in 0..160 {
        let mut query = lookup.resolve(peer).unwrap();
        assert!(query.next().await.is_some());
        queries.push(query);
    }
    let expired = timeout(Duration::from_secs(5), async {
        loop {
            if matches!(subscription.next().await.unwrap(), DiscoveryEvent::Expired { endpoint_id } if endpoint_id == peer) {
                break;
            }
        }
    }).await;
    expired.expect("the live updater must expire a peer despite busy query mailboxes");
    eprintln!("MDNS_ACTIVE_GC peer_expired=true active_queries={}", queries.len());
}

fn dns_name(labels: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for label in labels {
        bytes.push(label.len() as u8);
        bytes.extend_from_slice(label.as_bytes());
    }
    bytes.push(0);
    bytes
}

fn dns_record(packet: &mut Vec<u8>, name: &[u8], kind: u16, body: &[u8]) {
    packet.extend_from_slice(name);
    packet.extend_from_slice(&kind.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes()); // IN
    packet.extend_from_slice(&0u32.to_be_bytes()); // Same TTL as swarm-discovery.
    packet.extend_from_slice(&(body.len() as u16).to_be_bytes());
    packet.extend_from_slice(body);
}

fn advertisement(service: &str, port: u16) -> Vec<u8> {
    let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 1];
    let target = dns_name(&["owned-mdns-peer", "local"]);
    let mut srv = vec![0; 4];
    srv.extend_from_slice(&port.to_be_bytes());
    srv.extend_from_slice(&target);
    dns_record(
        &mut packet,
        &dns_name(&[PEER, &format!("_{service}"), "_udp", "local"]),
        33,
        &srv,
    );
    dns_record(&mut packet, &target, 1, &Ipv4Addr::LOCALHOST.octets());
    packet
}

fn item_port(item: Result<Item, Error>) -> u16 {
    item.unwrap()
        .endpoint_info()
        .data
        .ip_addrs()
        .next()
        .unwrap()
        .port()
}

#[tokio::test]
async fn slow_active_resolve_preserves_other_queries_timeout_and_latest_address() {
    let service = format!("slow-resolve-{}", std::process::id());
    let lookup = MdnsAddressLookup::builder()
        .service_name(&service)
        .advertise(false)
        .build(SecretKey::from_bytes(&[0; 32]).public())
        .unwrap();
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    socket.set_multicast_loop_v4(true).unwrap();
    let destination = (Ipv4Addr::new(224, 0, 0, 251), 5353);
    let mut passive = lookup.subscribe().await;
    socket
        .send_to(&advertisement(&service, 10000), destination)
        .await
        .unwrap();
    let event = timeout(Duration::from_secs(2), passive.next())
        .await
        .expect("the real mDNS packet must reach the lookup actor")
        .unwrap();
    let peer: EndpointId = PEER.parse().unwrap();
    assert!(
        matches!(event, DiscoveryEvent::Discovered { endpoint_info, .. } if endpoint_info.endpoint_id == peer)
    );

    // Initial interface setup can outlive the first advertisement. Confirm a
    // fresh update after startup before measuring this query's own ten seconds.
    let mut fast = lookup.resolve(peer).unwrap();
    socket
        .send_to(&advertisement(&service, 10001), destination)
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if item_port(fast.next().await.unwrap()) == 10001 {
                break;
            }
        }
    })
    .await
    .expect("a fresh advertisement must reach the normal active resolve");
    let mut slow = lookup.resolve(peer).unwrap();
    assert_eq!(item_port(slow.next().await.unwrap()), 10001);
    let missing_id = SecretKey::from_bytes(&[2; 32]).public();
    let mut missing = lookup.resolve(missing_id).unwrap();
    let started = Instant::now();
    let missing = tokio::spawn(async move { missing.next().await });
    for update in 1..=20 {
        socket
            .send_to(&advertisement(&service, 10001 + update), destination)
            .await
            .unwrap();
        let item = timeout(Duration::from_secs(1), fast.next())
            .await
            .expect("fast reader must observe each distinct address before overflow")
            .unwrap();
        assert_eq!(item_port(item), 10001 + update);
    }
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "fill the slow reader before its ten-second lookup expires"
    );
    socket
        .send_to(&advertisement(&service, 10022), destination)
        .await
        .unwrap();
    let fast_update = timeout(Duration::from_secs(1), fast.next())
        .await
        .map(|item| item.map(item_port));
    let mut companion = lookup.resolve(peer).unwrap();
    let companion_update = timeout(Duration::from_secs(1), companion.next())
        .await
        .map(|item| item.map(item_port));
    let expired = timeout_at(started + Duration::from_secs(11), missing).await;
    let timed_out_normally = matches!(&expired, Ok(Ok(None)));
    eprintln!(
        "MDNS_SLOW_ACTIVE updates=21 fast={fast_update:?} companion={companion_update:?} unrelated_timeout={timed_out_normally} elapsed_ms={}",
        started.elapsed().as_millis()
    );
    assert!(
        timed_out_normally,
        "a slow lookup must not prevent another lookup's ten-second timeout"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(9500),
        "the unrelated query must retain the existing ten-second lookup window"
    );
    assert_eq!(fast_update.unwrap(), Some(10022));
    assert_eq!(companion_update.unwrap(), Some(10022));
    let mut final_updates = Vec::new();
    while let Some(item) = timeout(Duration::from_secs(1), slow.next())
        .await
        .expect("expired slow stream must finish after its last retained address")
    {
        final_updates.push(item_port(item));
    }
    assert_eq!(
        final_updates.last(),
        Some(&10022),
        "a slow reader retains the newest usable address through timeout"
    );
    assert!(
        final_updates.len() <= 20,
        "the slow query retains a bounded number of snapshots"
    );
}

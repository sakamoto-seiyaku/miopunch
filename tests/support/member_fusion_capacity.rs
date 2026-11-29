//! Long-lived application streams and protected repair share one admitted session.
use super::*;
use super::udp::{Dials, OriginalStream};

#[tokio::test]
async fn long_lived_business_capacity_keeps_original_path_repair_available() {
    let service = relay().await;
    let url = service.http_url().unwrap();
    let root = tempfile::tempdir().unwrap();
    let (provider, _) = admitted_pair(root.path(), &url).await;
    let consumer = NativeNetwork::open(root.path().join("joining")).await.unwrap();
    for node in [&provider, &consumer] {
        let mut resources = node.resource_configuration().unwrap();
        resources.maintenance.standby_member_limit = Some(0);
        node.save_resource_configuration(&resources).unwrap();
    }
    let dials = [Dials::default(), Dials::default()];
    let provider = provider.maintain_application_network(Ipv4Addr::LOCALHOST, |builder| {
        builder.hooks(dials[0].clone())
    }).await.unwrap();
    let consumer = consumer.maintain_application_network(Ipv4Addr::LOCALHOST, |builder| {
        builder.hooks(dials[1].clone())
    }).await.unwrap();
    let (out, incoming) = time::timeout(SETUP, async {
        tokio::join!(
            consumer.connect_member(EndpointAddr::new(provider.endpoint().id()).with_relay_url(url)),
            provider.accept_member(),
        )
    }).await.unwrap();
    let connections = [out.unwrap(), incoming.unwrap().unwrap()];
    let ids = connections.each_ref().map(MemberConnection::stable_id);
    let repair = || connections[0].repair_path_until(
        Instant::now() + Duration::from_secs(1), CancellationToken::new(),
    );
    repair().await.expect("protected original repair works before business saturation");
    let mut held = Vec::new();
    for index in 0..128 {
        match time::timeout(Duration::from_millis(250), OriginalStream::open(
            &connections[0], &connections[1], index,
        )).await {
            Ok(stream) => held.push(stream),
            Err(_) => break,
        }
    }
    assert!(held.len() >= 90 && held.len() <= 100,
        "the default shared session backpressures a normal long-lived workload: {}", held.len());
    let before = dials.each_ref().map(|dials| dials.0.load(std::sync::atomic::Ordering::Relaxed));
    let start = Instant::now();
    let mut repaired = repair().await;
    if repaired.is_ok() {
        for round in 1..=4 {
            let (result, ()) = tokio::join!(repair(), async {
                for (index, stream) in held.iter_mut().take(4).enumerate() {
                    stream.round_trip(round * 100 + index as u64).await;
                }
            });
            repaired = result;
            if repaired.is_err() {
                break;
            }
        }
    }
    let elapsed = start.elapsed();
    for (index, stream) in held.iter_mut().enumerate() {
        time::timeout(SETUP, stream.round_trip(1_000 + index as u64)).await.unwrap();
    }
    assert_eq!(connections.each_ref().map(MemberConnection::stable_id), ids);
    assert_eq!(dials.each_ref().map(|dials| dials.0.load(std::sync::atomic::Ordering::Relaxed)), before,
        "business pressure must not create another connection for repair");
    eprintln!("MEMBER_STREAM_CAPACITY held={} repaired={repaired:?} elapsed={elapsed:?} originals={ids:?}", held.len());
    let business_count = held.len();
    drop(held);
    tokio::join!(consumer.close(), provider.close());
    service.shutdown().await.unwrap();
    repaired.expect("protected path repair keeps its original deadline while legitimate business streams remain held, including after earlier control credit is returned");
    assert_eq!(business_count, 100, "the configured application capacity is preserved alongside internal control");
}

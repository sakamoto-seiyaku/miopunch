//! Real admitted carriers: one ingress, a stopped target, and a shared healthy exit.
use super::member_relay_rate_baseline::raw_registration;
use super::*;
use iroh::endpoint::{RecvStream, SendStream};
use tokio::time::{Instant, sleep, timeout};

async fn frame(send: &mut SendStream, route: [u8; 16], bytes: &[u8]) {
    let mut packet = route.to_vec();
    packet.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    packet.extend_from_slice(bytes);
    send.write_all(&packet).await.unwrap();
}

async fn receive(recv: &mut RecvStream) -> ([u8; 16], Vec<u8>) {
    let mut header = [0; 18];
    recv.read_exact(&mut header).await.unwrap();
    let length = usize::from(u16::from_be_bytes(header[16..].try_into().unwrap()));
    assert!((1..=2048).contains(&length));
    let mut bytes = vec![0; length];
    recv.read_exact(&mut bytes).await.unwrap();
    (header[..16].try_into().unwrap(), bytes)
}

#[tokio::test]
async fn stopped_target_does_not_block_the_same_ingress_or_another_source_and_recovers() {
    let mut topology = Topology::new().await;
    drop(topology._leases.drain(..).collect::<Vec<_>>());
    timeout(Duration::from_secs(2), async {
        while topology.forwarder.active_links() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let path_d = topology._directory.path().join("healthy-d");
    let path_e = topology._directory.path().join("source-e");
    let mut d = join(&mut topology._nodes.0, &path_d).await;
    let mut e = join(&mut topology._nodes.0, &path_e).await;
    for record in topology._nodes.0.management_history().await.unwrap() {
        for node in [
            &mut topology._nodes.1,
            &mut topology._nodes.2,
            &mut d,
            &mut e,
        ] {
            node.ingest_management_record(record.header(), record.body())
                .await
                .unwrap();
        }
    }
    for node in [&d, &e] {
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
    }
    let de = endpoint(&d, None).await;
    let ee = endpoint(&e, None).await;
    let db = connect(&de, &topology.b, BUSINESS).await;
    let eb = connect(&ee, &topology.b, BUSINESS).await;
    let source = [0x71; 16];
    let slow = [0x72; 16];
    let healthy = [0x73; 16];
    let other_source = [0x74; 16];
    let (mut a_send, _a_recv, al) =
        raw_registration(&topology.ab.0, &topology.ab.1, &topology.forwarder, source).await;
    let (_slow_send, mut slow_recv, sl) =
        raw_registration(&topology.cb.0, &topology.cb.1, &topology.forwarder, slow).await;
    let (_healthy_send, mut healthy_recv, dl) =
        raw_registration(&db.0, &db.1, &topology.forwarder, healthy).await;
    let (mut e_send, _e_recv, el) =
        raw_registration(&eb.0, &eb.1, &topology.forwarder, other_source).await;
    let leases = [al, sl, dl, el];
    let started = Instant::now();
    timeout(Duration::from_secs(10), async {
        for _ in 0..4096 {
            frame(&mut a_send, slow, &[7; 2048]).await;
        }
        while topology.forwarder.test_counts().2 == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped target's actual bounded queue must fill");
    let dropped_before = topology.forwarder.test_counts().2;
    timeout(Duration::from_secs(10), async {
        for sequence in 0u64..100 {
            let mut payload = [0x61; 64];
            payload[..8].copy_from_slice(&sequence.to_be_bytes());
            tokio::join!(async {
                frame(&mut a_send, slow, &[7; 2048]).await;
                frame(&mut a_send, healthy, &payload).await;
            }, frame(&mut e_send, healthy, &payload));
            let first = receive(&mut healthy_recv).await;
            let second = receive(&mut healthy_recv).await;
            assert!(matches!((first.0, second.0), (a, e) if (a == source && e == other_source) || (a == other_source && e == source)));
            assert_eq!(first.1, payload);
            assert_eq!(second.1, payload);
        }
    }).await.expect("same-source healthy target and multiple sources sharing its exit must advance");
    let dropped_during_healthy = topology.forwarder.test_counts().2 - dropped_before;
    assert!(
        dropped_during_healthy > 0,
        "the slow queue remained full during healthy progress"
    );
    let resumed = Instant::now();
    timeout(Duration::from_secs(5), async {
        tokio::join!(
            async {
                loop {
                    let (route, bytes) = receive(&mut slow_recv).await;
                    assert_eq!(route, source);
                    if bytes == [0x55; 2048] {
                        break;
                    }
                    assert_eq!(bytes, [7; 2048]);
                }
            },
            async {
                sleep(Duration::from_millis(100)).await;
                for _ in 0..20 {
                    frame(&mut a_send, slow, &[0x55; 2048]).await;
                    sleep(Duration::from_millis(10)).await;
                }
            }
        );
    })
    .await
    .expect("the same stopped-target stream must recover when reading resumes");
    let recovery_ms = resumed.elapsed().as_millis();
    // Fill that target again, then withdraw its epoch while egress is blocked.
    timeout(Duration::from_secs(10), async {
        let before = topology.forwarder.test_counts().2;
        for _ in 0..4096 {
            frame(&mut a_send, slow, &[8; 2048]).await;
        }
        while topology.forwarder.test_counts().2 == before {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    topology.forwarder.set_enabled(false);
    topology.forwarder.set_enabled(true);
    timeout(Duration::from_secs(2), async {
        while leases.iter().any(|lease| !lease.is_finished()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disable/re-enable retires blocked registrations from the old epoch");
    assert_eq!(topology.forwarder.active_links(), 0);
    let before = topology.forwarder.test_counts().0;
    assert!(
        timeout(Duration::from_secs(2), a_send.stopped())
            .await
            .unwrap()
            .is_ok()
    );
    assert!(
        a_send
            .write_all(b"old permission cannot send a new frame")
            .await
            .is_err()
    );
    assert_eq!(topology.forwarder.test_counts().0, before);
    echo(&topology.ab.0, &topology.ab.1).await;
    echo(&topology.cb.0, &topology.cb.1).await;
    echo(&db.0, &db.1).await;
    echo(&eb.0, &eb.1).await;
    println!(
        "{}",
        serde_json::json!({"event":"mid1_backpressure_isolation", "healthy_frames_per_source":100,
        "same_ingress_slow_and_healthy":true,"multiple_sources_shared_exit":true,
        "slow_queue_dropped_before_healthy":dropped_before,"slow_queue_dropped_during_healthy":dropped_during_healthy,
        "same_target_stream_recovered":true,"recovery_ms":recovery_ms,"old_epoch_ended":true,
        "outer_business_unchanged":true,"seconds":started.elapsed().as_secs_f64()})
    );
    drop(leases);
    de.close().await;
    ee.close().await;
    topology.close().await;
}

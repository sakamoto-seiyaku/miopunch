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

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn buffered_ingress_burst_reaches_an_available_target() {
    let mut topology = Topology::new().await;
    drop(topology._leases.drain(..).collect::<Vec<_>>());
    timeout(Duration::from_secs(2), async {
        while topology.forwarder.active_links() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let source = [0x81; 16];
    let destination = [0x82; 16];
    let (mut send, _source_recv, source_lease) = raw_registration(
        &topology.ab.0, &topology.ab.1, &topology.forwarder, source,
    ).await;
    let (_destination_send, mut recv, destination_lease) = raw_registration(
        &topology.cb.0, &topology.cb.1, &topology.forwarder, destination,
    ).await;
    // This whole burst fits in the target's existing QUIC stream window. It
    // should not be dropped merely because the ingress is polled before its
    // ready egress in the same forwarding task.
    let mut burst = Vec::new();
    for sequence in 0u64..256 {
        burst.extend_from_slice(&destination);
        burst.extend_from_slice(&64u16.to_be_bytes());
        let mut bytes = [0x83; 64];
        bytes[..8].copy_from_slice(&sequence.to_be_bytes());
        burst.extend_from_slice(&bytes);
    }
    let before = topology.forwarder.test_counts();
    let received_before = topology.ab.1.stats().udp_rx.bytes;
    topology.forwarder.test_forward_delay_ms(500);
    send.write_all(&burst).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    let buffered = topology.ab.1.stats().udp_rx.bytes - received_before;
    assert!(buffered >= burst.len() as u64, "the real outer connection must receive the burst before ingress resumes: {buffered}");
    topology.forwarder.test_forward_delay_ms(0);
    let received = timeout(Duration::from_secs(3), async {
        for sequence in 0u64..256 {
            let (route, bytes) = receive(&mut recv).await;
            if route != source || bytes[..8] != sequence.to_be_bytes() || bytes[8..] != [0x83; 56] {
                return Err((sequence, route, bytes));
            }
        }
        Ok(())
    }).await;
    let after = topology.forwarder.test_counts();
    assert!(matches!(received, Ok(Ok(()))), "ready target lost the buffered burst: before={before:?}, after={after:?}, received={received:?}");
    assert_eq!(after.2, before.2, "ready egress must get a turn before ingress fills its queue");
    echo(&topology.ab.0, &topology.ab.1).await;
    echo(&topology.cb.0, &topology.cb.1).await;
    drop((source_lease, destination_lease));
    topology.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn full_ready_target_gets_one_turn_for_the_original_datagram() {
    let mut topology = Topology::new().await;
    drop(topology._leases.drain(..).collect::<Vec<_>>());
    timeout(Duration::from_secs(2), async {
        while topology.forwarder.active_links() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let source = [0x84; 16];
    let destination = [0x85; 16];
    let (mut send, _source_recv, source_lease) =
        raw_registration(&topology.ab.0, &topology.ab.1, &topology.forwarder, source).await;
    let waiting = topology.forwarder.test_release_target_on_full(destination);
    let (_destination_send, mut recv, destination_lease) =
        raw_registration(&topology.cb.0, &topology.cb.1, &topology.forwarder, destination).await;
    timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();

    // Fill the existing depth-64 queue on the original forwarder. The seam
    // wakes its real transmit worker as soon as the 65th actual enqueue says
    // Full; nothing withholds its Noq stream or transport credit.
    let before = topology.forwarder.test_counts();
    let expected: Vec<_> = (0u8..65).map(|sequence| (source, vec![sequence; 32])).collect();
    for (_, bytes) in &expected {
        frame(&mut send, destination, bytes).await;
    }
    let mut received = Vec::new();
    let finished = timeout(Duration::from_secs(2), async {
        for _ in &expected {
            received.push(receive(&mut recv).await);
        }
    })
    .await;
    let after = topology.forwarder.test_counts();
    echo(&topology.ab.0, &topology.ab.1).await;
    echo(&topology.cb.0, &topology.cb.1).await;
    drop((source_lease, destination_lease));
    topology.close().await;

    // A real Full was needed to make any of this target's frames observable.
    assert_eq!(after.0 - before.0, 65, "all real input frames reached the queue");
    assert!(
        received.len() >= 64,
        "the real ready egress must send the 64 already queued frames"
    );
    assert_eq!(&received[..64], &expected[..64]);
    assert!(
        finished.is_ok(),
        "the owned 65th datagram did not reach the ready worker: {} received, {} dropped",
        received.len(),
        after.2 - before.2,
    );
    assert_eq!(received, expected);
    assert_eq!(after.2, before.2);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn foreign_outer_state_contention_does_not_stop_a_ready_egress() {
    let mut topology = Topology::new().await;
    drop(topology._leases.drain(..).collect::<Vec<_>>());
    timeout(Duration::from_secs(2), async {
        while topology.forwarder.active_links() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // The test topology's B is the provider. Its three real outer connections
    // are used as destination D, bidirectional E and independent source F.
    let mut f = join(&mut topology._nodes.0, &topology._directory.path().join("source-f")).await;
    for record in topology._nodes.0.management_history().await.unwrap() {
        for node in [&mut topology._nodes.1, &mut topology._nodes.2, &mut f] {
            node.ingest_management_record(record.header(), record.body())
                .await
                .unwrap();
        }
    }
    f.admission_gate().register_protocol(BUSINESS, ProtocolScope::Member);
    let fe = endpoint(&f, None).await;
    let fb = connect(&fe, &topology.b, BUSINESS).await;
    let d_route = [0x91; 16];
    let e_route = [0x92; 16];
    let f_route = [0x93; 16];
    let (_d_send, mut d_recv, dl) =
        raw_registration(&topology.ab.0, &topology.ab.1, &topology.forwarder, d_route).await;
    let (mut e_send, mut e_recv, el) =
        raw_registration(&topology.cb.0, &topology.cb.1, &topology.forwarder, e_route).await;
    let (mut f_send, _f_recv, fl) =
        raw_registration(&fb.0, &fb.1, &topology.forwarder, f_route).await;

    let warmup = b"F reaches E before contention";
    frame(&mut f_send, e_route, warmup).await;
    assert_eq!(
        timeout(Duration::from_secs(1), receive(&mut e_recv)).await.unwrap(),
        (f_route, warmup.to_vec())
    );

    let d_outer = topology.ab.1.clone();
    let (held, holding) = tokio::sync::oneshot::channel();
    let (start_probe, probe_started) = std::sync::mpsc::channel();
    enum Progress {
        HealthyDelivered,
        TargetEnqueued,
    }
    let (progress, observations) = std::sync::mpsc::channel();
    let locking = std::thread::spawn(move || {
        d_outer.test_with_state_held(|| {
            held.send(()).unwrap();
            probe_started
                .recv_timeout(Duration::from_secs(5))
                .expect("E must enter the actual D path check");
            // A Tokio timeout on the reader cannot interrupt a synchronous
            // Noq call. Measure both observations while this OS thread holds it.
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut delivered = false;
            let mut queued = false;
            while !(delivered && queued) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                match observations.recv_timeout(left) {
                    Ok(Progress::HealthyDelivered) => delivered = true,
                    Ok(Progress::TargetEnqueued) => queued = true,
                    Err(_) => break,
                }
            }
            (delivered, queued)
        })
    });
    timeout(Duration::from_secs(1), holding)
        .await
        .unwrap()
        .unwrap();

    let (check, queued) = topology.forwarder.test_watch_target(d_route);
    let reverse = b"E reaches D after its original state is released";
    frame(&mut e_send, d_route, reverse).await;
    timeout(Duration::from_secs(1), check).await.unwrap().unwrap();

    let independent = b"F reaches E during D's path check";
    start_probe.send(()).unwrap();
    let (delivered, enqueued) = timeout(Duration::from_secs(4), async {
        tokio::join!(
            async {
                frame(&mut f_send, e_route, independent).await;
                let received = receive(&mut e_recv).await;
                let _ = progress.send(Progress::HealthyDelivered);
                received
            },
            async {
                let result = queued.await;
                if result.is_ok() {
                    let _ = progress.send(Progress::TargetEnqueued);
                }
                result
            },
        )
    })
    .await
    .expect("both forwards must proceed when the exact Noq state is released");
    let (delivered_during_lock, enqueued_during_lock) = locking.join().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), receive(&mut d_recv)).await.unwrap(),
        (e_route, reverse.to_vec()),
        "the real E → D frame resumes after the exact Noq state is released"
    );
    drop((dl, el, fl));
    fe.close().await;
    topology.close().await;
    assert_eq!(delivered, (f_route, independent.to_vec()));
    assert!(
        delivered_during_lock,
        "independent F → E reached E only after the foreign D state was released"
    );
    enqueued.expect("E → D must enqueue on the original target");
    assert!(
        enqueued_during_lock,
        "ordinary E → D route was enqueued only after the target Noq state was released"
    );
}

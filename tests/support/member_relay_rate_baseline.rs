//! Carrier-only PPS measurement; opaque frames are not end-to-end QUIC traffic.
use super::*;
use tokio::time::{Instant, sleep_until, timeout};

pub(super) async fn raw_registration(
    client: &Connection,
    server: &Connection,
    relay: &MemberDataRelay,
    route: [u8; 16],
) -> (
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
    SignalingLease,
) {
    let (client, lease) = tokio::join!(
        async {
            let (mut send, mut recv) = client.open_bi().await.unwrap();
            let mut hello = b"MID1".to_vec();
            hello.extend_from_slice(&route);
            send.write_all(&hello).await.unwrap();
            let mut reply = [0; 4];
            recv.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"MID1");
            (send, recv)
        },
        relay.accept_link(server, LEASE),
    );
    (client.0, client.1, lease.unwrap())
}

#[tokio::test]
#[ignore = "real authenticated MID1 carrier PPS measurement, 12 seconds"]
async fn authenticated_small_mid1_frames_measure_the_actual_exit_rate() {
    let mut topology = Topology::new().await;
    drop(topology._leases.drain(..).collect::<Vec<_>>());
    timeout(Duration::from_secs(2), async {
        while topology.forwarder.active_links() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let source = [0x61; 16];
    let destination = [0x62; 16];
    let (mut send, _source_receive, source_lease) =
        raw_registration(&topology.ab.0, &topology.ab.1, &topology.forwarder, source).await;
    let (_destination_send, mut recv, destination_lease) = raw_registration(
        &topology.cb.0,
        &topology.cb.1,
        &topology.forwarder,
        destination,
    )
    .await;
    let started = Instant::now();
    let sending = async {
        let mut frame = [0x53; 18 + 64];
        frame[..16].copy_from_slice(&destination);
        frame[16..18].copy_from_slice(&64u16.to_be_bytes());
        let mut submitted = 0u64;
        let mut next = started;
        while started.elapsed() < Duration::from_secs(10) {
            for _ in 0..50 {
                frame[18..26].copy_from_slice(&submitted.to_be_bytes());
                send.write_all(&frame).await.unwrap();
                submitted += 1;
            }
            next += Duration::from_millis(5);
            sleep_until(next).await;
        }
        send.finish().unwrap();
        submitted
    };
    let receiving = async {
        let mut buckets = [0u64; 12];
        let mut received = 0u64;
        let mut previous = None;
        let _ = timeout(Duration::from_secs(12), async {
            loop {
                let mut header = [0; 18];
                recv.read_exact(&mut header).await.unwrap();
                assert_eq!(&header[..16], &source);
                assert_eq!(u16::from_be_bytes(header[16..].try_into().unwrap()), 64);
                let mut payload = [0; 64];
                recv.read_exact(&mut payload).await.unwrap();
                assert_eq!(&payload[8..], &[0x53; 56]);
                let sequence = u64::from_be_bytes(payload[..8].try_into().unwrap());
                assert!(previous.is_none_or(|last| sequence > last));
                previous = Some(sequence);
                received += 1;
                let bucket = started.elapsed().as_secs() as usize;
                if let Some(count) = buckets.get_mut(bucket) {
                    *count += 1;
                }
            }
        })
        .await;
        (received, buckets)
    };
    let (submitted, (received, buckets)) = tokio::join!(sending, receiving);
    assert!(
        received > 0,
        "valid admitted routes must actually forward opaque frames"
    );
    println!(
        "{}",
        serde_json::json!({"event":"mid1_carrier_rate_baseline",
        "source_frames":submitted,"destination_frames":received,"payload_bytes_per_frame":64,
        "destination_frames_per_second":buckets,"destination_payload_bytes":received*64,
        "source_duration_seconds":10,"observation_seconds":started.elapsed().as_secs_f64(),
        "source_frame_bytes":82,"end_to_end_quic":false})
    );
    drop(source_lease);
    drop(destination_lease);
    echo(&topology.ab.0, &topology.ab.1).await;
    topology.close().await;
}

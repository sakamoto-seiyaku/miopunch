use std::{collections::VecDeque, sync::Arc, time::{Duration, Instant}};

use noq_proto::{RttEstimator, congestion::{Bbr3Config, ControllerFactory}};

// Exercise the public controller callbacks in Noq's order, with an independent
// FIFO bottleneck. A shared connection sees sparse control before a bulk file.
#[test]
fn sparse_control_preload_preserves_bulk_capacity() {
    let delivered = bulk_delivery(8);
    assert!(
        delivered >= 7_549_747,
        "later bulk delivered {delivered} bytes in 3 seconds, below 60% of the 4 MiB/s link"
    );
}

#[test]
fn fresh_controller_uses_bulk_capacity() {
    let delivered = bulk_delivery(0);
    assert!(
        delivered >= 7_549_747,
        "fresh bulk delivered {delivered} bytes in 3 seconds, below 60% of the 4 MiB/s link"
    );
}

fn bulk_delivery(preload: u64) -> u64 {
    const MSS: u64 = 1200;
    const BW: u64 = 4_194_304;
    const RTT_NS: u64 = 200_000_000;
    let bulk_start = preload * 1_000_000_000;
    let base = Instant::now();
    let at = |ns| base + Duration::from_nanos(ns);
    let rtt = RttEstimator::test_with_rtt(Duration::from_nanos(RTT_NS));
    let mut controller = Arc::new(Bbr3Config::default()).build(base, MSS as u16);
    for pn in 0..preload {
        let sent = at(pn * 1_000_000_000);
        let acked = sent + Duration::from_nanos(RTT_NS);
        controller.on_packet_sent(sent, MSS as u16, pn);
        controller.on_ack(acked, sent, MSS, pn, true, &rtt);
        controller.on_end_acks(acked, 0, true, Some(pn));
    }
    let mut now = bulk_start;
    let mut next_send = bulk_start;
    let mut bottleneck_free = bulk_start;
    let mut inflight = 0;
    let mut pn = preload;
    let mut flight = VecDeque::<(u64, u64, u64)>::new();
    let mut delivered = 0;
    while now < bulk_start + 5_000_000_000 {
        let can_send = inflight + MSS <= controller.window();
        if !can_send {
            controller.on_cwnd_limited();
        }
        if can_send && flight.front().is_none_or(|p| next_send <= p.2) {
            now = now.max(next_send);
            let finish = (now + RTT_NS / 2).max(bottleneck_free) + MSS * 1_000_000_000 / BW;
            bottleneck_free = finish;
            controller.on_packet_sent(at(now), MSS as u16, pn);
            flight.push_back((pn, now, finish + RTT_NS / 2));
            inflight += MSS;
            let pacing = controller.metrics().pacing_rate.expect("BBR pacing rate").max(1);
            next_send = now + MSS * 1_000_000_000 / pacing;
            pn += 1;
        } else {
            let (acked_pn, sent, acked) = flight.pop_front().expect("outstanding packet when window is full");
            now = now.max(acked);
            inflight -= MSS;
            controller.on_ack(at(now), at(sent), MSS, acked_pn, false, &rtt);
            controller.on_end_acks(at(now), inflight, false, Some(acked_pn));
            if now >= bulk_start + 2_000_000_000 {
                delivered += MSS;
            }
        }
    }
    delivered
}

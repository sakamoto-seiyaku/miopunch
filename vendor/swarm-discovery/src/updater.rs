use crate::{Callback, Peer};
use acto::{AcTokioRuntime, ActoCell, ActoInput, ActoRef};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};
use tokio::time::sleep;

pub enum Input {
    Peers(BTreeMap<String, Peer>),
    GC,
    SizeSubscription(ActoRef<usize>),
}

pub async fn updater(
    mut ctx: ActoCell<Input, AcTokioRuntime>,
    tau: Duration,
    phi: f32,
    mut callback: Callback,
) {
    let gc_interval = tau * 12345 / 9999;
    // Keep the deadline in the updater: expiration does not need space in
    // the mailbox, and shutdown drops the timer with the actor.
    let gc = sleep(gc_interval);
    tokio::pin!(gc);

    // Size and announcement cadence count nodes, not receiving interfaces.
    let mut peers = BTreeMap::<String, BTreeMap<u32, Instant>>::new();
    #[allow(clippy::mutable_key_type)]
    let mut subscribers = BTreeSet::<ActoRef<usize>>::new();
    loop {
        let msg = tokio::select! {
            biased;
            _ = &mut gc, if !peers.is_empty() => {
                gc.as_mut().reset(tokio::time::Instant::now() + gc_interval);
                Input::GC
            }
            received = ctx.recv() => {
                let ActoInput::Message(msg) = received else { break };
                msg
            }
        };
        match msg {
            Input::Peers(msg) => {
                if peers.is_empty() {
                    gc.as_mut().reset(tokio::time::Instant::now() + gc_interval);
                }
                for (id, peer) in msg {
                    let links = peers.entry(id.clone()).or_default();
                    let new_peer = links.is_empty();
                    let last_seen = links.entry(peer.receive_scope).or_insert(peer.last_seen);
                    if peer.last_seen < *last_seen {
                        continue;
                    }
                    *last_seen = peer.last_seen;
                    callback(&id, &peer);
                    if new_peer {
                        for sub in &subscribers {
                            sub.send(peers.len());
                        }
                    }
                }
            }
            Input::GC => {
                if peers.is_empty() {
                    continue;
                }
                let now = Instant::now();
                // we send min(swarmsize, ceil(tau * phi)) per cadence
                let expected_frequency =
                    (tau.as_secs_f32() * phi).ceil().min(peers.len() as f32) / tau.as_secs_f32();
                let frequency_per_peer = expected_frequency / peers.len() as f32;
                // take per-peer cadence times three to account for jitter
                let per_peer_grace_period = Duration::from_secs_f32(3.0 / frequency_per_peer);
                let previous = peers.len();
                peers.retain(|peer_id, links| {
                    expire_links(links, now, per_peer_grace_period, |expiry| {
                        callback(peer_id, expiry);
                    });
                    !links.is_empty()
                });
                if peers.len() != previous {
                    for sub in &subscribers {
                        sub.send(peers.len());
                    }
                }
            }
            Input::SizeSubscription(sub) => {
                subscribers.insert(sub);
            }
        }
    }
}

fn expire_links(
    links: &mut BTreeMap<u32, Instant>,
    now: Instant,
    grace: Duration,
    mut expired: impl FnMut(&Peer),
) {
    links.retain(|&receive_scope, last_seen| {
        if now.saturating_duration_since(*last_seen) < grace {
            return true;
        }
        expired(&Peer {
            receive_scope,
            last_seen: *last_seen,
            addrs: vec![],
            txt: Default::default(),
        });
        false
    });
}

#[test]
fn expiry_identifies_only_the_stale_receiving_link() {
    let first = Instant::now();
    let grace = Duration::from_secs(3);
    let mut links = BTreeMap::from([(7, first), (9, first + grace)]);
    let mut expired = Vec::new();
    expire_links(&mut links, first + grace, grace, |peer| {
        assert!(peer.is_expiry());
        expired.push(peer.receive_scope);
    });
    assert_eq!(expired, [7]);
    assert_eq!(links, BTreeMap::from([(9, first + grace)]));
}

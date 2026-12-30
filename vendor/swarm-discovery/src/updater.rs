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
    steady_max_interval: Duration,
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
                let was_empty = peers.is_empty();
                for (id, peer) in msg {
                    if peer.is_expiry() {
                        let removed_link = if let Some(links) = peers.get_mut(&id) {
                            let removed = links.remove(&peer.receive_scope).is_some();
                            if links.is_empty() {
                                peers.remove(&id);
                            }
                            removed
                        } else {
                            false
                        };
                        if removed_link {
                            callback(&id, &peer);
                            if !peers.contains_key(&id) {
                                for sub in &subscribers {
                                    sub.send(peers.len());
                                }
                            }
                        }
                        continue;
                    }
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
                if was_empty && !peers.is_empty() {
                    gc.as_mut().reset(tokio::time::Instant::now() + gc_interval);
                }
            }
            Input::GC => {
                if peers.is_empty() {
                    continue;
                }
                let now = Instant::now();
                let per_peer_grace_period =
                    per_peer_grace_period(tau, steady_max_interval, phi, peers.len());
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

fn per_peer_grace_period(
    tau: Duration,
    steady_max_interval: Duration,
    phi: f32,
    peer_count: usize,
) -> Duration {
    let effective_cadence = tau.max(steady_max_interval);
    if effective_cadence.is_zero() {
        return Duration::ZERO;
    }
    let peer_count = peer_count.max(1) as f32;
    // We send min(swarmsize, ceil(tau * phi)) responses per query round,
    // and steady-state query rounds slow down to effective_cadence.
    let responses_per_round = (tau.as_secs_f32() * phi).ceil().max(1.0).min(peer_count);
    let expected_frequency = responses_per_round / effective_cadence.as_secs_f32();
    let frequency_per_peer = expected_frequency / peer_count;
    // Take per-peer cadence times three to account for jitter, and never drop
    // below 3x steady_max_interval so steady-state peers are not prematurely expired.
    Duration::from_secs_f32(3.0 / frequency_per_peer).max(effective_cadence.saturating_mul(3))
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

#[test]
fn per_peer_grace_period_tracks_steady_max_interval() {
    let tau = Duration::from_millis(700);
    let steady = Duration::from_secs(30);
    let phi = 2.5;
    assert_eq!(
        per_peer_grace_period(tau, steady, phi, 1),
        Duration::from_secs(90)
    );
    assert_eq!(
        per_peer_grace_period(tau, steady, phi, 2),
        Duration::from_secs(90)
    );
    assert_eq!(
        per_peer_grace_period(tau, steady, phi, 6),
        Duration::from_secs(270)
    );
    assert!(
        per_peer_grace_period(tau, Duration::from_millis(1400), phi, 1)
            >= Duration::from_millis(4200)
    );
    assert!(
        per_peer_grace_period(tau, Duration::from_millis(1400), phi, 1)
            <= Duration::from_millis(4300)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use acto::{AcTokio, ActoHandle, ActoRuntime};
    use std::net::{IpAddr, Ipv4Addr};
    use tokio::sync::mpsc;

    fn live_peer(receive_scope: u32, port: u16) -> Peer {
        Peer {
            receive_scope,
            addrs: vec![(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            last_seen: Instant::now(),
            txt: BTreeMap::new(),
        }
    }

    fn expiry_peer(receive_scope: u32) -> Peer {
        Peer {
            receive_scope,
            addrs: Vec::new(),
            last_seen: Instant::now(),
            txt: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn expiry_peer_immediately_removes_link_and_decrements_swarm_size() {
        let runtime = AcTokio::from_handle("updater-goodbye", tokio::runtime::Handle::current());
        let (cb_tx, mut cb_rx) = mpsc::unbounded_channel();
        let (size_tx, mut size_rx) = mpsc::unbounded_channel();

        let sub_actor = runtime.spawn_actor(
            "size-subscriber",
            move |mut ctx: ActoCell<usize, AcTokioRuntime>| async move {
                while let ActoInput::Message(size) = ctx.recv().await {
                    let _ = size_tx.send(size);
                }
            },
        );
        let updater_actor = runtime.spawn_actor("updater", move |ctx| {
            updater(
                ctx,
                Duration::from_secs(60),
                Duration::from_secs(60),
                1.0,
                Box::new(move |id, peer| {
                    let _ = cb_tx.send((id.to_string(), peer.clone()));
                }),
            )
        });

        updater_actor
            .me
            .send(Input::SizeSubscription(sub_actor.me.clone()));

        // Discover peer-a on two scopes: swarm size rises to 1 once.
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-a".to_string(),
            live_peer(7, 8000),
        )])));
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-a".to_string(),
            live_peer(9, 8000),
        )])));

        let (id, peer) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv())
            .await
            .expect("live scope 7 callback")
            .unwrap();
        assert_eq!(id, "peer-a");
        assert!(!peer.is_expiry());
        assert_eq!(peer.receive_scope, 7);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), size_rx.recv())
                .await
                .expect("swarm size 1")
                .unwrap(),
            1
        );

        let (id, peer) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv())
            .await
            .expect("live scope 9 callback")
            .unwrap();
        assert_eq!(id, "peer-a");
        assert!(!peer.is_expiry());
        assert_eq!(peer.receive_scope, 9);

        // Goodbye on scope 7 removes that link immediately; peer-a still has scope 9.
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-a".to_string(),
            expiry_peer(7),
        )])));
        let (id, peer) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv())
            .await
            .expect("scope 7 expiry callback")
            .unwrap();
        assert_eq!(id, "peer-a");
        assert!(peer.is_expiry());
        assert_eq!(peer.receive_scope, 7);

        // Duplicate Goodbye on scope 7 and unknown peer Goodbye must be ignored.
        updater_actor.me.send(Input::Peers(BTreeMap::from([
            ("peer-a".to_string(), expiry_peer(7)),
            ("peer-unknown".to_string(), expiry_peer(0)),
        ])));

        // Goodbye on last remaining scope 9 removes peer-a and decrements swarm size to 0.
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-a".to_string(),
            expiry_peer(9),
        )])));
        let (id, peer) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv())
            .await
            .expect("scope 9 expiry callback")
            .unwrap();
        assert_eq!(id, "peer-a");
        assert!(peer.is_expiry());
        assert_eq!(peer.receive_scope, 9);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), size_rx.recv())
                .await
                .expect("swarm size 0")
                .unwrap(),
            0
        );

        // Duplicate Goodbye after full removal must not emit callback or size update;
        // verify with a subsequent live peer-b barrier.
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-a".to_string(),
            expiry_peer(9),
        )])));
        updater_actor.me.send(Input::Peers(BTreeMap::from([(
            "peer-b".to_string(),
            live_peer(0, 9000),
        )])));
        let (id, peer) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv())
            .await
            .expect("barrier peer-b callback")
            .unwrap();
        assert_eq!(id, "peer-b");
        assert!(!peer.is_expiry());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), size_rx.recv())
                .await
                .expect("swarm size 1 for peer-b")
                .unwrap(),
            1
        );

        updater_actor.handle.abort();
        sub_actor.handle.abort();
    }
}

//! Connection-scoped lease publication and recall of tagged member datagrams.

use std::{io, sync::Arc, time::Duration};

use iroh::endpoint::{MemberConnection, MemberStream};
use tokio::{sync::watch, time::timeout};
use tokio_util::task::TaskTracker;

use super::{
    BindingChange, FlowDirection, FlowTuple, Hash, Ipv4Addr, NativeVirtualNetwork, RevocationScope,
    VerifyingKey, VnControlSnapshot, VnPolicySnapshot, VnProto,
};
use crate::native_member_services::datagram_scheduler::DatagramScheduler;
#[cfg(feature = "miocube-test-hooks")]
use crate::native_member_services::datagram_scheduler::SchedulerStats;

const VN_CONTROL: &[u8; 7] = b"VNCTRL\x02";
const MAX_CONTROL_BYTES: usize = 256 * 1024;
const REFRESH: Duration = Duration::from_secs(2);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

struct RegisteredPeer {
    vn: Arc<NativeVirtualNetwork>,
    connection: MemberConnection,
}

impl Drop for RegisteredPeer {
    fn drop(&mut self) {
        let vn = self.vn.clone();
        let connection = self.connection.clone();
        self.vn.tasks.spawn_blocking(move || {
            vn.unregister_peer_connection(connection.remote_id(), connection.stable_id());
        });
    }
}

impl NativeVirtualNetwork {
    pub(crate) async fn member_control(
        self: &Arc<Self>,
        connection: &MemberConnection,
        scheduler: DatagramScheduler,
    ) {
        let peer = connection.remote_id();
        let stable = connection.stable_id();
        let vn = self.clone();
        let original = connection.clone();
        let registration = self.tasks.spawn_blocking(move || {
            vn.register_peer_connection(peer, &original, scheduler);
            RegisteredPeer {
                vn,
                connection: original,
            }
        });
        let Ok(_registration) = (tokio::select! {
            _ = self.stop.cancelled() => return,
            _ = connection.closed() => return,
            result = registration => result,
        }) else {
            return;
        };
        let Some(changed) = self
            .peers
            .read()
            .unwrap()
            .get(&peer)
            .filter(|s| s.connection_stable_id == stable)
            .map(|s| s.changed.subscribe())
        else {
            return;
        };
        let vn = self.clone();
        let publisher = publish_snapshots(connection, &self.tasks, changed, move || {
            vn.control_snapshot(peer, stable)
        });
        tokio::select! {
            _ = self.stop.cancelled() => {}
            _ = publisher => {}
        }
    }

    pub(crate) async fn consume_maintenance(
        self: &Arc<Self>,
        connection: &MemberConnection,
        mut stream: MemberStream,
    ) {
        let Ok(Some(snapshot)) = timeout(CONTROL_TIMEOUT, read_snapshot(&mut stream)).await else {
            return;
        };
        let peer = connection.remote_id();
        let stable = connection.stable_id();
        // Subscribe before checking the exact original. Only this bounded
        // maintenance handler waits; business streams continue independently.
        let mut registered = self.registered.subscribe();
        let wait = async {
            loop {
                registered.borrow_and_update();
                if connection.was_superseded() {
                    return false;
                }
                if self
                    .peers
                    .read()
                    .unwrap()
                    .get(&peer)
                    .is_some_and(|s| s.connection_stable_id == stable)
                {
                    return true;
                }
                if registered.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::select! {
            _ = self.stop.cancelled() => return,
            _ = connection.closed() => return,
            result = timeout(CONTROL_TIMEOUT, wait) => if !matches!(result, Ok(true)) { return; }
        }
        let vn = self.clone();
        // Keep the bounded handler occupied until application completes.
        // Timing out a blocking job here would detach it and admit another.
        let _ = self
            .tasks
            .spawn_blocking(move || {
                vn.receive_control(peer, stable, snapshot);
            })
            .await;
    }
}

async fn read_snapshot(stream: &mut MemberStream) -> Option<VnControlSnapshot> {
    let (_, recv) = stream.streams();
    let mut magic = [0; VN_CONTROL.len()];
    recv.read_exact(&mut magic).await.ok()?;
    if &magic != VN_CONTROL {
        return None;
    }
    let bytes = recv.read_to_end(MAX_CONTROL_BYTES).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

// Never send a partial lease: a missing binding means withdrawal in v2.
fn encode_snapshot(snapshot: &VnControlSnapshot) -> Option<Vec<u8>> {
    struct Body(Vec<u8>);

    impl io::Write for Body {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > MAX_CONTROL_BYTES - self.0.len() {
                return Err(io::Error::other("VN lease exceeds control stream limit"));
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut body = Body(Vec::new());
    if let Err(error) = serde_json::to_writer(&mut body, snapshot) {
        tracing::warn!(%error, bindings = snapshot.bindings.len(), "cannot publish VN lease");
        return None;
    }
    Some(body.0)
}

// The watch revision is the single pending request. Never cancel and replace
// a running blocking computation: discard stale output, then sample once more.
async fn publish_snapshots(
    connection: &MemberConnection,
    tasks: &TaskTracker,
    mut changed: watch::Receiver<()>,
    snapshot: impl Fn() -> Option<VnControlSnapshot> + Clone + Send + 'static,
) {
    let run = async {
        let mut advertised = false;
        loop {
            changed.borrow_and_update();
            let compute = snapshot.clone();
            let Ok(Some((active, body))) = tasks
                .spawn_blocking(move || {
                    let snapshot = compute()?;
                    let active = snapshot.advertises_handles();
                    // An empty first exchange would consume the first-business
                    // handoff even on an overflow connection with VN disabled.
                    let body = (active || advertised)
                        .then(|| encode_snapshot(&snapshot))
                        .flatten();
                    Some((active, body))
                })
                .await
            else {
                return;
            };
            if connection.was_superseded() || connection.close_reason().is_some() {
                return;
            }
            if let Some(body) = body {
                let publish = async {
                    let mut stream = connection.open_maintenance_bi().await?;
                    let (send, _) = stream.streams();
                    send.write_all(VN_CONTROL).await.map_err(io::Error::other)?;
                    send.write_all(&body).await.map_err(io::Error::other)?;
                    send.finish().map_err(io::Error::other)
                };
                tokio::select! {
                    biased;
                    result = changed.changed() => {
                        if result.is_err() { return; }
                        continue;
                    }
                    result = timeout(CONTROL_TIMEOUT, publish) => {
                        advertised = active || !matches!(result, Ok(Ok(())));
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(REFRESH), if advertised || active => {}
                result = changed.changed() => if result.is_err() { return; }
            }
        }
    };
    tokio::select! {
        biased;
        _ = connection.closed() => {}
        _ = run => {}
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VnSendTag {
    pub(super) policy_epoch: u64,
    pub(super) l1_flow: Option<(FlowDirection, FlowTuple)>,
    pub(super) route_id: Option<Arc<str>>,
    pub(super) offer_id: Option<Hash>,
    pub(super) lan_target: Option<(Ipv4Addr, VnProto, Option<u16>)>,
}

impl RevocationScope {
    pub(super) fn recalls(
        &self,
        peer: VerifyingKey,
        acl: &VnPolicySnapshot,
        tag: &VnSendTag,
    ) -> bool {
        match self.change(tag.offer_id.into()) {
            None => false,
            Some(
                BindingChange::Withdrawn | BindingChange::SendHandle | BindingChange::Unconfirmed,
            ) => true,
            Some(change @ BindingChange::L1Acl { .. }) => {
                tag.l1_flow.is_some_and(|(dir, tuple)| {
                    let port = match dir {
                        FlowDirection::InboundInitiated => tuple.local_port,
                        FlowDirection::OutboundInitiated => tuple.remote_port,
                    };
                    change.denies_l1(acl, peer, dir, tuple.proto, port)
                })
            }
            Some(change) => tag
                .lan_target
                .is_some_and(|target| change.denies_target(acl, target)),
        }
    }

    pub(super) fn revoke(
        &self,
        scheduler: &DatagramScheduler,
        peer: VerifyingKey,
        acl: &VnPolicySnapshot,
    ) {
        scheduler.revoke_where(|tag| self.recalls(peer, acl, tag));
    }
}

#[cfg(feature = "miocube-test-hooks")]
impl crate::native_client::NativeClient {
    /// Fill the mounted writer's normal transport before the next VN send.
    /// Desktop traffic is injected only after that send itself returns Pending.
    #[doc(hidden)]
    pub fn test_vn_preemption(
        &self,
        peer: iroh::EndpointId,
        desktop: Vec<Vec<u8>>,
    ) -> Option<impl Fn() -> SchedulerStats + use<>> {
        let runtime = self.runtime();
        let peers = runtime.virtual_network.peers.read().unwrap();
        let scheduler = peers.get(&peer)?.scheduler.clone();
        scheduler.test_pressure_next_normal(desktop);
        Some(move || scheduler.stats())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_member_services::datagram_scheduler::test_support::{MockSink, frame, next};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::native_member_services::{
        MemberDatagramOwner, MemberService, read_member_datagrams,
        tests::{member_pair, ping_server},
    };
    use bytes::Bytes;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn snapshot(sequence: u64, l1_handle: Option<u64>) -> VnControlSnapshot {
        VnControlSnapshot {
            sequence,
            l1_handle,
            bindings: Default::default(),
            ready_offers: Default::default(),
            confirmed_return_handles: Default::default(),
        }
    }

    #[test]
    fn oversized_lease_never_encodes_a_partial_withdrawal() {
        let mut lease = snapshot(1, Some(99));
        assert_eq!(
            encode_snapshot(&lease).unwrap(),
            serde_json::to_vec(&lease).unwrap()
        );
        for handle in 100..1600u64 {
            let offer_id = Hash::digest(handle.to_be_bytes());
            lease.ready_offers.insert(offer_id);
            lease.bindings.insert(
                handle,
                super::super::VnFlowBinding {
                    offer_id,
                    site_id: handle as u32,
                    auth_epoch: handle,
                },
            );
        }
        assert!(serde_json::to_vec(&lease).unwrap().len() > MAX_CONTROL_BYTES);
        assert!(encode_snapshot(&lease).is_none());
    }

    #[tokio::test]
    async fn blocked_snapshot_coalesces_without_stalling_desktop_or_ping() {
        let (client, server, tx, rx) = member_pair().await;
        let (input, mut di) = tokio::sync::broadcast::channel(1);
        let (media, mut ds) = mpsc::unbounded_channel();
        let reader = read_member_datagrams(
            &tx,
            &input,
            |packet| {
                media.send(packet).unwrap();
            },
            |_| panic!("unexpected VN datagram"),
        );
        let (changes, changed) = watch::channel(());
        let (started, mut computations) = mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Arc::new(Mutex::new(gate));
        let counter = Arc::new(AtomicU64::new(0));
        let tasks = TaskTracker::new();
        let publisher = publish_snapshots(&tx, &tasks, changed, move || {
            let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
            started.send(seq).unwrap();
            if seq == 1 || seq == 5 {
                gate.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Some(snapshot(seq, (seq <= 2 || seq == 5).then_some(seq)))
        });
        let exercise = async {
            assert_eq!(computations.recv().await, Some(1));
            for _ in 0..64 {
                changes.send_replace(());
            }
            for packet in [b"DI-move", b"DS-view"] {
                rx.connection()
                    .send_datagram(Bytes::from_static(packet))
                    .unwrap();
            }
            let mut ping = MemberService::Ping.open(&rx).await.unwrap();
            let (send, recv) = ping.streams();
            send.write_all(b"PING").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(4).await.unwrap(), b"PONG");
            assert_eq!(di.recv().await.unwrap().as_ref(), b"DI-move");
            assert_eq!(ds.recv().await.unwrap().as_ref(), b"DS-view");
            assert!(computations.try_recv().is_err());
            release.send(()).unwrap();
            assert_eq!(computations.recv().await, Some(2));
            let latest = read_snapshot(&mut rx.accept_bi().await.unwrap())
                .await
                .unwrap();
            assert_eq!((latest.sequence, latest.l1_handle), (2, Some(2)));

            changes.send_replace(());
            assert_eq!(computations.recv().await, Some(3));
            let withdrawal = read_snapshot(&mut rx.accept_bi().await.unwrap())
                .await
                .unwrap();
            assert_eq!(withdrawal.sequence, 3);
            assert!(!withdrawal.advertises_handles());
            assert!(
                timeout(REFRESH + Duration::from_millis(100), computations.recv())
                    .await
                    .is_err()
            );
            changes.send_replace(());
            assert_eq!(computations.recv().await, Some(4));
            assert!(
                timeout(Duration::from_millis(100), rx.accept_bi())
                    .await
                    .is_err()
            );

            changes.send_replace(());
            assert_eq!(computations.recv().await, Some(5));
            tx.connection()
                .close(0u32.into(), b"retired while computing");
            // Keep the worker blocked until publication has stopped.
            (release, computations)
        };
        let scenario = async {
            tokio::pin!(publisher);
            let (release, mut computations) = tokio::select! {
                biased;
                release = exercise => release,
                _ = &mut publisher => panic!("publication stopped early"),
                _ = reader => panic!("reader stopped early"),
                _ = ping_server(&tx) => panic!("ping stopped early"),
            };
            publisher.await;
            release.send(()).unwrap();
            tasks.close();
            tasks.wait().await;
            assert!(computations.recv().await.is_none());
        };
        timeout(Duration::from_secs(7), scenario).await.unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn lease_renews_across_two_lifetimes_at_stream_capacity_then_expires() {
        const BUSINESS_CAPACITY: usize = 100;

        let (client, server, tx, rx) = member_pair().await;
        let dir = tempfile::tempdir().unwrap();
        let node = super::super::NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let services = crate::native_services::NativeServices::load(&node)
            .await
            .unwrap();
        let access = services.access(&node).await.unwrap();
        let vn = NativeVirtualNetwork::open(&node, &access, false, false).unwrap();
        let peer = rx.remote_id();
        let stable = rx.stable_id();
        vn.gate
            .update_authorization([*access.local.as_bytes(), *peer.as_bytes()], []);
        let owner = MemberDatagramOwner::mount(&rx, CancellationToken::new());
        let mut held = Vec::with_capacity(BUSINESS_CAPACITY);
        timeout(Duration::from_secs(5), async {
            for _ in 0..BUSINESS_CAPACITY {
                let stream = MemberService::TcpForward.open(&tx).await.unwrap();
                let incoming = rx
                    .incoming_bi()
                    .await
                    .unwrap()
                    .accept_unclassified()
                    .await
                    .unwrap();
                let (service, receiver) = MemberService::classify(incoming).await.unwrap();
                assert_eq!(service, MemberService::TcpForward);
                held.push((stream, receiver));
            }
        })
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(50), tx.open_bi())
                .await
                .is_err()
        );
        let (_changes, changed) = watch::channel(());
        let sequence = Arc::new(AtomicU64::new(0));
        let publish = publish_snapshots(&tx, &vn.tasks, changed, move || {
            Some(snapshot(
                sequence.fetch_add(1, Ordering::Relaxed) + 1,
                Some(7),
            ))
        });
        let start = std::time::Instant::now();
        let renewals = async {
            let mut previous = None;
            for expected in 1..=9 {
                let stream = rx.accept_bi().await.unwrap();
                assert!(stream.is_maintenance());
                #[cfg(feature = "miocube-test-hooks")]
                {
                    let full = (BUSINESS_CAPACITY, BUSINESS_CAPACITY);
                    assert_eq!(tx.test_business_holders(), full);
                    assert_eq!(rx.test_business_holders(), full);
                }
                if expected == 1 {
                    // Hold the lease stream open: only pairing may take the last slot.
                    assert!(
                        timeout(Duration::from_millis(50), tx.open_maintenance_bi())
                            .await
                            .is_err()
                    );
                    let control = tx.open_business_control().await.unwrap();
                    let incoming = rx.accept_bi().await.unwrap();
                    assert!(incoming.is_business_control());
                    drop((control, incoming));

                    // Let the maintenance handler parse the lease before
                    // registration. It must not depend on the next renewal.
                    let register = async {
                        while vn.registered.receiver_count() == 0 {
                            tokio::task::yield_now().await;
                        }
                        vn.register_peer_connection(peer, &rx, owner.scheduler.clone());
                    };
                    timeout(Duration::from_secs(1), async {
                        tokio::join!(vn.consume_maintenance(&rx, stream), register);
                    })
                    .await
                    .unwrap();
                } else {
                    vn.consume_maintenance(&rx, stream).await;
                }
                let (outgoing, incoming) = &mut held[0];
                outgoing
                    .streams()
                    .0
                    .write_all(&[expected as u8])
                    .await
                    .unwrap();
                let mut byte = [0];
                incoming.streams().1.read_exact(&mut byte).await.unwrap();
                assert_eq!(u64::from(byte[0]), expected);
                let peers = vn.peers.read().unwrap();
                let session = &peers[&peer];
                assert_eq!(session.connection_stable_id, stable);
                assert_eq!(session.remote_sequence, expected);
                assert_eq!(session.remote_l1, Some(7));
                if let Some(deadline) = previous {
                    assert!(std::time::Instant::now() < deadline);
                    assert!(session.valid_until > deadline);
                }
                previous = Some(session.valid_until);
            }
        };
        tokio::select! {
            _ = publish => panic!("publisher stopped under pressure"),
            result = timeout(Duration::from_secs(24), renewals) => result.unwrap(),
        }
        assert!(start.elapsed() >= 2 * super::super::VN_CONTROL_LEASE);
        assert_eq!(
            server.selected_connection(peer).unwrap().stable_id(),
            stable
        );
        tokio::time::sleep(super::super::VN_CONTROL_LEASE).await;
        vn.control_snapshot(peer, stable).unwrap();
        assert_eq!(vn.peers.read().unwrap()[&peer].remote_l1, None);
        drop(held);
        vn.close().await;
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn member_and_offer_scopes_recall_only_their_vn_tags() {
        let (started, mut attempts) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let recalled = Arc::new(Mutex::new(Vec::new()));
        let writer = DatagramScheduler::spawn(
            MockSink {
                started,
                recalled: recalled.clone(),
            },
            cancel.clone(),
        );
        let lost = Hash::digest(b"lost");
        let kept = Hash::digest(b"kept");
        let peer = p2panda_core::SigningKey::generate().verifying_key();
        let acl = VnPolicySnapshot::default();
        let offer = |id| VnSendTag {
            offer_id: Some(id),
            policy_epoch: 1,
            route_id: Some("same logical route".into()),
            lan_target: None,
            l1_flow: None,
        };
        let l1 = VnSendTag {
            route_id: None,
            offer_id: None,
            ..offer(lost)
        };

        // Preempt the final fragment. The admitted prefix must remain
        // recallable by tag when the offer is withdrawn later.
        assert!(writer.enqueue_normal(vec![frame(b"VN 1"), frame(b"last")], offer(lost)));
        assert_eq!(next(&mut attempts).await.0, frame(b"VN 1"));
        let (last, stalled) = next(&mut attempts).await;
        assert_eq!(last, frame(b"last"));
        writer.enqueue_high_priority(frame(b"DS")).unwrap();
        let (bytes, desktop) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"DS"));
        assert!(stalled.is_closed());
        let stats = writer.stats();
        assert_eq!(stats.normal_dropped_for_priority, 1);
        assert_eq!(
            (stats.normal_queued_packets, stats.normal_queued_bytes),
            (0, 0)
        );
        assert!(recalled.lock().unwrap().is_empty());

        // This time withdrawal wins while a fragment is blocked.
        assert!(writer.enqueue_normal(vec![frame(b"VN 2")], offer(kept)));
        assert!(writer.enqueue_normal(vec![frame(b"blocked"), frame(b"tail")], offer(lost)));
        assert!(writer.enqueue_normal(vec![frame(b"sibling")], offer(kept)));
        assert!(writer.enqueue_normal(vec![frame(b"L1")], l1.clone()));
        desktop.send(()).unwrap();
        assert_eq!(next(&mut attempts).await.0, frame(b"VN 2"));
        let (blocked, mut pending) = next(&mut attempts).await;
        assert_eq!(blocked, frame(b"blocked"));
        writer.enqueue_high_priority(frame(b"DI")).unwrap();
        RevocationScope::withdrawn([lost]).revoke(&writer, peer, &acl);
        assert_eq!(*recalled.lock().unwrap(), vec![1]);
        assert_eq!(writer.stats().normal_cancelled_inflight, 1);
        assert_eq!(writer.stats().normal_purged_revoked, 1);
        assert_eq!(writer.stats().normal_dropped_for_priority, 1);
        timeout(Duration::from_secs(2), pending.closed())
            .await
            .unwrap();
        for expected in [frame(b"DI"), frame(b"sibling"), frame(b"L1")] {
            let (bytes, done) = next(&mut attempts).await;
            assert_eq!(bytes, expected);
            done.send(()).unwrap();
        }
        // Wait for the last admission before fencing the whole member.
        writer.enqueue_high_priority(frame(b"gate")).unwrap();
        let (bytes, gate) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"gate"));
        assert!(writer.enqueue_normal(vec![frame(b"queued L1")], l1));
        assert!(writer.enqueue_normal(vec![frame(b"queued route")], offer(kept)));
        // Another normal-priority service uses its own tag type on this writer.
        struct OtherService;
        assert!(writer.enqueue_normal(vec![frame(b"other service")], OtherService));
        writer.enqueue_high_priority(frame(b"DS")).unwrap();
        RevocationScope::Member.revoke(&writer, peer, &acl);
        assert_eq!(writer.stats().normal_queued_packets, 1);
        assert_eq!(*recalled.lock().unwrap(), vec![1, 2, 4, 5]);
        gate.send(()).unwrap();
        let (bytes, done) = next(&mut attempts).await;
        assert_eq!(bytes, frame(b"DS"));
        done.send(()).unwrap();
        assert_eq!(next(&mut attempts).await.0, frame(b"other service"));
        cancel.cancel();
    }
}

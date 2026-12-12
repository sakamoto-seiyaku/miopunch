//! Virtual-network policy for recalling tagged member datagrams.

use super::{
    BindingChange, FlowDirection, FlowTuple, Hash, Ipv4Addr, RevocationScope, VerifyingKey,
    VnPolicySnapshot, VnProto,
};
use crate::native_member_services::datagram_scheduler::DatagramScheduler;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VnSendTag {
    pub(super) policy_epoch: u64,
    pub(super) l1_flow: Option<(FlowDirection, FlowTuple)>,
    pub(super) route_id: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_member_services::datagram_scheduler::test_support::{MockSink, frame, next};
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{sync::mpsc, time::timeout};
    use tokio_util::sync::CancellationToken;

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
            route_id: Some("same logical route".to_owned()),
            lan_target: None,
            l1_flow: None,
        };
        let l1 = VnSendTag {
            route_id: None,
            offer_id: None,
            ..offer(lost)
        };

        // First two tags have reached the transport. The next packet has one
        // fragment blocked on admission and another still in the VN queue.
        assert!(writer.enqueue_normal(vec![frame(b"VN 1")], offer(lost)));
        assert!(writer.enqueue_normal(vec![frame(b"VN 2")], offer(kept)));
        assert!(writer.enqueue_normal(vec![frame(b"blocked"), frame(b"tail")], offer(lost)));
        assert!(writer.enqueue_normal(vec![frame(b"sibling")], offer(kept)));
        assert!(writer.enqueue_normal(vec![frame(b"L1")], l1.clone()));
        for expected in [frame(b"VN 1"), frame(b"VN 2")] {
            assert_eq!(next(&mut attempts).await.0, expected);
        }
        let (blocked, mut pending) = next(&mut attempts).await;
        assert_eq!(blocked, frame(b"blocked"));
        writer.enqueue_high_priority(frame(b"DI")).unwrap();
        RevocationScope::withdrawn([lost]).revoke(&writer, peer, &acl);
        assert_eq!(*recalled.lock().unwrap(), vec![1]);
        assert_eq!(writer.stats().normal_cancelled_inflight, 1);
        assert_eq!(writer.stats().normal_purged_revoked, 1);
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

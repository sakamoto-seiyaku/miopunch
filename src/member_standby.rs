//! Pending ordinary-member contacts owned by the host's existing maintenance loop.
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use iroh::{EndpointAddr, EndpointId};
use tokio::{
    task::{Id as TaskId, JoinSet},
    time::Instant,
};

use crate::{
    admission_gate::AdmissionGate,
    maintenance_policy::MEMBER_BUILD_LIMIT,
    resources::{ContactClass, ResourceEndpoint},
};

pub(crate) struct MemberStandby {
    tasks: JoinSet<EndpointId>,
    task_peers: HashMap<TaskId, EndpointId>,
    pending: BTreeSet<EndpointId>,
    last: Option<EndpointId>,
    next: Option<Instant>,
}

impl MemberStandby {
    pub(crate) fn new(resources: &ResourceEndpoint) -> Self {
        Self {
            tasks: JoinSet::new(),
            task_peers: HashMap::new(),
            pending: BTreeSet::new(),
            last: None,
            next: resources.member_fusion.as_ref().map(|_| Instant::now()),
        }
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.next
    }

    pub(crate) fn defer_until(&mut self, at: Instant) {
        self.next = self.next.map(|next| next.max(at));
    }

    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) async fn completed(&mut self) {
        match self.tasks.join_next_with_id().await {
            Some(Ok((task_id, id))) => {
                self.task_peers.remove(&task_id);
                self.pending.remove(&id);
            }
            Some(Err(error)) => {
                if let Some(id) = self.task_peers.remove(&error.id()) {
                    self.pending.remove(&id);
                }
                if error.is_panic() {
                    eprintln!("MEMBER_STANDBY_TASK_PANICKED error={error}");
                }
            }
            None => {
                self.task_peers.clear();
                self.pending.clear();
            }
        }
    }

    pub(crate) async fn stop(&mut self) {
        self.tasks.shutdown().await;
        self.task_peers.clear();
        self.pending.clear();
    }

    pub(crate) fn schedule(&mut self, resources: &Arc<ResourceEndpoint>, gate: &AdmissionGate) {
        let now = Instant::now();
        let Some(next) = &mut self.next else { return };
        if now < *next {
            return;
        }
        let policy = resources.maintenance_policy();
        *next = now + Duration::from_millis(policy.exploration_interval_ms);
        if policy.standby_member_limit == Some(0) {
            return;
        }
        let live_fused: BTreeSet<EndpointId> = gate
            .live_member_connections()
            .into_iter()
            .filter(|connection| connection.alpn() == crate::native_network::FUSED_MEMBER_ALPN)
            .map(|connection| connection.remote_id())
            .collect();
        let chosen = self.select_candidates(
            gate.member_contact_peers(),
            &live_fused,
            policy.standby_member_limit,
            |id| resources.contact_ready(id, ContactClass::Standby),
        );
        for id in chosen {
            self.pending.insert(id);
            let resources = resources.clone();
            let handle = self.tasks.spawn(async move {
                let deadline = Instant::now()
                    + Duration::from_millis(resources.maintenance_policy().contact_timeout_ms);
                if let Err(error) = resources
                    .connect_member_background(EndpointAddr::new(id), deadline)
                    .await
                {
                    eprintln!("MEMBER_STANDBY_CONTACT_FAILED peer={id} error={error}");
                }
                id
            });
            self.task_peers.insert(handle.id(), id);
        }
    }

    fn select_candidates(
        &mut self,
        mut peers: Vec<EndpointId>,
        live_fused: &BTreeSet<EndpointId>,
        standby_limit: Option<usize>,
        mut contact_ready: impl FnMut(EndpointId) -> bool,
    ) -> Vec<EndpointId> {
        let mut remaining_slots = standby_limit.map(|limit| {
            let occupied = live_fused.union(&self.pending).count();
            limit.saturating_sub(occupied)
        });
        if remaining_slots == Some(0) {
            return Vec::new();
        }
        peers.sort();
        peers.dedup();
        peers.sort_by_key(|id| (self.last.is_some_and(|last| *id <= last), *id));
        let mut chosen = Vec::new();
        for id in peers {
            if self.pending.len() + chosen.len() >= MEMBER_BUILD_LIMIT
                || remaining_slots == Some(0)
            {
                break;
            }
            if self.pending.contains(&id) || live_fused.contains(&id) || !contact_ready(id) {
                continue;
            }
            self.last = Some(id);
            chosen.push(id);
            if let Some(slots) = &mut remaining_slots {
                *slots = slots.saturating_sub(1);
            }
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panicked_and_aborted_standby_tasks_clear_pending_state() {
        let mut standby = MemberStandby {
            tasks: JoinSet::new(),
            task_peers: HashMap::new(),
            pending: BTreeSet::new(),
            last: None,
            next: None,
        };
        let peer_a = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let peer_b = iroh::SecretKey::from_bytes(&[2; 32]).public();

        standby.pending.insert(peer_a);
        let panic_handle = standby.tasks.spawn(async move {
            panic!("simulated standby panic for {peer_a}");
        });
        standby.task_peers.insert(panic_handle.id(), peer_a);

        standby.pending.insert(peer_b);
        let abort_handle = standby.tasks.spawn(async move {
            std::future::pending::<()>().await;
            peer_b
        });
        standby.task_peers.insert(abort_handle.id(), peer_b);
        abort_handle.abort();

        assert_eq!(standby.len(), 2);
        standby.completed().await;
        assert_eq!(standby.len(), 1);
        standby.completed().await;
        assert_eq!(standby.len(), 0);
        assert!(standby.pending.is_empty());
        assert!(standby.task_peers.is_empty());
    }

    #[test]
    fn standby_scheduler_stops_dialing_when_positive_pool_limit_is_full() {
        let mut standby = MemberStandby {
            tasks: JoinSet::new(),
            task_peers: HashMap::new(),
            pending: BTreeSet::new(),
            last: None,
            next: None,
        };
        let p1 = iroh::SecretKey::from_bytes(&[11; 32]).public();
        let p2 = iroh::SecretKey::from_bytes(&[12; 32]).public();
        let p3 = iroh::SecretKey::from_bytes(&[13; 32]).public();
        let p4 = iroh::SecretKey::from_bytes(&[14; 32]).public();
        let peers = vec![p1, p2, p3, p4];

        // Limit 0 never dials.
        assert!(
            standby
                .select_candidates(peers.clone(), &BTreeSet::new(), Some(0), |_| true)
                .is_empty()
        );

        // Limit 2 with 2 live fused peers is already full: no new background dials.
        let full_live = BTreeSet::from([p1, p2]);
        assert!(
            standby
                .select_candidates(peers.clone(), &full_live, Some(2), |_| true)
                .is_empty()
        );

        // Limit 2 with 1 live peer and 1 pending dial is also full.
        let partial_live = BTreeSet::from([p1]);
        standby.pending.insert(p2);
        assert!(
            standby
                .select_candidates(peers.clone(), &partial_live, Some(2), |_| true)
                .is_empty()
        );

        // When pending finishes and leaves 1 free slot under limit 2, only 1 new peer is chosen.
        standby.pending.clear();
        let chosen = standby.select_candidates(peers.clone(), &partial_live, Some(2), |_| true);
        assert_eq!(chosen.len(), 1);
        assert!(!partial_live.contains(&chosen[0]));

        // Unlimited (None) remains bounded only by MEMBER_BUILD_LIMIT and available peers.
        let unlimited = standby.select_candidates(peers, &BTreeSet::new(), None, |_| true);
        assert_eq!(unlimited.len(), 4.min(MEMBER_BUILD_LIMIT));
    }
}

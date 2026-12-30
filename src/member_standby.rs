//! Pending ordinary-member contacts owned by the host's existing maintenance loop.
use std::{collections::HashMap, sync::Arc, time::Duration};

use iroh::{EndpointAddr, EndpointId};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::Instant,
};

use crate::{admission_gate::AdmissionGate, resources::ResourceEndpoint};

pub(crate) struct MemberStandby {
    tasks: JoinSet<()>,
    pending: HashMap<EndpointId, AbortHandle>,
    next: Option<Instant>,
    last_wake_generation: u64,
}

impl MemberStandby {
    pub(crate) fn new(resources: &ResourceEndpoint) -> Self {
        Self {
            tasks: JoinSet::new(),
            pending: HashMap::new(),
            next: resources
                .member_fusion
                .as_ref()
                .filter(|_| resources.maintenance_policy().standby_member_limit != Some(0))
                .map(|_| Instant::now()),
            last_wake_generation: resources.wake_generation(),
        }
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.next
    }

    pub(crate) fn eligibility_changed(&mut self) {
        if let Some(next) = &mut self.next {
            *next = Instant::now();
        }
    }

    /// Re-arm standby immediately when inbound session mount, fresh side-channel
    /// wakeup, interactive dial, or network generation switch resets backoff.
    pub(crate) fn sync_wake_generation(&mut self, resources: &ResourceEndpoint) {
        let current = resources.wake_generation();
        if current != self.last_wake_generation {
            self.last_wake_generation = current;
            self.eligibility_changed();
        }
    }

    pub(crate) fn defer_until(&mut self, at: Instant) {
        self.next = self.next.map(|next| next.max(at));
    }

    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) async fn completed(&mut self) {
        let id = match self.tasks.join_next_with_id().await {
            Some(Ok((id, ()))) => id,
            Some(Err(error)) => {
                if error.is_panic() {
                    eprintln!("MEMBER_STANDBY_TASK_PANICKED error={error}");
                }
                error.id()
            }
            None => {
                self.pending.clear();
                return;
            }
        };
        // A cancelled task may finish after a replacement was scheduled.
        self.pending.retain(|_, handle| handle.id() != id);
    }

    pub(crate) async fn stop(&mut self) {
        self.tasks.shutdown().await;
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
        let eligible = gate.member_contact_peers().into_iter().collect();
        let live_fused = gate
            .live_member_connections()
            .into_iter()
            .filter(|connection| connection.alpn() == crate::native_network::FUSED_MEMBER_ALPN)
            .map(|connection| connection.remote_id())
            .collect();
        // Live sessions deduplicate peers; only idle sessions consume slots.
        let (fusion, _) = resources.member_fusion.as_ref().expect("standby endpoint");
        let (cancel, ready) =
            resources.reserve_standby(&eligible, &live_fused, fusion.standby_occupancy());
        for id in cancel {
            if let Some(handle) = self.pending.remove(&id) {
                handle.abort();
            }
        }
        let timeout = Duration::from_millis(policy.contact_timeout_ms);
        for attempt in ready {
            let id = attempt.peer();
            let resources = resources.clone();
            let handle = self.tasks.spawn(async move {
                let deadline = Instant::now() + timeout;
                if let Err(error) = resources
                    .connect_reserved_member(attempt, EndpointAddr::new(id), deadline)
                    .await
                {
                    eprintln!("MEMBER_STANDBY_CONTACT_FAILED peer={id} error={error}");
                }
            });
            self.pending.insert(id, handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panicked_and_aborted_standby_tasks_clear_pending_state() {
        let mut standby = MemberStandby {
            tasks: JoinSet::new(),
            pending: HashMap::new(),
            next: None,
            last_wake_generation: 0,
        };
        let peer_a = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let peer_b = iroh::SecretKey::from_bytes(&[2; 32]).public();

        let panic_handle = standby.tasks.spawn(async move {
            panic!("simulated standby panic for {peer_a}");
        });
        standby.pending.insert(peer_a, panic_handle);

        let abort_handle = standby.tasks.spawn(async move {
            std::future::pending::<()>().await;
        });
        abort_handle.abort();
        standby.pending.insert(peer_b, abort_handle);

        assert_eq!(standby.len(), 2);
        standby.completed().await;
        assert_eq!(standby.len(), 1);
        standby.completed().await;
        assert_eq!(standby.len(), 0);
        assert!(standby.pending.is_empty());
        assert!(standby.tasks.is_empty());
    }
}

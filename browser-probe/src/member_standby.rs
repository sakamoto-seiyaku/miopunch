//! Active contacts use the same fused member owner as foreground services.
//! QUIC keeps the selected session alive, and the endpoint owns idle retention.
use super::*;
use crate::maintenance_policy::{
    MEMBER_BUILD_LIMIT,
    standby::{RetryPolicy, Schedule},
};
use futures_util::{
    StreamExt,
    future::{AbortHandle, Abortable},
    stream::FuturesUnordered,
};
use iroh::EndpointId;
use n0_future::time::{Instant, sleep, timeout};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Runtime {
    cancel: CancellationToken,
    done: Option<oneshot::Receiver<()>>,
}

impl Runtime {
    pub(super) fn start(network: &BrowserNetwork, policy: BrowserMaintenancePolicy) -> Self {
        let cancel = network.incoming.cancellation().child_token();
        if policy.standby_member_limit == Some(0) {
            return Self { cancel, done: None };
        }
        let (done, stopped) = oneshot::channel();
        let gate = network.gate.clone();
        let dial = network.service_dialer();
        let member = network.member.clone();
        let worker_cancel = cancel.clone();
        wasm_bindgen_futures::spawn_local(async move {
            maintain(gate, dial, &member, policy, worker_cancel).await;
            member.close().await;
            let _ = done.send(());
        });
        Self {
            cancel,
            done: Some(stopped),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(super) async fn stop(&mut self) {
        self.cancel();
        if let Some(done) = self.done.take() {
            let _ = done.await;
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl SavedNode {
    fn standby_members(&self) -> Option<((NetworkAnchor, u64), BTreeSet<EndpointId>)> {
        if self.stage() != "Complete" {
            return None;
        }
        let anchor = self.invitation().ok()?.anchor;
        let auth = self.management_view().ok()??;
        let local = self.identity();
        if !self
            .authorization
            .is_some_and(|id| auth.membership_authorization_valid(id, local))
        {
            return None;
        }
        let members = auth
            .nodes()
            .into_iter()
            .filter(|(peer, _)| *peer != local)
            .filter_map(|(peer, _)| EndpointId::from_bytes(peer.as_bytes()).ok())
            .collect();
        Some(((anchor, self.generation), members))
    }
}

fn abort_retired(pending: &mut BTreeMap<EndpointId, AbortHandle>, retired: Vec<EndpointId>) {
    for peer in retired {
        if let Some(abort) = pending.remove(&peer) {
            abort.abort();
        }
    }
}

async fn maintain(
    gate: BrowserGate,
    dial: member_services::ServiceDialer,
    member: &iroh::endpoint::MemberFusionEndpoint,
    policy: BrowserMaintenancePolicy,
    cancel: CancellationToken,
) {
    let mut changes = gate.subscribe();
    let mut scope = None;
    // Bound background fan-out, not node-wide ownership. acquire_member joins
    // foreground requests and takes a construction seat only in Fusion.
    let mut schedule = Schedule::new(
        policy.standby_member_limit,
        MEMBER_BUILD_LIMIT,
        RetryPolicy::browser(policy.path_retry_base_ms),
    );
    let started = Instant::now();
    let interval = Duration::from_millis(policy.exploration_interval_ms);
    let budget = Duration::from_millis(policy.contact_timeout_ms);
    let mut jobs = FuturesUnordered::new();
    let mut pending = BTreeMap::new();
    let mut next = started;

    while !cancel.is_cancelled() {
        let Ok(saved) = gate.service_snapshot() else {
            break;
        };
        let (current, eligible) = match saved.standby_members() {
            Some((scope, peers)) => (Some(scope), peers),
            None => (None, BTreeSet::new()),
        };
        if scope != current {
            jobs.clear(); // Dropping the last member dial waiter cancels its shared attempt.
            pending.clear();
            schedule.clear();
            scope = current;
            next = Instant::now();
        }
        let live = gate.live_fused_members();
        let retired = schedule.reconcile(&eligible, &live, started.elapsed());
        abort_retired(&mut pending, retired);

        let now = Instant::now();
        if scope.is_some() && now >= next {
            next = now + interval;
            let idle = member.standby_occupancy();
            for attempt in schedule.start_ready(&eligible, idle, started.elapsed()) {
                let peer = attempt.peer;
                let Ok(address) = saved.service_address_for(peer) else {
                    schedule.finished(attempt, false, started.elapsed());
                    continue;
                };
                if address.addrs.is_empty()
                    && !saved
                        .resources
                        .as_ref()
                        .is_some_and(Configuration::allows_member_data_relay)
                {
                    schedule.finished(attempt, false, started.elapsed());
                    continue;
                }
                let (abort, registration) = AbortHandle::new_pair();
                pending.insert(peer, abort);
                let dial = dial.clone();
                jobs.push(async move {
                    let result = Abortable::new(
                        timeout(
                            budget,
                            dial.acquire_member(address, member_services::FUSED_MEMBER_ALPN),
                        ),
                        registration,
                    )
                    .await;
                    let connected =
                        matches!(result, Ok(Ok(Ok(member))) if member.close_reason().is_none());
                    (attempt, connected)
                });
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = changes.changed() => if result.is_err() { break; },
            result = jobs.next(), if !jobs.is_empty() => {
                if let Some((attempt, connected)) = result
                    && schedule.finished(attempt, connected, started.elapsed())
                {
                    pending.remove(&attempt.peer);
                }
            },
            _ = sleep(next.saturating_duration_since(Instant::now())), if scope.is_some() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_action::ManagementAction;
    use futures_util::FutureExt;

    #[test]
    fn inbound_session_aborts_the_browser_waiter() {
        let key = SigningKey::generate().verifying_key();
        let peer = EndpointId::from_bytes(key.as_bytes()).unwrap();
        let peers = [peer].into();
        let mut schedule = Schedule::new(None, 1, RetryPolicy::browser(1_000));
        let dial = schedule.start_ready(&peers, 0, Duration::ZERO)[0];
        let (abort, registration) = AbortHandle::new_pair();
        let waiter = Abortable::new(std::future::pending::<()>(), registration);
        let mut pending = BTreeMap::from([(peer, abort)]);
        let retired = schedule.reconcile(&peers, &peers, Duration::ZERO);
        abort_retired(&mut pending, retired);
        assert!(pending.is_empty());
        assert!(waiter.now_or_never().unwrap().is_err());
        assert!(!schedule.finished(dial, false, Duration::ZERO));
    }

    #[test]
    fn reopened_browser_uses_current_membership_after_revocation() {
        let admin = SigningKey::generate();
        let peer = SigningKey::generate().verifying_key();
        let mut saved = SavedNode::fresh(*admin.as_bytes());
        saved.create().unwrap();
        assert!(saved.standby_members().is_none());
        saved.recovery_exported = true;
        saved.recovery_saved = true;
        let auth = saved.management_view().unwrap().unwrap();
        let add = saved
            .author_action(&auth, &admin, ManagementAction::AddMember(peer))
            .unwrap();
        let saved = saved.merge_records(vec![(add, None)]).unwrap();
        let id = EndpointId::from_bytes(peer.as_bytes()).unwrap();
        assert_eq!(saved.standby_members().unwrap().1, BTreeSet::from([id]));

        let auth = saved.management_view().unwrap().unwrap();
        let remove = saved
            .author_action(&auth, &admin, ManagementAction::RemoveMember(peer))
            .unwrap();
        let saved = saved.merge_records(vec![(remove, None)]).unwrap();
        let disk = serde_json::to_string(&saved).unwrap();
        let reopened: SavedNode = serde_json::from_str(&disk).unwrap();
        assert!(reopened.standby_members().unwrap().1.is_empty());
    }
}

//! Active contacts use the same fused member owner as foreground services.
//! QUIC keeps the selected session alive, and the endpoint owns idle retention.
use super::*;
use crate::{maintenance_policy::MEMBER_BUILD_LIMIT, standby_schedule::Schedule};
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
            maintain(gate, dial, policy, worker_cancel).await;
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

async fn maintain(
    gate: BrowserGate,
    dial: member_services::ServiceDialer,
    policy: BrowserMaintenancePolicy,
    cancel: CancellationToken,
) {
    let mut changes = gate.subscribe();
    let mut scope = None;
    let mut schedule = Schedule::new(
        Duration::from_millis(policy.path_retry_base_ms),
        Some(crate::standby_schedule::retention_limit(policy.standby_member_limit)),
        MEMBER_BUILD_LIMIT,
    );
    let started = Instant::now();
    let interval = Duration::from_millis(policy.exploration_interval_ms);
    let budget = Duration::from_millis(policy.contact_timeout_ms);
    let mut jobs = FuturesUnordered::new();
    let mut pending = BTreeMap::<EndpointId, (u64, AbortHandle)>::new();
    let mut serial = 0u64;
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
        for peer in schedule.reconcile(&eligible, &live, started.elapsed()) {
            if let Some((_, abort)) = pending.remove(&peer) {
                abort.abort();
            }
        }

        let now = Instant::now();
        if scope.is_some() && now >= next {
            next = now + interval;
            for peer in schedule.start_ready(&eligible, started.elapsed()) {
                let Ok(address) = saved.service_address_for(peer) else {
                    schedule.finished(peer, false, started.elapsed());
                    continue;
                };
                if address.addrs.is_empty()
                    && !saved
                        .resources
                        .as_ref()
                        .is_some_and(Configuration::allows_member_data_relay)
                {
                    schedule.finished(peer, false, started.elapsed());
                    continue;
                }
                serial += 1;
                let id = serial;
                let (abort, registration) = AbortHandle::new_pair();
                pending.insert(peer, (id, abort));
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
                    (peer, id, connected)
                });
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = changes.changed() => if result.is_err() { break; },
            result = jobs.next(), if !jobs.is_empty() => {
                if let Some((peer, id, connected)) = result
                    && pending.get(&peer).is_some_and(|(current, _)| *current == id)
                {
                    pending.remove(&peer);
                    schedule.finished(peer, connected, started.elapsed());
                }
            },
            _ = sleep(next.saturating_duration_since(Instant::now())), if scope.is_some() => {},
        }
    }
}

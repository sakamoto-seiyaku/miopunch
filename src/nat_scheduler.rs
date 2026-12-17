//! Legacy adapters for the shared native UDP phase runner.
use crate::{
    connection_coordinator::connection_diagnostic::AttemptLog, nat_mapping::NodeProbeBudget,
};
use iroh::endpoint::{
    UdpTraversalLease,
    nat_execution::{self, PhaseEvent, PhaseRun},
};
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

pub use iroh::endpoint::{
    nat_execution::{ExecutionTrace, PacketAuth, RandomPortSampler, Winner},
    nat_plan::{DEFAULT_LEGACY_PEER_ALLOWANCE, PhasePlan},
};

type SharedTrace = Arc<Mutex<ExecutionTrace>>;

pub(crate) struct TraceSummary {
    pub trace: SharedTrace,
    pub round: String,
    pub connection_id: usize,
    pub log: AttemptLog,
}
impl Drop for TraceSummary {
    fn drop(&mut self) {
        let trace = self.trace.lock().unwrap_or_else(|error| error.into_inner());
        // The shared diagnostic sink may already be poisoned during an unwind.
        // A best-effort report must not interrupt destruction of the attempt.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.log.event(
                "punch-packets",
                "finished",
                serde_json::json!({
                    "round":self.round, "probes":trace.probes, "responses":trace.responses,
                    "sendErrors":trace.send_errors, "rejectedReceipts":trace.rejected_receipts,
                }),
            );
        }));
        let _ = writeln!(
            std::io::stderr(),
            "LEGACY_TRACE round={} stable_id={} probes={} responses={} ttl_degraded={} random_iterations={} random_draws={} random_skipped={} listener_attempted={} listener_bound={} listener_failed={} send_attempts={} send_errors={} send_aborted={} rejected_receipts={}",
            self.round,
            self.connection_id,
            trace.probes,
            trace.responses,
            trace.ttl_degraded,
            trace.random_iterations,
            trace.random_draws,
            trace.random_skipped,
            trace.listener_attempted,
            trace.listener_bound,
            trace.listener_failed,
            trace.send_attempts,
            trace.send_errors,
            trace.send_aborted,
            trace.rejected_receipts
        );
    }
}

/// No detached work: dropping this future drops every physical receiver,
/// response burst, range loop and random loop. The caller owns all descriptors.
pub async fn run(
    plan: &PhasePlan,
    lease: &mut UdpTraversalLease,
    auth: &PacketAuth,
    budget: &NodeProbeBudget,
    check: &(dyn Fn() -> io::Result<()> + Sync),
) -> io::Result<(Winner, ExecutionTrace)> {
    let trace = Arc::new(Mutex::new(ExecutionTrace::default()));
    let winner = run_with_trace(plan, lease, auth, budget, &trace, check, false, None).await?;
    let trace = trace.lock().expect("NAT execution trace").clone();
    Ok((winner, trace))
}

/// The Attempt retains the ledger even on timeout, cancellation and scope failure.
pub(crate) async fn run_with_trace(
    plan: &PhasePlan,
    lease: &mut UdpTraversalLease,
    auth: &PacketAuth,
    budget: &NodeProbeBudget,
    trace: &SharedTrace,
    check: &(dyn Fn() -> io::Result<()> + Sync),
    peer_sends_immediately: bool,
    round_log: Option<AttemptLog>,
) -> io::Result<Winner> {
    let receiver_wait = cfg!(feature = "nat-lab-test-hooks")
        && std::env::var("MIOCUBE_NAT_LAB_RECEIVER_WAIT").as_deref() == Ok("1");
    let event = |event: PhaseEvent<'_>, elapsed: std::time::Duration| {
        if let Some(log) = round_log {
            let (phase, outcome, response) = match event {
                PhaseEvent::FirstSend { response } => ("punch-first-send", "sent", response),
                PhaseEvent::FirstMatch { winner, .. } => {
                    ("punch-first-receipt", "matched", winner.response)
                }
            };
            log.event(
                phase,
                outcome,
                serde_json::json!({
                    "response": response, "elapsedMs": elapsed.as_millis(),
                }),
            );
        }
    };
    nat_execution::run(
        plan,
        lease,
        auth,
        PhaseRun {
            check,
            allows_remote: None,
            spend: &|| budget.spend_peer_datagram(),
            trace,
            peer_sends_immediately,
            receiver_wait,
            event: &event,
        },
    )
    .await
}

#[cfg(test)]
mod legacy_scheduler_tests {
    //! Observable legacy phase planning and real scheduler behavior.
    use crate::{
        connection_coordinator::{AttemptRole, connection_diagnostic::AttemptLog},
        nat_scheduler::{PhasePlan, RandomPortSampler},
        nat_selector::{Behavior, Role},
    };

    #[test]
    fn trace_summary_recovers_a_poisoned_trace_on_drop() {
        let trace = std::sync::Arc::new(std::sync::Mutex::new(super::ExecutionTrace::default()));
        let poisoned = trace.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison test trace");
        })
        .join();
        let summary = super::TraceSummary {
            trace,
            round: "test".into(),
            connection_id: 1,
            log: AttemptLog::new(AttemptRole::Initiator, "test"),
        };
        assert!(std::panic::catch_unwind(|| drop(summary)).is_ok());
    }
    fn behavior(role: Role, radius: u16) -> Behavior {
        Behavior {
            role,
            ttl: 7,
            send_delay_ms: 2000,
            ports_range: radius,
            ports_random: 0,
            listen_random: 0,
        }
    }

    #[test]
    fn random_sampling_keeps_legacy_bounds_ten_draw_skip_and_per_call_uniqueness() {
        let mut sampler = RandomPortSampler::default();
        assert_eq!(
            sampler.sample(|bounds| {
                assert_eq!(bounds, 1024..65535);
                1024
            }),
            Some(1024)
        );
        assert_eq!(sampler.sample(|_| 1024), None);
        assert_eq!(sampler.draws, 11);
        assert_eq!(sampler.skipped, 1);
        assert_eq!(sampler.sample(|_| 65534), Some(65534));
        let mut another_socket = RandomPortSampler::default();
        assert_eq!(another_socket.sample(|_| 1024), Some(1024));
        for _ in 0..997 {
            sampler.sample(|_| 65534);
        }
        assert_eq!(sampler.draws, 9982);
        assert_eq!(sampler.skipped, 998);
    }

    #[test]
    fn random_listener_pair_has_the_original_thirty_second_read_extension() {
        let mut b = behavior(Role::Sender, 0);
        b.send_delay_ms = 3000;
        b.ports_random = 1000;
        let sender = PhasePlan::new(b, 0, &[], &[], 0);
        assert_eq!(sender.total_budget_ms, 38000);
        assert_eq!(sender.read_budget_ms, 35000);
        b.role = Role::Receiver;
        b.send_delay_ms = 0;
        b.ports_random = 0;
        b.listen_random = 256;
        let receiver = PhasePlan::new(b, 3000, &[], &[], 0);
        assert_eq!(receiver.total_budget_ms, 38000);
        assert_eq!(receiver.read_budget_ms, 38000);
    }
    #[test]
    fn legacy_range_is_inclusive_and_clips_to_valid_udp_ports() {
        for (samples, diff, radius, expected) in [
            (vec!["192.0.2.1:41000"], 5, 10, (40990, 41010)),
            (vec!["192.0.2.1:41000"], 0, 10, (40995, 41005)),
            (vec!["192.0.2.1:41000"], 1, 10, (40994, 41006)),
            (vec!["192.0.2.1:41000"], 6, 10, (40990, 41010)),
            (vec!["192.0.2.1:41000"], 5, 2, (40998, 41002)),
            (vec!["192.0.2.1:1"], 5, 10, (1, 11)),
            (vec!["192.0.2.1:65535"], 5, 10, (65525, 65535)),
            (
                vec!["192.0.2.1:41003", "192.0.2.1:41001", "192.0.2.1:41002"],
                2,
                10,
                (40995, 41009),
            ),
        ] {
            let addresses = samples
                .into_iter()
                .map(|s| s.parse().unwrap())
                .collect::<Vec<_>>();
            let plan = PhasePlan::new(
                behavior(Role::Receiver, radius),
                10000,
                &addresses,
                &[],
                diff,
            );
            assert_eq!(plan.range, Some(expected));
            assert!(plan.explicit.is_empty());
            assert_eq!(plan.total_budget_ms, 15000);
            assert_eq!(plan.read_budget_ms, 13000);
        }
    }
    #[test]
    fn sender_assisted_first_and_only_adjacent_duplicates_compact() {
        let a = "192.0.2.1:41000".parse().unwrap();
        let b = "192.0.2.2:41001".parse().unwrap();
        let plan = PhasePlan::new(behavior(Role::Sender, 0), 0, &[a, a, b, a], &[b, b, a], 0);
        assert_eq!(plan.explicit, vec![b, a, b, a]);
        assert_eq!(plan.candidates, vec![a, b, a]);
        assert_eq!(plan.range, None);
        assert_eq!(plan.read_budget_ms, 5000);
    }
}

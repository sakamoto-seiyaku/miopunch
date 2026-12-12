//! Round-robin standby admission and per-member retry state.
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_CONTROL_SESSIONS: usize = 32;

pub(crate) fn retention_limit(configured: Option<usize>) -> usize {
    configured.unwrap_or(usize::MAX)
}

pub(crate) fn has_gate_slot<'a>(
    existing: impl Iterator<Item = &'a [u8]>,
    requested: &[u8],
) -> bool {
    use miocube_core::member_service::FUSED_MEMBER_ALPN;
    // The endpoint budgets idle fused members after handoff. Its retention
    // limit is not an admission limit on foreground dials or active streams.
    requested == FUSED_MEMBER_ALPN
        || existing.filter(|&alpn| alpn != FUSED_MEMBER_ALPN).count() < MAX_CONTROL_SESSIONS
}

#[derive(Clone, Copy)]
enum State {
    Dialing { failures: u32 },
    Live,
    Retry { failures: u32, at: Duration },
}

pub(crate) struct Schedule<P> {
    peers: BTreeMap<P, State>,
    last: Option<P>,
    base: Duration,
    limit: Option<usize>,
    builds: usize,
}

impl<P: Copy + Ord> Schedule<P> {
    pub(crate) fn new(base: Duration, limit: Option<usize>, builds: usize) -> Self {
        Self {
            peers: BTreeMap::new(),
            last: None,
            base,
            limit,
            builds,
        }
    }

    /// Remove retired peers before considering any dial. Return owners whose
    /// in-flight waits must be cancelled, including when a live inbound wins.
    pub(crate) fn reconcile(
        &mut self,
        eligible: &BTreeSet<P>,
        connected: &BTreeSet<P>,
        now: Duration,
    ) -> Vec<P> {
        let mut cancel = Vec::new();
        let base = self.base;
        self.peers.retain(|peer, state| {
            let eligible = eligible.contains(peer);
            let live = connected.contains(peer);
            if matches!(state, State::Dialing { .. }) && (!eligible || live) {
                cancel.push(*peer);
            }
            if eligible && !live && matches!(state, State::Live) {
                *state = retry(base, 0, now);
            }
            eligible
        });
        for peer in connected.intersection(eligible) {
            self.peers.insert(*peer, State::Live);
        }
        cancel
    }

    pub(crate) fn start_ready(&mut self, eligible: &BTreeSet<P>, now: Duration) -> Vec<P> {
        let pending = self
            .peers
            .values()
            .filter(|state| matches!(state, State::Dialing { .. }))
            .count();
        let live = self
            .peers
            .values()
            .filter(|state| matches!(state, State::Live))
            .count();
        let slots = self.builds.saturating_sub(pending).min(
            self.limit
                .map_or(usize::MAX, |limit| limit.saturating_sub(live + pending)),
        );
        let mut ready: Vec<_> = eligible
            .iter()
            .copied()
            .filter_map(|peer| match self.peers.get(&peer) {
                None => Some((peer, 0)),
                Some(State::Retry { failures, at }) if now >= *at => Some((peer, *failures)),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(peer, _)| (self.last.is_some_and(|last| *peer <= last), *peer));
        ready
            .into_iter()
            .take(slots)
            .map(|(peer, failures)| {
                self.peers.insert(peer, State::Dialing { failures });
                self.last = Some(peer);
                peer
            })
            .collect()
    }

    pub(crate) fn finished(&mut self, peer: P, connected: bool, now: Duration) {
        if let Some(state) = self.peers.get_mut(&peer)
            && let State::Dialing { failures } = *state
        {
            *state = if connected {
                State::Live
            } else {
                retry(self.base, failures, now)
            };
        }
    }

    pub(crate) fn clear(&mut self) {
        self.peers.clear();
        self.last = None;
    }
}

fn retry(base: Duration, failures: u32, now: Duration) -> State {
    let delay = base.saturating_mul(1 << failures.min(16)).min(MAX_BACKOFF);
    State::Retry {
        failures: failures.saturating_add(1),
        at: now.saturating_add(delay),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    #[test]
    fn configured_budget_limits_idle_retention_and_standby_dials() {
        let peers = (0..66).collect();
        for (limit, retention, expected_dials) in
            [(None, usize::MAX, 66), (Some(64), 64, 64), (Some(0), 0, 0)]
        {
            assert_eq!(retention_limit(limit), retention);
            let mut schedule = Schedule::new(seconds(1), limit, 8);
            let mut live = 0;
            loop {
                let ready = schedule.start_ready(&peers, seconds(0));
                if ready.is_empty() {
                    break;
                }
                live += ready.len();
                for peer in ready {
                    schedule.finished(peer, true, seconds(0));
                }
            }
            assert_eq!(live, expected_dials);
        }
    }

    #[test]
    fn full_standby_does_not_reject_fusion_or_consume_control_slots() {
        use miocube_core::{
            admission_rotation_wire::{ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN},
            connection_coordinator::{
                ADMISSION_RECEIPT_ALPN, ADMISSION_REQUEST_ALPN, REPLICA_ALPN,
            },
            member_service::FUSED_MEMBER_ALPN,
        };
        let mut live = vec![FUSED_MEMBER_ALPN; retention_limit(Some(64))];
        assert!(has_gate_slot(live.iter().copied(), FUSED_MEMBER_ALPN));
        for alpn in [
            ADMISSION_REQUEST_ALPN,
            ADMISSION_RECEIPT_ALPN,
            ADMISSION_ROTATION_ALPN,
            ROTATION_DELIVERY_ALPN,
            REPLICA_ALPN,
        ] {
            assert!(has_gate_slot(live.iter().copied(), alpn));
            live.push(alpn);
        }
        live.resize(64 + 31, REPLICA_ALPN);
        assert!(has_gate_slot(live.iter().copied(), REPLICA_ALPN));
        live.push(REPLICA_ALPN);
        assert!(!has_gate_slot(live.iter().copied(), REPLICA_ALPN));
        assert!(has_gate_slot(live.iter().copied(), FUSED_MEMBER_ALPN));
    }

    #[test]
    fn standby_establishes_without_business_and_reuses_live_members_within_the_limit() {
        let mut schedule = Schedule::new(seconds(1), Some(2), 1);
        let peers = [1, 2, 3].into();
        assert_eq!(schedule.start_ready(&peers, seconds(0)), [1]);
        assert!(schedule.start_ready(&peers, seconds(0)).is_empty());
        schedule.finished(1, true, seconds(0));
        assert_eq!(schedule.start_ready(&peers, seconds(0)), [2]);
        assert_eq!(schedule.reconcile(&peers, &[1, 2].into(), seconds(0)), [2]);
        assert!(schedule.start_ready(&peers, seconds(0)).is_empty());
        assert!(
            Schedule::new(seconds(1), Some(0), 1)
                .start_ready(&peers, seconds(0))
                .is_empty()
        );
    }

    #[test]
    fn standby_backs_off_failed_and_disconnected_members_and_recovers() {
        let mut schedule = Schedule::new(seconds(20), Some(1), 1);
        let peers = [1, 2].into();
        let empty = BTreeSet::new();
        assert_eq!(schedule.start_ready(&peers, seconds(0)), [1]);
        schedule.finished(1, false, seconds(0));
        assert_eq!(schedule.start_ready(&peers, seconds(0)), [2]);
        schedule.finished(2, false, seconds(0));
        assert!(schedule.start_ready(&peers, seconds(19)).is_empty());
        assert_eq!(schedule.start_ready(&peers, seconds(20)), [1]);
        schedule.finished(1, false, seconds(20));
        let peer = [1].into();
        schedule.reconcile(&peer, &empty, seconds(21));
        assert!(schedule.start_ready(&peer, seconds(59)).is_empty());
        assert_eq!(schedule.start_ready(&peer, seconds(60)), [1]);
        schedule.finished(1, false, seconds(60));
        assert!(schedule.start_ready(&peer, seconds(119)).is_empty());
        assert_eq!(schedule.start_ready(&peer, seconds(120)), [1]);
        schedule.finished(1, true, seconds(120));
        schedule.reconcile(&peer, &empty, seconds(121));
        assert!(schedule.start_ready(&peer, seconds(140)).is_empty());
        assert_eq!(schedule.start_ready(&peer, seconds(141)), [1]);
    }

    #[test]
    fn standby_revocation_cancels_pending_and_forgets_backoff_and_live_state() {
        let mut schedule = Schedule::new(seconds(5), None, 3);
        let peers = [1, 2, 3].into();
        let empty = BTreeSet::new();
        assert_eq!(schedule.start_ready(&peers, seconds(0)), [1, 2, 3]);
        schedule.finished(1, true, seconds(1));
        schedule.finished(2, false, seconds(1));
        assert_eq!(schedule.reconcile(&empty, &[1].into(), seconds(1)), [3]);
        assert!(schedule.peers.is_empty());
        schedule.finished(3, false, seconds(1)); // A retired owner cannot restore state.
        assert_eq!(schedule.start_ready(&peers, seconds(1)), [1, 2, 3]);
        schedule.clear();
        assert!(schedule.peers.is_empty());
    }
}

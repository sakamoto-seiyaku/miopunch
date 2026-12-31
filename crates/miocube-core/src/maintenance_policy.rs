use serde::{Deserialize, Serialize};

/// Active construction positions shared by the native member endpoint.
pub use iroh::endpoint::MEMBER_BUILD_LIMIT;

/// This node's local effort, independent of membership or resource permission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "SavedPolicy")]
pub struct MaintenancePolicy {
    pub exploration_interval_ms: u64,
    pub discovery_interval_ms: u64,
    /// Legacy setting retained for source compatibility. Construction uses the fixed endpoint limit.
    #[serde(skip_serializing)]
    pub max_concurrent_contacts: usize,
    pub max_neighbors: usize,
    pub quality_interval_ms: u64,
    pub contact_timeout_ms: u64,
    /// Keep all healthy idle peers by default. Zero disables background standby.
    pub standby_member_limit: Option<usize>,
    pub enhanced_udp_cooldown_ms: u64,
    pub path_retry_base_ms: u64,
}
impl Default for MaintenancePolicy {
    fn default() -> Self {
        Self::conservative()
    }
}
impl MaintenancePolicy {
    pub fn conservative() -> Self {
        Self {
            exploration_interval_ms: 5_000,
            standby_member_limit: None,
            enhanced_udp_cooldown_ms: 160_000,
            path_retry_base_ms: 5_000,
            discovery_interval_ms: 15_000,
            max_concurrent_contacts: MEMBER_BUILD_LIMIT,
            max_neighbors: 1,
            quality_interval_ms: 5_000,
            contact_timeout_ms: crate::connection_budget::DEFAULT_MS,
        }
    }
    pub fn active() -> Self {
        Self {
            exploration_interval_ms: 1_000,
            standby_member_limit: None,
            enhanced_udp_cooldown_ms: 32_000,
            path_retry_base_ms: 1_000,
            discovery_interval_ms: 5_000,
            max_concurrent_contacts: MEMBER_BUILD_LIMIT,
            max_neighbors: 4,
            quality_interval_ms: 1_000,
            contact_timeout_ms: crate::connection_budget::DEFAULT_MS,
        }
    }
    pub fn contact_deadline_from(
        &self,
        started: n0_future::time::Instant,
        caller: Option<n0_future::time::Instant>,
    ) -> n0_future::time::Instant {
        crate::connection_budget::contact_deadline_from(
            started,
            std::time::Duration::from_millis(self.contact_timeout_ms),
            caller,
        )
    }

    pub fn validate(&self) -> std::io::Result<()> {
        if !(250..=60_000).contains(&self.exploration_interval_ms)
            || !(1_000..=120_000).contains(&self.discovery_interval_ms)
            || !(1..=8).contains(&self.max_neighbors)
            || self.enhanced_udp_cooldown_ms == 0
            || self.enhanced_udp_cooldown_ms > 1_920_000
            || !(1..=60_000).contains(&self.path_retry_base_ms)
            || !(250..=30_000).contains(&self.quality_interval_ms)
            || !(100..=crate::connection_budget::MAX_MS).contains(&self.contact_timeout_ms)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "node maintenance budget is outside bounded limits",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct SavedPolicy {
    exploration_interval_ms: u64,
    discovery_interval_ms: u64,
    max_concurrent_contacts: usize,
    max_neighbors: usize,
    quality_interval_ms: u64,
    contact_timeout_ms: u64,
    max_standby_member_connections: Option<usize>,
    #[serde(default, deserialize_with = "saved_standby_limit")]
    standby_member_limit: Option<Option<usize>>,
    enhanced_udp_cooldown_ms: Option<u64>,
    path_retry_base_ms: Option<u64>,
}

impl Default for SavedPolicy {
    fn default() -> Self {
        let old = MaintenancePolicy::conservative();
        Self {
            exploration_interval_ms: old.exploration_interval_ms,
            discovery_interval_ms: old.discovery_interval_ms,
            max_concurrent_contacts: old.max_concurrent_contacts,
            max_neighbors: old.max_neighbors,
            quality_interval_ms: old.quality_interval_ms,
            contact_timeout_ms: old.contact_timeout_ms,
            max_standby_member_connections: None,
            standby_member_limit: None,
            enhanced_udp_cooldown_ms: None,
            path_retry_base_ms: None,
        }
    }
}

impl From<SavedPolicy> for MaintenancePolicy {
    fn from(saved: SavedPolicy) -> Self {
        let active = Self::active();
        let profile = if saved.discovery_interval_ms == active.discovery_interval_ms
            && matches!(saved.max_concurrent_contacts, 4 | 8)
            && saved.max_neighbors == active.max_neighbors
            && saved.quality_interval_ms == active.quality_interval_ms
            && saved.contact_timeout_ms == active.contact_timeout_ms
        {
            active
        } else {
            Self::conservative()
        };
        Self {
            exploration_interval_ms: saved.exploration_interval_ms,
            discovery_interval_ms: saved.discovery_interval_ms,
            max_concurrent_contacts: MEMBER_BUILD_LIMIT,
            max_neighbors: saved.max_neighbors,
            quality_interval_ms: saved.quality_interval_ms,
            contact_timeout_ms: saved.contact_timeout_ms,
            // The old 1/4 values were persisted profile defaults, including on
            // nodes with independently tuned timing/budget fields. The new key
            // preserves explicit limits and lets null override a legacy value.
            standby_member_limit: saved.standby_member_limit.unwrap_or_else(|| {
                saved
                    .max_standby_member_connections
                    .filter(|limit| !matches!(limit, 1 | 4))
            }),
            enhanced_udp_cooldown_ms: saved
                .enhanced_udp_cooldown_ms
                .unwrap_or(profile.enhanced_udp_cooldown_ms),
            path_retry_base_ms: saved
                .path_retry_base_ms
                .unwrap_or(profile.path_retry_base_ms),
        }
    }
}

fn saved_standby_limit<'de, D>(value: D) -> Result<Option<Option<usize>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<usize>::deserialize(value).map(Some)
}

/// Run one host-owned manual ping session for a peer. A control-plane
/// observer timing out must not drop this future or manufacture a result.
/// Stop by cancelling the session, not by delivering a synthetic probe.
pub async fn run_ping_rounds<T, F>(
    cancel: &tokio_util::sync::CancellationToken,
    mut ping: impl FnMut() -> F,
    mut publish: impl FnMut(T),
) where
    F: Future<Output = T>,
{
    use n0_future::time::{Duration, Instant, sleep};
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let next = Instant::now() + Duration::from_secs(1);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = ping() => publish(result),
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = sleep(next.saturating_duration_since(Instant::now())) => {}
        }
    }
}

/// Applies symmetric `±jitter_percent` millisecond jitter to `delay` (clamped
/// to at least 1 ms when `delay` is non-zero).
pub fn jittered_delay(delay: std::time::Duration, jitter_percent: u8) -> std::time::Duration {
    if jitter_percent == 0 || delay.is_zero() {
        return delay;
    }
    let delay_ms = delay.as_millis().min(u64::MAX as u128) as u64;
    if delay_ms == 0 {
        return delay;
    }
    let span = (delay_ms.saturating_mul(u64::from(jitter_percent)) / 100).max(1);
    let range = span.saturating_mul(2).saturating_add(1);
    let offset = rand::random::<u64>() % range;
    std::time::Duration::from_millis(delay_ms.saturating_sub(span).saturating_add(offset).max(1))
}

/// Standby decisions use elapsed time supplied by the host. A dial is a
/// reservation, not a task: the host starts and cancels its own waiters.
pub mod standby {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ops::Bound::{Excluded, Unbounded},
        time::Duration,
    };

    #[derive(Clone, Copy)]
    pub struct RetryPolicy {
        pub base: Duration,
        pub cap: Duration,
        pub back_off_on_disconnect: bool,
        pub jitter_percent: u8,
    }

    impl RetryPolicy {
        // Native retries a lost session at the next exploration tick, backing
        // off exponentially up to 300s with ±20% jitter for offline peers.
        pub const NATIVE: Self = Self {
            base: Duration::from_secs(1),
            cap: Duration::from_secs(300),
            back_off_on_disconnect: false,
            jitter_percent: 20,
        };

        pub fn browser(path_retry_base_ms: u64) -> Self {
            Self {
                base: Duration::from_millis(path_retry_base_ms),
                cap: Duration::from_secs(60),
                back_off_on_disconnect: true,
                jitter_percent: 0,
            }
        }

        fn initial_delay(self) -> Duration {
            self.base.min(self.cap)
        }

        fn after_failure(self, delay: Duration, failures: u32, now: Duration) -> State {
            let capped = delay.min(self.cap);
            let scheduled = super::jittered_delay(capped, self.jitter_percent);
            State::Retry {
                at: now.saturating_add(scheduled),
                next_delay: capped.saturating_mul(2).min(self.cap),
                failures: failures.saturating_add(1),
            }
        }
    }

    /// The serial distinguishes a cancelled waiter from a new dial of the
    /// same member, even across a change of network scope.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Dial<P> {
        pub peer: P,
        serial: u64,
    }

    #[derive(Clone, Copy)]
    enum State {
        Dialing {
            serial: u64,
            delay: Duration,
            failures: u32,
        },
        Live,
        Retry {
            at: Duration,
            next_delay: Duration,
            failures: u32,
        },
    }

    pub struct Schedule<P> {
        peers: BTreeMap<P, State>,
        last: Option<P>,
        serial: u64,
        limit: Option<usize>,
        builds: usize,
        retry: RetryPolicy,
    }

    impl<P: Copy + Ord> Schedule<P> {
        pub fn new(limit: Option<usize>, builds: usize, retry: RetryPolicy) -> Self {
            Self {
                peers: BTreeMap::new(),
                last: None,
                serial: 0,
                limit,
                builds,
                retry,
            }
        }

        pub fn clear(&mut self) {
            self.peers.clear();
            self.last = None;
        }

        /// Reconcile even between exploration ticks. Retire revoked owners
        /// and let a live inbound session preempt its outbound waiter.
        pub fn reconcile(
            &mut self,
            eligible: &BTreeSet<P>,
            connected: &BTreeSet<P>,
            now: Duration,
        ) -> Vec<P> {
            let mut cancel = Vec::new();
            let retry = self.retry;
            self.peers.retain(|peer, state| {
                let allowed = eligible.contains(peer);
                let live = connected.contains(peer);
                if matches!(state, State::Dialing { .. }) && (!allowed || live) {
                    cancel.push(*peer);
                }
                if allowed && !live && matches!(state, State::Live) {
                    if !retry.back_off_on_disconnect {
                        return false;
                    }
                    *state = retry.after_failure(retry.initial_delay(), 0, now);
                }
                allowed
            });
            for &peer in connected.intersection(eligible) {
                self.peers.insert(peer, State::Live);
            }
            cancel
        }

        /// Deduplicate using live identities, charge only the endpoint's idle
        /// occupancy and the still in-flight background reservations.
        pub fn start_ready(
            &mut self,
            eligible: &BTreeSet<P>,
            idle_occupancy: usize,
            now: Duration,
        ) -> Vec<Dial<P>> {
            let dialing = self
                .peers
                .values()
                .filter(|s| matches!(s, State::Dialing { .. }))
                .count();
            let slots = self
                .limit
                .unwrap_or(usize::MAX)
                .saturating_sub(idle_occupancy);
            let available = slots.min(self.builds).saturating_sub(dialing);
            let mut ready = Vec::new();
            let after = self.last.map_or(Unbounded, Excluded);
            let first = eligible.range((after, Unbounded));
            let wrap = self
                .last
                .into_iter()
                .flat_map(|last| eligible.range(..=last));
            for &peer in first.chain(wrap) {
                if ready.len() == available {
                    break;
                }
                if !matches!(self.peers.get(&peer), Some(State::Live))
                    && let Some(dial) = self.start_requested(peer, now)
                {
                    ready.push(dial);
                    self.last = Some(peer);
                }
            }
            ready
        }

        fn ready_state(&self, peer: P, now: Duration) -> Option<(Duration, u32)> {
            match self.peers.get(&peer) {
                None | Some(State::Live) => Some((self.retry.initial_delay(), 0)),
                Some(State::Retry {
                    at,
                    next_delay,
                    failures,
                }) if now >= *at => Some((*next_delay, *failures)),
                _ => None,
            }
        }

        pub fn contact_ready(&self, peer: P, now: Duration) -> bool {
            self.ready_state(peer, now).is_some()
        }

        pub fn is_backing_off(&self, peer: P, now: Duration) -> bool {
            matches!(self.peers.get(&peer), Some(State::Retry { at, .. }) if now < *at)
        }

        pub fn consecutive_failures(&self, peer: P) -> u32 {
            match self.peers.get(&peer) {
                Some(State::Dialing { failures, .. } | State::Retry { failures, .. }) => *failures,
                None | Some(State::Live) => 0,
            }
        }

        pub fn retry_at(&self, peer: P) -> Option<Duration> {
            match self.peers.get(&peer) {
                Some(State::Retry { at, .. }) => Some(*at),
                _ => None,
            }
        }

        pub fn next_delay(&self, peer: P) -> Option<Duration> {
            match self.peers.get(&peer) {
                Some(State::Retry { next_delay, .. }) => Some(*next_delay),
                Some(State::Dialing { delay, .. }) => Some(*delay),
                None | Some(State::Live) => None,
            }
        }

        /// A host-requested background acquisition shares the in-flight and
        /// retry guard, but may reuse a live session even with standby disabled.
        pub fn start_requested(&mut self, peer: P, now: Duration) -> Option<Dial<P>> {
            let (delay, failures) = self.ready_state(peer, now)?;
            self.serial += 1;
            let serial = self.serial;
            self.peers.insert(
                peer,
                State::Dialing {
                    serial,
                    delay,
                    failures,
                },
            );
            Some(Dial { peer, serial })
        }

        /// Returns false for a late result from an already retired owner.
        pub fn finished(&mut self, dial: Dial<P>, connected: bool, now: Duration) -> bool {
            if let Some(State::Dialing {
                serial,
                delay,
                failures,
            }) = self.peers.get(&dial.peer).copied()
                && serial == dial.serial
            {
                let state = if connected {
                    State::Live
                } else {
                    self.retry.after_failure(delay, failures, now)
                };
                self.peers.insert(dial.peer, state);
                true
            } else {
                false
            }
        }

        /// Dropping an unfinished wait is not a failed contact.
        pub fn cancelled(&mut self, dial: Dial<P>) {
            if let Some(State::Dialing {
                serial,
                delay,
                failures,
            }) = self.peers.get(&dial.peer).copied()
                && serial == dial.serial
            {
                self.peers.insert(
                    dial.peer,
                    State::Retry {
                        at: Duration::ZERO,
                        next_delay: delay,
                        failures,
                    },
                );
            }
        }

        /// Fresh contact evidence resets backoff, never an in-flight owner.
        pub fn reset_retry(&mut self, peer: P) {
            match self.peers.get_mut(&peer) {
                Some(State::Retry { .. }) => {
                    self.peers.remove(&peer);
                }
                Some(State::Dialing {
                    delay, failures, ..
                }) => {
                    *delay = self.retry.initial_delay();
                    *failures = 0;
                }
                _ => {}
            }
        }

        /// Network transitions clear every peer's retry backoff without
        /// aborting in-flight dials or live sessions.
        pub fn reset_all_retries(&mut self) {
            self.peers.retain(|_, state| match state {
                State::Retry { .. } => false,
                State::Dialing {
                    delay, failures, ..
                } => {
                    *delay = self.retry.initial_delay();
                    *failures = 0;
                    true
                }
                State::Live => true,
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn idle_budget_and_concurrent_build_limit_are_independent() {
            let peers = (0..66).collect();
            for (limit, expected) in [(None, 66usize), (Some(64), 64), (Some(0), 0)] {
                let mut schedule = Schedule::new(limit, 8, RetryPolicy::NATIVE);
                let mut live = 0;
                loop {
                    let ready = schedule.start_ready(&peers, live, Duration::ZERO);
                    assert_eq!(ready.len(), (expected - live).min(8));
                    if ready.is_empty() {
                        break;
                    }
                    assert!(
                        schedule
                            .start_ready(&peers, live, Duration::ZERO)
                            .is_empty()
                    );
                    live += ready.len();
                    for dial in ready {
                        assert!(schedule.finished(dial, true, Duration::ZERO));
                    }
                }
                assert_eq!(live, expected);
            }
        }

        #[test]
        fn active_live_member_releases_idle_slot_without_becoming_dialable() {
            let peers = [1, 2].into();
            let live = [1].into();
            let now = Duration::ZERO;
            let mut schedule = Schedule::new(Some(1), 1, RetryPolicy::NATIVE);
            schedule.reconcile(&peers, &live, now);
            assert!(schedule.start_ready(&peers, 1, now).is_empty());
            schedule.reconcile(&peers, &live, now);
            let ready = schedule.start_ready(&peers, 0, now);
            assert_eq!(ready.len(), 1);
            assert_eq!(ready[0].peer, 2);
            schedule.cancelled(ready[0]);
            schedule.reconcile(&peers, &live, now);
            assert!(schedule.start_ready(&peers, 1, now).is_empty());
        }

        #[test]
        fn inbound_win_releases_a_build_but_still_occupies_one_member_slot() {
            let peers = [1, 2, 3, 4].into();
            let now = Duration::ZERO;
            let mut schedule = Schedule::new(Some(2), 2, RetryPolicy::NATIVE);
            let first = schedule.start_ready(&peers, 0, now);
            assert_eq!(first.len(), 2);
            assert_eq!([first[0].peer, first[1].peer], [1, 2]);
            assert_eq!(schedule.reconcile(&peers, &[1].into(), now), [1]);
            assert!(!schedule.finished(first[0], false, now));

            // One free build, but one live member and one pending fill the pool.
            assert!(schedule.start_ready(&peers, 1, now).is_empty());
            schedule.finished(first[1], false, now);
            let ready = schedule.start_ready(&peers, 1, now);
            assert_eq!(ready.len(), 1);
            assert_eq!(ready[0].peer, 3);
            schedule.finished(ready[0], true, now);
            assert!(schedule.start_ready(&peers, 2, now).is_empty());
            schedule.reconcile(&peers, &[1, 3, 4].into(), now);
            let later = Duration::from_secs(2);
            assert!(schedule.start_ready(&peers, 3, later).is_empty());
        }

        #[test]
        fn cursor_survives_member_changes_and_wraps_past_due_retries() {
            let mut schedule = Schedule::new(Some(1), 2, RetryPolicy::NATIVE);
            let mut peers = [2, 4].into();
            let empty = BTreeSet::new();
            for (tick, expected) in [2, 4, 1, 3, 4].into_iter().enumerate() {
                let now = Duration::from_secs(tick as u64);
                schedule.reconcile(&peers, &empty, now);
                let ready = schedule.start_ready(&peers, 0, now);
                assert_eq!(ready.len(), 1);
                assert_eq!(ready[0].peer, expected);
                schedule.finished(ready[0], false, now);
                if tick == 1 {
                    peers = [1, 3, 4].into();
                }
            }
        }

        #[test]
        fn failures_double_to_the_host_cap_and_success_resets_the_delay() {
            assert_eq!(RetryPolicy::NATIVE.cap, Duration::from_secs(300));
            for (policy, delays) in [
                (
                    RetryPolicy::NATIVE,
                    &[1u64, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300][..],
                ),
                (
                    RetryPolicy::browser(20_000),
                    &[20u64, 40, 60, 60, 60, 60, 60][..],
                ),
            ] {
                let mut schedule = Schedule::new(None, 1, policy);
                let peers = [1].into();
                let mut now = Duration::ZERO;
                for (step, &delay) in delays.iter().enumerate() {
                    let dial = schedule.start_ready(&peers, 0, now)[0];
                    schedule.finished(dial, false, now);
                    assert_eq!(schedule.consecutive_failures(1), (step + 1) as u32);
                    let jitter = u64::from(policy.jitter_percent);
                    let min_ms = delay * 1_000 * (100 - jitter) / 100;
                    let max_ms = delay * 1_000 * (100 + jitter) / 100;
                    let early = now + Duration::from_millis(min_ms) - Duration::from_millis(1);
                    assert!(schedule.is_backing_off(1, early));
                    assert!(schedule.start_ready(&peers, 0, early).is_empty());
                    now += Duration::from_millis(max_ms);
                    assert!(!schedule.is_backing_off(1, now));
                }
                let dial = schedule.start_ready(&peers, 0, now)[0];
                schedule.finished(dial, true, now);
                assert_eq!(schedule.consecutive_failures(1), 0);
                schedule.reconcile(&peers, &BTreeSet::new(), now);
                if policy.back_off_on_disconnect {
                    let early = now + policy.base - Duration::from_millis(1);
                    assert!(schedule.start_ready(&peers, 0, early).is_empty());
                    now += policy.base;
                }
                assert_eq!(schedule.start_ready(&peers, 0, now)[0].peer, 1);
            }
        }

        #[test]
        fn reset_all_retries_clears_native_300s_backoff_and_failure_counts() {
            let mut schedule = Schedule::new(None, 2, RetryPolicy::NATIVE);
            let peers = [1, 2].into();
            let mut now = Duration::ZERO;
            for _ in 0..10 {
                let dial = schedule.start_ready(&[1].into(), 0, now)[0];
                schedule.finished(dial, false, now);
                now += Duration::from_secs(360);
            }
            assert!(schedule.consecutive_failures(1) >= 10);
            let dial = schedule.start_ready(&[1].into(), 0, now)[0];
            schedule.finished(dial, false, now);
            assert!(schedule.is_backing_off(1, now + Duration::from_secs(239)));

            let live_dial = schedule.start_ready(&[2].into(), 0, now)[0];
            schedule.reset_all_retries();
            assert!(!schedule.is_backing_off(1, now));
            assert_eq!(schedule.consecutive_failures(1), 0);
            assert!(schedule.contact_ready(1, now));
            // In-flight dial for peer 2 is preserved.
            assert!(!schedule.contact_ready(2, now));
            assert!(schedule.finished(live_dial, true, now));
            assert_eq!(schedule.start_ready(&peers, 1, now)[0].peer, 1);
        }

        #[test]
        fn revocation_and_reopen_retire_old_waiters_and_forget_retry_and_live_state() {
            let mut schedule = Schedule::new(None, 3, RetryPolicy::browser(5_000));
            let peers = [1, 2, 3].into();
            let now = Duration::ZERO;
            let old = schedule.start_ready(&peers, 0, now);
            schedule.finished(old[0], true, now);
            schedule.finished(old[1], false, now);
            assert_eq!(schedule.reconcile(&BTreeSet::new(), &[1].into(), now), [3]);
            let current = schedule.start_ready(&peers, 0, now);
            assert_eq!(current.len(), 3);
            assert!(!schedule.finished(old[2], false, now));
            assert!(schedule.finished(current[2], true, now));

            schedule.clear();
            let reopened = schedule.start_ready(&peers, 0, now);
            assert_eq!(reopened.len(), 3);
            schedule.cancelled(current[0]);
            assert!(schedule.finished(reopened[0], true, now));
        }

        #[test]
        fn requested_contacts_share_retry_and_cancellation_without_enabling_standby() {
            let mut schedule = Schedule::new(Some(0), 1, RetryPolicy::NATIVE);
            let now = Duration::ZERO;
            let first = schedule.start_requested(1, now).unwrap();
            schedule.reset_retry(1);
            assert!(schedule.start_requested(1, now).is_none());
            schedule.cancelled(first);
            let retry = schedule.start_requested(1, now).unwrap();
            schedule.finished(retry, false, now);
            assert!(!schedule.contact_ready(1, now));
            assert!(schedule.start_requested(1, now).is_none());
            schedule.reset_retry(1);
            assert!(schedule.contact_ready(1, now));
            assert!(schedule.start_ready(&[1].into(), 0, now).is_empty());
            assert!(schedule.start_requested(1, now).is_some());
        }

        #[test]
        fn offline_peer_backoff_progresses_monotonically_without_reconcile_reset() {
            let mut schedule = Schedule::new(None, 1, RetryPolicy::NATIVE);
            let eligible = [1].into();
            let empty = BTreeSet::new();
            let mut now = Duration::ZERO;
            let expected_next_delays = [2u64, 4, 8, 16, 32, 64, 128, 256, 300, 300];
            let mut attempts = 0usize;

            for (idx, &expected_next) in expected_next_delays.iter().enumerate() {
                schedule.reconcile(&eligible, &empty, now);
                let ready = schedule.start_ready(&eligible, 0, now);
                assert_eq!(ready.len(), 1);
                attempts += 1;

                // Simulate a realistic 15s contact timeout before the dial fails;
                // backoff must continue growing cleanly rather than resetting to base.
                now += Duration::from_secs(15);
                assert!(schedule.finished(ready[0], false, now));
                assert_eq!(schedule.consecutive_failures(1), (idx + 1) as u32);
                assert_eq!(
                    schedule.next_delay(1),
                    Some(Duration::from_secs(expected_next))
                );
                let retry_at = schedule.retry_at(1).expect("retry scheduled");
                assert!(retry_at > now);

                // Periodic membership reconcile while offline must NOT reset backoff.
                schedule.reconcile(&eligible, &empty, now + Duration::from_millis(500));
                assert_eq!(schedule.retry_at(1), Some(retry_at));
                assert_eq!(
                    schedule.next_delay(1),
                    Some(Duration::from_secs(expected_next))
                );
                assert!(schedule.is_backing_off(1, retry_at - Duration::from_millis(1)));

                now = retry_at;
            }
            assert_eq!(attempts, expected_next_delays.len());
            assert!(
                now >= Duration::from_secs(600),
                "10 failed offline rounds should span well past 10 minutes instead of ~60s loops, got {now:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_an_unfinished_host_ping_publishes_no_measurement() {
        let stop = tokio_util::sync::CancellationToken::new();
        let calls = std::cell::Cell::new(0);
        let mut rounds = std::pin::pin!(super::run_ping_rounds(
            &stop,
            || {
                calls.set(calls.get() + 1);
                std::future::pending::<()>()
            },
            |_| panic!("no probe has completed"),
        ));
        assert!(futures_util::poll!(&mut rounds).is_pending());
        assert_eq!(calls.get(), 1);
        stop.cancel();
        rounds.await;
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn saved_profiles_round_trip_and_migrate_independently_of_exploration() {
        for default in [
            MaintenancePolicy::active(),
            MaintenancePolicy::conservative(),
        ] {
            for interval in [1000, 30_000] {
                let policy = MaintenancePolicy {
                    exploration_interval_ms: interval,
                    ..default.clone()
                };
                let mut saved = serde_json::to_value(&policy).unwrap();
                for key in [
                    "standby_member_limit",
                    "enhanced_udp_cooldown_ms",
                    "path_retry_base_ms",
                ] {
                    saved.as_object_mut().unwrap().remove(key);
                }
                assert_eq!(
                    serde_json::from_value::<MaintenancePolicy>(saved.clone()).unwrap(),
                    policy
                );
                saved["path_retry_base_ms"] = 725.into();
                assert_eq!(
                    serde_json::from_value::<MaintenancePolicy>(saved)
                        .unwrap()
                        .path_retry_base_ms,
                    725
                );
            }
        }
        let config: MaintenancePolicy =
            serde_json::from_str(r#"{"max_neighbors":7,"exploration_interval_ms":30000}"#).unwrap();
        assert_eq!(config.standby_member_limit, None);
        assert_eq!(config.enhanced_udp_cooldown_ms, 160_000);
    }

    #[test]
    fn old_standby_defaults_migrate_without_changing_effort_or_explicit_new_limits() {
        for old_limit in [1, 4] {
            let mut saved = serde_json::to_value(MaintenancePolicy::active()).unwrap();
            saved
                .as_object_mut()
                .unwrap()
                .remove("standby_member_limit");
            saved["max_standby_member_connections"] = old_limit.into();
            saved["exploration_interval_ms"] = 30_000.into();
            saved["max_concurrent_contacts"] = 2.into();
            saved["enhanced_udp_cooldown_ms"] = 725.into();
            let migrated: MaintenancePolicy = serde_json::from_value(saved).unwrap();
            assert_eq!(migrated.standby_member_limit, None);
            assert_eq!(migrated.exploration_interval_ms, 30_000);
            assert_eq!(migrated.max_concurrent_contacts, 8);
            assert_eq!(migrated.enhanced_udp_cooldown_ms, 725);
        }
        for limit in [0, 2, 8] {
            let saved = serde_json::json!({"max_standby_member_connections": limit});
            let policy: MaintenancePolicy = serde_json::from_value(saved).unwrap();
            assert_eq!(policy.standby_member_limit, Some(limit));
        }
        for limit in [None, Some(0), Some(1), Some(4), Some(8)] {
            let saved = serde_json::json!({"max_standby_member_connections": 2, "standby_member_limit": limit});
            let policy: MaintenancePolicy = serde_json::from_value(saved).unwrap();
            assert_eq!(policy.standby_member_limit, limit);
            let canonical = serde_json::to_value(&policy).unwrap();
            assert!(canonical.get("max_standby_member_connections").is_none());
            assert_eq!(
                serde_json::from_value::<MaintenancePolicy>(canonical).unwrap(),
                policy
            );
        }
    }
}

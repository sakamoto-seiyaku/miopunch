//! Whole connection and active path-building budgets shared by both platforms.
//! Stages consume an existing absolute caller deadline; persisted shorter policy
//! values remain explicit choices and are never migrated by these defaults.
use n0_future::time::Instant;
use std::time::Duration;

pub(crate) const DEFAULT_MS: u64 = 60_000;
pub const MAX_MS: u64 = 300_000;
pub const DEFAULT: Duration = Duration::from_millis(DEFAULT_MS);
pub const MAX: Duration = Duration::from_millis(MAX_MS);

/// Bound a handshake stage by the caller's remaining clock. Incoming exchanges
/// without local caller metadata retain a bounded fallback, not a new caller clock.
pub fn remaining(deadline: Option<n0_future::time::Instant>) -> Duration {
    deadline.map_or(DEFAULT, |deadline| {
        MAX.min(deadline.saturating_duration_since(n0_future::time::Instant::now()))
    })
}

pub fn deadline(caller: Option<n0_future::time::Instant>) -> n0_future::time::Instant {
    let now = n0_future::time::Instant::now();
    caller.map_or(now + DEFAULT, |deadline| deadline.min(now + MAX))
}

/// Stamp once at submission, before joining the per-peer queue.
pub fn contact_deadline_from(
    started: Instant,
    timeout: Duration,
    caller: Option<Instant>,
) -> Instant {
    let configured = started + timeout.min(MAX);
    caller.map_or(configured, |at| at.min(configured))
}

/// Check after acquiring the queue position, before constructing a dial.
/// A zero timeout alone can still poll an immediately ready operation.
pub fn remaining_at(deadline: Instant, now: Instant) -> Option<Duration> {
    (now < deadline).then(|| deadline.saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_time_consumes_the_configured_and_caller_budgets() {
        let start = Instant::now();
        let limit = Duration::from_secs(1);
        let at = contact_deadline_from(start, limit, None);
        assert_eq!(
            remaining_at(at, start + Duration::from_millis(700)),
            Some(Duration::from_millis(300))
        );
        assert_eq!(remaining_at(at, start + Duration::from_millis(1400)), None);
        let caller = start + Duration::from_millis(200);
        assert_eq!(contact_deadline_from(start, limit, Some(caller)), caller);
        assert_eq!(remaining_at(caller, caller), None);
    }

    #[test]
    fn deadline_defaults_to_60s_without_caller() {
        let before = n0_future::time::Instant::now();
        let got = deadline(None);
        let after = n0_future::time::Instant::now();
        assert!(got >= before + DEFAULT);
        assert!(got <= after + DEFAULT);
    }

    #[test]
    fn deadline_preserves_long_caller_budget_up_to_max() {
        let now = n0_future::time::Instant::now();
        let short = now + Duration::from_secs(10);
        assert_eq!(deadline(Some(short)), short);

        let long = now + Duration::from_secs(180);
        assert_eq!(deadline(Some(long)), long);

        let before_cap = n0_future::time::Instant::now();
        let over_max = before_cap + Duration::from_secs(600);
        let capped = deadline(Some(over_max));
        let after_cap = n0_future::time::Instant::now();
        assert!(capped >= before_cap + MAX);
        assert!(capped <= after_cap + MAX);

        let rem = remaining(Some(over_max));
        assert_eq!(rem, MAX);
    }

    #[test]
    fn deadline_keeps_elapsed_caller_deadline_expired() {
        let past = n0_future::time::Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(n0_future::time::Instant::now);
        assert!(deadline(Some(past)) <= n0_future::time::Instant::now());
        assert_eq!(remaining(Some(past)), Duration::ZERO);
    }
}

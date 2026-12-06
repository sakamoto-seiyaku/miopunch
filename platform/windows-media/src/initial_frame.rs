use std::time::{Duration, Instant};

/// Wait briefly for natural DWM presentation before nudging a completely static
/// desktop so active screens emit zero synthetic wake events.
pub const INITIAL_FRAME_NUDGE_DELAY: Duration = Duration::from_millis(150);

/// Minimum interval between synthetic DWM nudges while still waiting for the
/// very first encoded desktop keyframe of a session or codec switch.
pub const INITIAL_FRAME_NUDGE_INTERVAL: Duration = Duration::from_millis(350);

/// Decide whether a successfully acquired DXGI duplication surface should be
/// encoded.
///
/// During steady-state capture (`accept_unchanged == false`), DXGI pointer-only
/// or unchanged acquisitions (`accumulated_frames == 0 || last_present_qpc == 0`)
/// are skipped to avoid re-encoding static desktops. Before the first encoded
/// keyframe of a session or codec switch (`accept_unchanged == true`), the
/// duplicated surface already holds the current desktop image and must be
/// accepted so viewers do not time out waiting for an initial keyframe.
pub fn should_accept_acquired_frame(
    accept_unchanged: bool,
    accumulated_frames: u32,
    last_present_qpc: i64,
) -> bool {
    (accumulated_frames > 0 && last_present_qpc != 0) || accept_unchanged
}

/// `AcquireNextFrame` wait for constant-FPS capture. Once the GPU-only cached
/// frame exists the wait is bounded by the time left until the frame deadline
/// (whole milliseconds, never oversleeping) and by `fallback`; before the
/// first cached frame the ordinary `fallback` wait applies.
pub fn constant_fps_acquire_timeout(
    cache_ready: bool,
    remaining_to_deadline: Duration,
    fallback: Duration,
) -> Duration {
    if cache_ready {
        let whole_ms = remaining_to_deadline.as_millis() as u64;
        Duration::from_millis(whole_ms).min(fallback)
    } else {
        fallback
    }
}

/// A constant-FPS frame repeat is due once less than one millisecond (the
/// `AcquireNextFrame` resolution) remains until the frame deadline.
pub fn constant_fps_repeat_due(remaining_to_deadline: Duration) -> bool {
    remaining_to_deadline < Duration::from_millis(1)
}

/// Tracks whether a desktop capture session is still waiting for its initial
/// encoded keyframe and rate-limits synthetic DWM composition nudges.
#[derive(Clone, Debug)]
pub struct InitialFrameWaiter {
    started: Instant,
    last_nudge: Option<Instant>,
    emitted: bool,
}

impl InitialFrameWaiter {
    pub fn new(started: Instant) -> Self {
        Self {
            started,
            last_nudge: None,
            emitted: false,
        }
    }

    pub fn accept_unchanged(&self) -> bool {
        !self.emitted
    }

    pub fn mark_emitted(&mut self) {
        self.emitted = true;
    }

    /// Re-arms initial-frame / keyframe recovery waiting (e.g. after a
    /// `SendBacklog` or `RequestKeyframe` reset when no cached GPU snapshot is
    /// available yet) so a static desktop never deadlocks waiting for an IDR.
    pub fn rearm(&mut self, now: Instant) {
        self.started = now;
        self.last_nudge = None;
        self.emitted = false;
    }

    /// Returns `true` when the capture loop should nudge DWM to produce an
    /// initial frame on an idle or DPMS-off desktop.
    pub fn should_nudge(&mut self, now: Instant) -> bool {
        if self.emitted {
            return false;
        }
        if now.saturating_duration_since(self.started) < INITIAL_FRAME_NUDGE_DELAY {
            return false;
        }
        let due = match self.last_nudge {
            None => true,
            Some(previous) => {
                now.saturating_duration_since(previous) >= INITIAL_FRAME_NUDGE_INTERVAL
            }
        };
        if due {
            self.last_nudge = Some(now);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_fps_timeout_is_bounded_by_deadline_only_with_cache() {
        let fallback = Duration::from_millis(100);
        assert_eq!(
            constant_fps_acquire_timeout(false, Duration::from_millis(5), fallback),
            fallback
        );
        assert_eq!(
            constant_fps_acquire_timeout(true, Duration::from_micros(3_900), fallback),
            Duration::from_millis(3)
        );
        assert_eq!(
            constant_fps_acquire_timeout(true, Duration::ZERO, fallback),
            Duration::ZERO
        );
        assert_eq!(
            constant_fps_acquire_timeout(true, Duration::from_secs(1), fallback),
            fallback
        );
    }

    #[test]
    fn constant_fps_repeat_is_due_within_one_millisecond_of_deadline() {
        assert!(constant_fps_repeat_due(Duration::ZERO));
        assert!(constant_fps_repeat_due(Duration::from_micros(999)));
        assert!(!constant_fps_repeat_due(Duration::from_millis(1)));
    }

    #[test]
    fn initial_frame_accepts_unchanged_dxgi_metadata_while_steady_state_skips_it() {
        assert!(should_accept_acquired_frame(false, 1, 100));
        assert!(!should_accept_acquired_frame(false, 0, 100));
        assert!(!should_accept_acquired_frame(false, 1, 0));
        assert!(!should_accept_acquired_frame(false, 0, 0));

        assert!(should_accept_acquired_frame(true, 1, 100));
        assert!(should_accept_acquired_frame(true, 0, 100));
        assert!(should_accept_acquired_frame(true, 1, 0));
        assert!(should_accept_acquired_frame(true, 0, 0));
    }

    #[test]
    fn initial_frame_waiter_stays_quiet_before_delay_nudges_periodically_and_stops_once_emitted() {
        let start = Instant::now();
        let mut waiter = InitialFrameWaiter::new(start);
        assert!(waiter.accept_unchanged());

        // Active desktop: no nudge before INITIAL_FRAME_NUDGE_DELAY.
        assert!(!waiter.should_nudge(start));
        assert!(!waiter.should_nudge(start + Duration::from_millis(149)));

        // Static desktop: first nudge fires at INITIAL_FRAME_NUDGE_DELAY.
        let first = start + INITIAL_FRAME_NUDGE_DELAY;
        assert!(waiter.should_nudge(first));
        assert!(!waiter.should_nudge(first + Duration::from_millis(349)));

        // Second nudge fires after INITIAL_FRAME_NUDGE_INTERVAL.
        let second = first + INITIAL_FRAME_NUDGE_INTERVAL;
        assert!(waiter.should_nudge(second));

        // Once the first keyframe is emitted, steady state never nudges or
        // accepts unchanged pointer-only frames.
        waiter.mark_emitted();
        assert!(!waiter.accept_unchanged());
        assert!(!waiter.should_nudge(second + Duration::from_secs(5)));
    }

    #[test]
    fn rearm_restores_accept_unchanged_and_nudge_schedule() {
        let t0 = Instant::now();
        let mut waiter = InitialFrameWaiter::new(t0);
        waiter.mark_emitted();
        assert!(!waiter.accept_unchanged());
        assert!(!waiter.should_nudge(t0 + Duration::from_secs(1)));

        let t1 = t0 + Duration::from_secs(2);
        waiter.rearm(t1);
        assert!(waiter.accept_unchanged());
        assert!(!waiter.should_nudge(t1 + INITIAL_FRAME_NUDGE_DELAY - Duration::from_millis(1)));
        assert!(waiter.should_nudge(t1 + INITIAL_FRAME_NUDGE_DELAY));
    }
}

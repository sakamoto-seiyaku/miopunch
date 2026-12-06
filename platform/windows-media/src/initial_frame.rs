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
}

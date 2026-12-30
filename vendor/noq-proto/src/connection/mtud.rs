use super::SpaceKind;
use crate::{Instant, MAX_UDP_PAYLOAD, MtuDiscoveryConfig, config::step_down_sub_base_mtu};
use alloc::vec::Vec;
use core::cmp;
use tracing::trace;

/// Implements Datagram Packetization Layer Path Maximum Transmission Unit Discovery
///
/// See [`MtuDiscoveryConfig`] for details
#[derive(Clone, Debug)]
pub(crate) struct MtuDiscovery {
    /// Detected MTU for the path
    current_mtu: u16,
    /// Baseline minimum MTU configured for this path (typically `MIN_INITIAL_SIZE` = 1200B)
    base_min_mtu: u16,
    /// The state of the MTU discovery, if enabled
    state: Option<EnabledMtuDiscovery>,
    /// The state of the black hole detector
    black_hole_detector: BlackHoleDetector,
    /// Optional RFC 8899 `MIN_PLPMTU < BASE_PLPMTU` floor for authenticated 1-RTT paths
    sub_base_floor: Option<u16>,
    /// Proven `< MIN_INITIAL_SIZE` UDP payload cap for this path, set only by explicit
    /// evidence (local OS egress MTU hint, synchronous `EMSGSIZE` at `<= 1200B`, mirrored peer
    /// `< 1200B` validation packet, or a `< 1200B` `PATH_CHALLENGE` confirmed by `PATH_RESPONSE`).
    proven_sub_base_cap: Option<u16>,
    /// Permanent per-path PLPMTU ceiling (e.g. `1160` bytes for `miortc` WebRTC DataChannel
    /// paths). Prevents DPLPMTUD from ever probing upward past this cap across search rounds
    /// and interval refreshes.
    hard_upper_bound: Option<u16>,
    /// Dynamic local egress UDP payload cap (IPv4 + IPv6) from the local interface MTU
    /// resolver. Participates only in `effective_peer_max()` clamping; never enables sub-base
    /// PLPMTU, is never consumed by `.take()`, and supports bidirectional refresh across
    /// network changes.
    local_egress_cap: Option<u16>,
    /// Validation padding / MTU size at which each in-flight on-path `PATH_CHALLENGE` token was
    /// transmitted, so a late response to an earlier `>= 1200B` challenge never confirms a
    /// subsequent `< 1200B` step-down.
    challenge_sent_mtus: Vec<(u64, u16)>,
}

impl MtuDiscovery {
    pub(crate) fn new(
        initial_plpmtu: u16,
        min_mtu: u16,
        peer_max_udp_payload_size: Option<u16>,
        config: MtuDiscoveryConfig,
    ) -> Self {
        debug_assert!(
            initial_plpmtu >= min_mtu,
            "initial_max_udp_payload_size must be at least {min_mtu}"
        );

        let mut mtud = Self::with_state(
            initial_plpmtu,
            min_mtu,
            Some(EnabledMtuDiscovery::new(config)),
        );

        // We might be migrating an existing connection to a new path, in which case the transport
        // parameters have already been transmitted, and we already know the value of
        // `peer_max_udp_payload_size`
        if let Some(peer_max_udp_payload_size) = peer_max_udp_payload_size {
            mtud.on_peer_max_udp_payload_size_received(peer_max_udp_payload_size);
        }

        mtud
    }

    /// MTU discovery will be disabled and the current MTU will be fixed to the provided value
    pub(crate) fn disabled(plpmtu: u16, min_mtu: u16) -> Self {
        Self::with_state(plpmtu, min_mtu, None)
    }

    fn with_state(current_mtu: u16, min_mtu: u16, state: Option<EnabledMtuDiscovery>) -> Self {
        Self {
            current_mtu,
            base_min_mtu: min_mtu,
            state,
            black_hole_detector: BlackHoleDetector::new(min_mtu),
            sub_base_floor: None,
            proven_sub_base_cap: None,
            hard_upper_bound: None,
            local_egress_cap: None,
            challenge_sent_mtus: Vec::new(),
        }
    }

    /// Enables RFC 8899 `MIN_PLPMTU < BASE_PLPMTU` adaptation on this path.
    ///
    /// Does NOT lower `black_hole_detector.min_mtu` below `MIN_INITIAL_SIZE` (1200B) until a
    /// sub-base cap is explicitly proven, so steady-state congestion loss on `>= 1200B` paths
    /// can never collapse `current_mtu` below 1200B.
    pub(crate) fn enable_sub_base_plpmtu(&mut self, floor_mtu: u16) {
        self.sub_base_floor = Some(floor_mtu);
    }

    /// Applies a `< BASE_PLPMTU` initial capacity hint (from local egress MTU or peer
    /// `< 1200B` path validation packet) before the first search round runs.
    pub(crate) fn set_initial_cap(
        &mut self,
        cap: u16,
        floor_mtu: u16,
        cap_initial_upper: bool,
    ) -> bool {
        self.enable_sub_base_plpmtu(floor_mtu);
        let target = cap.max(floor_mtu).min(self.current_mtu);
        if target >= self.current_mtu {
            return false;
        }
        self.current_mtu = target;
        if target < crate::MIN_INITIAL_SIZE {
            self.proven_sub_base_cap = Some(target);
            self.black_hole_detector.min_mtu = target;
        }
        self.black_hole_detector.acked_mtu = target;
        self.black_hole_detector.suspicious_loss_bursts.clear();
        self.black_hole_detector.current_loss_burst = None;
        if let Some(state) = self.state.as_mut() {
            if cap_initial_upper {
                state.initial_upper_bound = Some(target);
            }
            if let Phase::Searching(search) = &mut state.phase {
                search.lower_bound = target;
                search.last_probed_mtu = target;
                search.in_flight_probe = None;
                search.lost_probe_count = 0;
                if cap_initial_upper {
                    search.upper_bound = search.upper_bound.min(target);
                }
            }
        }
        true
    }

    /// Permanently caps this path's PLPMTU ceiling at `cap` (clamped at `floor_mtu`),
    /// applying [`Self::set_initial_cap`] and preventing upward DPLPMTUD probing past `cap`
    /// across all subsequent search rounds, interval refreshes, and peer transport parameter
    /// updates.
    pub(crate) fn set_hard_upper_bound(&mut self, cap: u16, floor_mtu: u16) -> bool {
        let clamped_cap = cap.max(floor_mtu);
        let new_hard_cap = match self.hard_upper_bound {
            Some(existing) => existing.min(clamped_cap),
            None => clamped_cap,
        };
        self.hard_upper_bound = Some(new_hard_cap);
        let changed = self.set_initial_cap(new_hard_cap, floor_mtu, true);
        if let Some(state) = self.state.as_mut() {
            state.hard_upper_bound = Some(new_hard_cap);
            state.peer_max_udp_payload_size = state.peer_max_udp_payload_size.min(new_hard_cap);
            if let Phase::Searching(search) = &mut state.phase {
                search.upper_bound = search
                    .upper_bound
                    .min(new_hard_cap)
                    .max(search.lower_bound);
            }
        }
        changed
    }

    /// Updates the dynamic local egress UDP payload cap for this path (IPv4 and IPv6).
    ///
    /// Participates only in `effective_peer_max()` clamping without enabling sub-base PLPMTU
    /// or being consumed across search rounds, and supports bidirectional refresh when the
    /// underlying interface changes.
    ///
    /// Returns `true` if `current_mtu` was reduced.
    pub(crate) fn set_local_egress_cap(&mut self, cap: Option<u16>) -> bool {
        let min_legal = self
            .proven_sub_base_cap
            .unwrap_or(self.base_min_mtu)
            .min(self.base_min_mtu);
        let sanitized = cap.map(|c| c.max(min_legal));
        if sanitized == self.local_egress_cap {
            return false;
        }
        let prev_effective_max = self
            .state
            .as_ref()
            .map(EnabledMtuDiscovery::effective_peer_max);
        self.local_egress_cap = sanitized;

        let mut mtu_changed = false;
        if let Some(cap) = sanitized
            && cap < self.current_mtu
        {
            self.current_mtu = cap;
            self.black_hole_detector.acked_mtu = self.black_hole_detector.acked_mtu.min(cap);
            self.black_hole_detector.suspicious_loss_bursts.clear();
            self.black_hole_detector.current_loss_burst = None;
            mtu_changed = true;
        }

        if let Some(state) = self.state.as_mut() {
            state.local_egress_cap = sanitized;
            let new_effective_max = state.effective_peer_max();
            match &mut state.phase {
                Phase::Initial => {}
                Phase::Searching(search) => {
                    search.lower_bound = search
                        .lower_bound
                        .min(self.current_mtu)
                        .min(new_effective_max);
                    if prev_effective_max.is_some_and(|prev| new_effective_max > prev) {
                        search.upper_bound = state
                            .config
                            .upper_bound
                            .clamp(search.lower_bound, new_effective_max);
                        search.lost_probe_count = 0;
                    } else {
                        search.upper_bound = search
                            .upper_bound
                            .min(new_effective_max)
                            .max(search.lower_bound);
                        if search.last_probed_mtu > new_effective_max {
                            search.last_probed_mtu = search.lower_bound;
                            search.lost_probe_count = 0;
                        }
                    }
                }
                Phase::Complete(_) => {
                    let target_upper = state.config.upper_bound.min(new_effective_max);
                    if prev_effective_max.is_some_and(|prev| new_effective_max > prev)
                        && target_upper.saturating_sub(self.current_mtu)
                            >= state.config.minimum_change
                    {
                        state.phase = Phase::Initial;
                    }
                }
            }
        }

        mtu_changed
    }

    /// Confirms a proven `< BASE_PLPMTU` capacity for this path (e.g., when a `< 1200B`
    /// `PATH_CHALLENGE` receives a matching `PATH_RESPONSE`, or when mirroring an authenticated
    /// peer `< 1200B` validation packet).
    pub(crate) fn confirm_sub_base_cap(&mut self, cap: u16) {
        if cap >= crate::MIN_INITIAL_SIZE {
            return;
        }
        let floor = self
            .sub_base_floor
            .unwrap_or(crate::config::SUB_BASE_PLPMTU_FLOOR);
        let target = cap.max(floor).min(self.current_mtu);
        if target >= crate::MIN_INITIAL_SIZE {
            return;
        }
        self.proven_sub_base_cap = Some(target);
        self.black_hole_detector.min_mtu = target;
        self.black_hole_detector.acked_mtu = self
            .black_hole_detector
            .acked_mtu
            .min(self.current_mtu)
            .max(target);
        self.black_hole_detector.suspicious_loss_bursts.clear();
        self.black_hole_detector.current_loss_burst = None;
    }

    /// Records the padding / MTU size at which an on-path `PATH_CHALLENGE` `token` was sent.
    pub(crate) fn record_challenge_sent_mtu(&mut self, token: u64, sent_mtu: u16) {
        const MAX_TRACKED_CHALLENGE_MTUS: usize = 32;
        if let Some((_, existing)) = self
            .challenge_sent_mtus
            .iter_mut()
            .find(|(t, _)| *t == token)
        {
            *existing = sent_mtu;
            return;
        }
        if self.challenge_sent_mtus.len() >= MAX_TRACKED_CHALLENGE_MTUS {
            self.challenge_sent_mtus.remove(0);
        }
        self.challenge_sent_mtus.push((token, sent_mtu));
    }

    /// Takes the recorded sent MTU for `token` and clears all pending challenge MTU records.
    pub(crate) fn take_challenge_sent_mtu(&mut self, token: u64) -> Option<u16> {
        let sent_mtu = self
            .challenge_sent_mtus
            .iter()
            .find(|(t, _)| *t == token)
            .map(|&(_, mtu)| mtu);
        self.challenge_sent_mtus.clear();
        sent_mtu
    }

    /// Clears all pending challenge MTU records.
    pub(crate) fn clear_challenge_sent_mtus(&mut self) {
        self.challenge_sent_mtus.clear();
    }

    /// Restores `current_mtu` back to `>= MIN_INITIAL_SIZE` when an on-path `PATH_RESPONSE`
    /// arrives for a `>= MIN_INITIAL_SIZE` `PATH_CHALLENGE`, clearing any unverified sub-base
    /// timeout step-down without overriding an explicitly proven sub-base cap.
    ///
    /// Returns `true` if `current_mtu` was restored upward.
    pub(crate) fn clear_unverified_sub_base_step_down(&mut self) -> bool {
        if self.proven_sub_base_cap.is_some() || self.current_mtu >= crate::MIN_INITIAL_SIZE {
            return false;
        }
        let restored = self.base_min_mtu.max(crate::MIN_INITIAL_SIZE);
        let restored = self
            .hard_upper_bound
            .map_or(restored, |cap| restored.min(cap));
        let restored = self
            .local_egress_cap
            .map_or(restored, |cap| restored.min(cap));
        let target = if let Some(state) = self.state.as_ref() {
            restored.min(state.effective_peer_max())
        } else {
            restored
        };
        if target <= self.current_mtu {
            return false;
        }
        self.current_mtu = target;
        self.black_hole_detector.min_mtu = self.base_min_mtu.min(target);
        self.black_hole_detector.acked_mtu = target;
        self.black_hole_detector.suspicious_loss_bursts.clear();
        self.black_hole_detector.current_loss_burst = None;
        if let Some(state) = self.state.as_mut() {
            state.initial_upper_bound = None;
            state.phase = Phase::Searching(SearchState::new(
                target,
                state.effective_peer_max(),
                &state.config,
            ));
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn proven_sub_base_cap(&self) -> Option<u16> {
        self.proven_sub_base_cap
    }

    /// Handles synchronous local `EMSGSIZE` / `WSAEMSGSIZE` feedback for a single datagram of
    /// `failed_len` bytes on this path.
    ///
    /// Returns `Some(new_mtu)` when `current_mtu` was reduced.
    pub(crate) fn on_msg_too_big(
        &mut self,
        now: Instant,
        failed_len: u16,
        floor_mtu: Option<u16>,
    ) -> Option<u16> {
        if failed_len > self.current_mtu {
            if let Some(state) = self.state.as_mut()
                && let Phase::Searching(search) = &mut state.phase
            {
                let tight_upper = failed_len.saturating_sub(1).max(search.lower_bound);
                search.upper_bound = search.upper_bound.min(tight_upper);
                if search.last_probed_mtu >= failed_len {
                    search.in_flight_probe = None;
                    search.lost_probe_count = 0;
                    search.last_probed_mtu = search.lower_bound;
                }
                // Avoid degenerating into a 1-byte linear walk of `upper_bound` when
                // the midpoint can no longer advance by `minimum_change`.
                if search.upper_bound.saturating_sub(search.lower_bound) / 2
                    < search.minimum_change
                {
                    state.phase = Phase::Complete(now + state.config.interval);
                }
            }
            return None;
        }

        let floor = floor_mtu
            .or(self.sub_base_floor)
            .unwrap_or(self.black_hole_detector.min_mtu);
        if floor_mtu.is_some() {
            self.enable_sub_base_plpmtu(floor);
        }
        // Standard `> MIN_INITIAL_SIZE` datagrams (e.g. 1452B) step down to `MIN_INITIAL_SIZE`
        // (1200B) first so normal `>= 1200B` paths never jump directly below BASE_PLPMTU.
        let base_mtu = crate::MIN_INITIAL_SIZE.max(floor);
        let target = if failed_len > base_mtu && self.current_mtu > base_mtu {
            base_mtu
        } else {
            step_down_sub_base_mtu(failed_len).max(floor)
        };
        if target >= self.current_mtu {
            return None;
        }
        let upper_cap = failed_len.saturating_sub(1).max(target);
        self.apply_sub_base_fallback(now, target, Some(upper_cap), true);
        Some(target)
    }

    /// Lowers `current_mtu` below `BASE_PLPMTU` due to silent path validation loss or peer
    /// `< 1200B` implicit mirroring, while keeping DPLPMTUD searching upward from the new floor.
    ///
    /// Does NOT set `proven_sub_base_cap` or lower `black_hole_detector.min_mtu` until the
    /// sub-base cap is explicitly confirmed via [`Self::confirm_sub_base_cap`].
    pub(crate) fn on_low_mtu_fallback(
        &mut self,
        now: Instant,
        target_mtu: u16,
        floor_mtu: u16,
        upper_cap: Option<u16>,
    ) -> bool {
        self.enable_sub_base_plpmtu(floor_mtu);
        let target = target_mtu.max(floor_mtu).min(self.current_mtu);
        if target >= self.current_mtu {
            return false;
        }
        self.apply_sub_base_fallback(now, target, upper_cap, false);
        true
    }

    fn apply_sub_base_fallback(
        &mut self,
        _now: Instant,
        target: u16,
        upper_cap: Option<u16>,
        proven: bool,
    ) {
        self.current_mtu = target;
        if proven && target < crate::MIN_INITIAL_SIZE {
            self.proven_sub_base_cap = Some(target);
            self.black_hole_detector.min_mtu = target;
        }
        self.black_hole_detector.acked_mtu = target;
        self.black_hole_detector.suspicious_loss_bursts.clear();
        self.black_hole_detector.current_loss_burst = None;
        if let Some(state) = self.state.as_mut() {
            let mut search = SearchState::new(
                target,
                state.effective_peer_max(),
                &state.config,
            );
            if let Some(upper) = upper_cap {
                search.upper_bound = search.upper_bound.min(upper).max(target);
            }
            state.initial_upper_bound = None;
            state.phase = Phase::Searching(search);
        }
    }

    /// Returns the current MTU
    pub(crate) fn current_mtu(&self) -> u16 {
        self.current_mtu
    }

    /// Returns the amount of bytes that should be sent as an MTU probe, if any.
    ///
    /// Returns [`None`] if MTUD discovery is disabled. Otherwise delegates to
    /// [`EnabledMtuDiscovery::poll_transmit`].
    pub(crate) fn poll_transmit(&mut self, now: Instant, next_pn: u64) -> Option<u16> {
        self.state
            .as_mut()
            .and_then(|state| state.poll_transmit(now, self.current_mtu, next_pn))
    }

    /// Notifies the [`MtuDiscovery`] that the peer's `max_udp_payload_size` transport parameter has
    /// been received
    pub(crate) fn on_peer_max_udp_payload_size_received(&mut self, peer_max_udp_payload_size: u16) {
        let hard_clamped_peer_max = self
            .hard_upper_bound
            .map_or(peer_max_udp_payload_size, |cap| {
                peer_max_udp_payload_size.min(cap)
            });
        let effective_peer_max = self
            .local_egress_cap
            .map_or(hard_clamped_peer_max, |cap| hard_clamped_peer_max.min(cap));
        self.current_mtu = self.current_mtu.min(effective_peer_max);

        if let Some(state) = self.state.as_mut() {
            // It is possible for black hole detection to trigger before the connection has been
            // fully established, if the initial MTU is greater the minimum MTU. We should never
            // send probes before the connection has been fully established and we have received
            // the peer's transport parameters though.
            debug_assert!(
                !matches!(state.phase, Phase::Searching(_)),
                "Transport parameters received after MTU probing started"
            );
            state.peer_max_udp_payload_size = hard_clamped_peer_max;
        }
    }

    /// Notifies the [`MtuDiscovery`] that a packet has been ACKed
    ///
    /// Returns true if the packet was an MTU probe
    pub(crate) fn on_acked(&mut self, space: SpaceKind, pn: u64, len: u16) -> bool {
        // MTU probes are only sent in application data space
        if space != SpaceKind::Data {
            return false;
        }

        // Update the state of the MTU search
        if let Some(new_mtu) = self
            .state
            .as_mut()
            .and_then(|state| state.on_probe_acked(pn))
        {
            self.current_mtu = new_mtu;
            if new_mtu >= crate::MIN_INITIAL_SIZE {
                self.proven_sub_base_cap = None;
                self.black_hole_detector.min_mtu = self.base_min_mtu.min(new_mtu);
            }
            trace!(current_mtu = self.current_mtu, "new MTU detected");

            self.black_hole_detector.on_probe_acked(pn, len);
            true
        } else {
            self.black_hole_detector.on_non_probe_acked(pn, len);
            false
        }
    }

    /// Returns the packet number of the in-flight MTU probe, if any
    pub(crate) fn in_flight_mtu_probe(&self) -> Option<u64> {
        match &self.state {
            Some(EnabledMtuDiscovery {
                phase: Phase::Searching(search_state),
                ..
            }) => search_state.in_flight_probe,
            _ => None,
        }
    }

    /// Notifies the [`MtuDiscovery`] that the in-flight MTU probe was lost
    pub(crate) fn on_probe_lost(&mut self) {
        if let Some(state) = &mut self.state {
            state.on_probe_lost();
        }
    }

    /// Notifies the [`MtuDiscovery`] that a non-probe packet was lost
    ///
    /// When done notifying of lost packets, [`MtuDiscovery::black_hole_detected`] must be called,
    /// to ensure the last loss burst is properly processed and to trigger black hole recovery
    /// logic if necessary.
    pub(crate) fn on_non_probe_lost(&mut self, pn: u64, len: u16) {
        self.black_hole_detector.on_non_probe_lost(pn, len);
    }

    /// Returns true if a black hole was detected
    ///
    /// Calling this function will close the previous loss burst. If a black hole is detected, the
    /// current MTU will be reset to the proven sub-base cap (if any) or the baseline `min_mtu`
    /// (`>= MIN_INITIAL_SIZE`), never stepping below `MIN_INITIAL_SIZE` on unverified steady-state
    /// congestion loss.
    pub(crate) fn black_hole_detected(&mut self, now: Instant) -> bool {
        if !self.black_hole_detector.black_hole_detected() {
            return false;
        }

        self.current_mtu = self
            .proven_sub_base_cap
            .unwrap_or(self.base_min_mtu)
            .min(self.current_mtu);
        self.black_hole_detector.acked_mtu = self.current_mtu;

        if let Some(state) = &mut self.state {
            state.on_black_hole_detected(now);
        }

        true
    }
}

/// Additional state for enabled MTU discovery
#[derive(Debug, Clone)]
struct EnabledMtuDiscovery {
    phase: Phase,
    peer_max_udp_payload_size: u16,
    config: MtuDiscoveryConfig,
    /// Optional first-round upper bound hint (e.g. local egress MTU cap). Cleared after the
    /// initial search starts so later `interval` refreshes can detect MTU increases.
    initial_upper_bound: Option<u16>,
    /// Permanent per-path PLPMTU ceiling (e.g. `1160` bytes for `miortc` paths).
    hard_upper_bound: Option<u16>,
    /// Dynamic local egress UDP payload cap (IPv4 + IPv6); never consumed on search start and
    /// supports bidirectional refresh across network changes.
    local_egress_cap: Option<u16>,
}

impl EnabledMtuDiscovery {
    fn new(config: MtuDiscoveryConfig) -> Self {
        Self {
            phase: Phase::Initial,
            peer_max_udp_payload_size: MAX_UDP_PAYLOAD,
            config,
            initial_upper_bound: None,
            hard_upper_bound: None,
            local_egress_cap: None,
        }
    }

    fn effective_peer_max(&self) -> u16 {
        let max = self
            .hard_upper_bound
            .map_or(self.peer_max_udp_payload_size, |cap| {
                self.peer_max_udp_payload_size.min(cap)
            });
        self.local_egress_cap.map_or(max, |cap| max.min(cap))
    }

    /// Returns the amount of bytes that should be sent as an MTU probe, if any.
    ///
    /// A probe only needs to be sent if:
    ///
    /// - There is no current in-flight probe.
    /// - A search for a new MTU is in progress.
    /// - The MTU discovery was completed but the [`MtuDiscoveryConfig::interval`] expired, this
    ///   re-starts a n MTU search.
    fn poll_transmit(&mut self, now: Instant, current_mtu: u16, next_pn: u64) -> Option<u16> {
        if let Phase::Initial = &self.phase {
            // Start the first search
            let mut search = SearchState::new(
                current_mtu,
                self.effective_peer_max(),
                &self.config,
            );
            if let Some(upper_hint) = self.initial_upper_bound.take() {
                search.upper_bound = search.upper_bound.min(upper_hint).max(search.lower_bound);
            }
            self.phase = Phase::Searching(search);
        } else if let Phase::Complete(next_mtud_activation) = &self.phase {
            if now < *next_mtud_activation {
                return None;
            }

            // Start a new search (we have reached the next activation time)
            self.phase = Phase::Searching(SearchState::new(
                current_mtu,
                self.effective_peer_max(),
                &self.config,
            ));
        }

        if let Phase::Searching(state) = &mut self.phase {
            // Nothing to do while there is a probe in flight
            if state.in_flight_probe.is_some() {
                return None;
            }

            // Retransmit lost probes, if any
            if 0 < state.lost_probe_count && state.lost_probe_count < MAX_PROBE_RETRANSMITS {
                state.in_flight_probe = Some(next_pn);
                return Some(state.last_probed_mtu);
            }

            let last_probe_succeeded = state.lost_probe_count == 0;

            // The probe is definitely lost (we reached the MAX_PROBE_RETRANSMITS threshold)
            if !last_probe_succeeded {
                state.lost_probe_count = 0;
                state.in_flight_probe = None;
            }

            if let Some(probe_udp_payload_size) = state.next_mtu_to_probe(last_probe_succeeded) {
                state.in_flight_probe = Some(next_pn);
                state.last_probed_mtu = probe_udp_payload_size;
                return Some(probe_udp_payload_size);
            } else {
                let next_mtud_activation = now + self.config.interval;
                self.phase = Phase::Complete(next_mtud_activation);
                return None;
            }
        }

        None
    }

    /// Called when a packet is acknowledged in [`SpaceId::Data`]
    ///
    /// Returns the new `current_mtu` if the packet number corresponds to the in-flight MTU probe
    ///
    /// [`SpaceId::Data`]: crate::packet::SpaceId
    fn on_probe_acked(&mut self, pn: u64) -> Option<u16> {
        let effective_max = self.effective_peer_max();
        match &mut self.phase {
            Phase::Searching(state) if state.in_flight_probe == Some(pn) => {
                state.in_flight_probe = None;
                state.lost_probe_count = 0;
                Some(state.last_probed_mtu.min(effective_max))
            }
            _ => None,
        }
    }

    /// Called when the in-flight MTU probe was lost
    fn on_probe_lost(&mut self) {
        // We might no longer be searching, e.g. if a black hole was detected
        if let Phase::Searching(state) = &mut self.phase {
            state.in_flight_probe = None;
            state.lost_probe_count += 1;
        }
    }

    /// Called when a black hole is detected
    fn on_black_hole_detected(&mut self, now: Instant) {
        // Stop searching, if applicable, and reset the timer
        let next_mtud_activation = now + self.config.black_hole_cooldown;
        self.phase = Phase::Complete(next_mtud_activation);
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// We haven't started polling yet
    Initial,
    /// We are currently searching for a higher PMTU
    Searching(SearchState),
    /// Searching has completed and will be triggered again at the provided instant
    Complete(Instant),
}

#[derive(Debug, Clone, Copy)]
struct SearchState {
    /// The lower bound for the current binary search
    lower_bound: u16,
    /// The upper bound for the current binary search
    upper_bound: u16,
    /// The minimum change to stop the current binary search
    minimum_change: u16,
    /// The UDP payload size we last sent a probe for
    last_probed_mtu: u16,
    /// Packet number of an in-flight probe (if any)
    in_flight_probe: Option<u64>,
    /// Lost probes at the current probe size
    lost_probe_count: usize,
}

impl SearchState {
    /// Creates a new search state, with the specified lower bound (the upper bound is derived from
    /// the config and the peer's `max_udp_payload_size` transport parameter)
    fn new(
        mut lower_bound: u16,
        peer_max_udp_payload_size: u16,
        config: &MtuDiscoveryConfig,
    ) -> Self {
        lower_bound = lower_bound.min(peer_max_udp_payload_size);
        let upper_bound = config
            .upper_bound
            .clamp(lower_bound, peer_max_udp_payload_size);

        Self {
            in_flight_probe: None,
            lost_probe_count: 0,
            lower_bound,
            upper_bound,
            minimum_change: config.minimum_change,
            // During initialization, we consider the lower bound to have already been
            // successfully probed
            last_probed_mtu: lower_bound,
        }
    }

    /// Determines the next MTU to probe using binary search
    fn next_mtu_to_probe(&mut self, last_probe_succeeded: bool) -> Option<u16> {
        debug_assert_eq!(self.in_flight_probe, None);

        if last_probe_succeeded {
            self.lower_bound = self.last_probed_mtu;
        } else {
            self.upper_bound = self.last_probed_mtu - 1;
        }

        let next_mtu = (self.lower_bound as i32 + self.upper_bound as i32) / 2;

        // Binary search stopping condition
        if ((next_mtu - self.last_probed_mtu as i32).unsigned_abs() as u16) < self.minimum_change {
            // Special case: if the upper bound is far enough, we want to probe it as a last
            // step (otherwise we will never achieve the upper bound)
            if self.upper_bound.saturating_sub(self.last_probed_mtu) >= self.minimum_change {
                return Some(self.upper_bound);
            }

            return None;
        }

        Some(next_mtu as u16)
    }
}

/// Judges whether packet loss might indicate a drop in MTU
///
/// Our MTU black hole detection scheme is a heuristic based on the order in which packets were sent
/// (the packet number order), their sizes, and which are deemed lost.
///
/// First, contiguous groups of lost packets ("loss bursts") are aggregated, because a group of
/// packets all lost together were probably lost for the same reason.
///
/// A loss burst is deemed "suspicious" if it contains no packets that are (a) smaller than the
/// minimum MTU or (b) smaller than a more recent acknowledged packet, because such a burst could be
/// fully explained by a reduction in MTU.
///
/// When the number of suspicious loss bursts exceeds [`BLACK_HOLE_THRESHOLD`], we judge the
/// evidence for an MTU black hole to be sufficient.
#[derive(Clone, Debug)]
struct BlackHoleDetector {
    /// Packet loss bursts currently considered suspicious
    suspicious_loss_bursts: Vec<LossBurst>,
    /// Loss burst currently being aggregated, if any
    current_loss_burst: Option<CurrentLossBurst>,
    /// Packet number of the biggest packet larger than `min_mtu` which we've received
    /// acknowledgment of more recently than any suspicious loss burst, if any
    largest_post_loss_packet: u64,
    /// The maximum of `min_mtu` and the size of `largest_post_loss_packet`, or exactly `min_mtu`
    /// if no larger packets have been received since the most recent loss burst.
    acked_mtu: u16,
    /// The UDP payload size guaranteed to be supported by the network
    min_mtu: u16,
}

impl BlackHoleDetector {
    fn new(min_mtu: u16) -> Self {
        Self {
            suspicious_loss_bursts: Vec::with_capacity(BLACK_HOLE_THRESHOLD + 1),
            current_loss_burst: None,
            largest_post_loss_packet: 0,
            acked_mtu: min_mtu,
            min_mtu,
        }
    }

    fn on_probe_acked(&mut self, pn: u64, len: u16) {
        // MTU probes are always larger than the previous MTU, so no previous loss bursts are
        // suspicious. At most one MTU probe is in flight at a time, so we don't need to worry about
        // reordering between them.
        self.suspicious_loss_bursts.clear();
        self.acked_mtu = len;
        // This might go backwards, but that's okay: a successful ACK means we haven't yet judged a
        // more recently sent packet lost, and we just want to track the largest packet that's been
        // successfully delivered more recently than a loss.
        self.largest_post_loss_packet = pn;
    }

    fn on_non_probe_acked(&mut self, pn: u64, len: u16) {
        if len <= self.min_mtu || len < self.acked_mtu {
            // Either smaller than a packet already proven since the last suspicious loss, or
            // no larger than `min_mtu` (which always traverses an MTU black hole).
            return;
        }
        if len == self.acked_mtu {
            // Advance the watermark when a newer packet at the current `acked_mtu` is delivered,
            // so earlier non-contiguous losses swept in a single time-threshold batch do not
            // appear newer than the last proven delivery at this MTU.
            self.largest_post_loss_packet = self.largest_post_loss_packet.max(pn);
            return;
        }
        self.acked_mtu = len;
        // This might go backwards, but that's okay as described in `on_probe_acked`.
        self.largest_post_loss_packet = pn;
        // Loss bursts packets smaller than this are retroactively deemed non-suspicious.
        self.suspicious_loss_bursts
            .retain(|burst| burst.smallest_packet_size > len);
    }

    fn on_non_probe_lost(&mut self, pn: u64, len: u16) {
        // A loss burst is a group of consecutive packets that are declared lost, so a distance
        // greater than 1 indicates a new burst
        let end_last_burst = self
            .current_loss_burst
            .as_ref()
            .is_some_and(|current| pn - current.latest_non_probe != 1);

        if end_last_burst {
            self.finish_loss_burst();
        }

        self.current_loss_burst = Some(CurrentLossBurst {
            latest_non_probe: pn,
            smallest_packet_size: self
                .current_loss_burst
                .map_or(len, |prev| cmp::min(prev.smallest_packet_size, len)),
        });
    }

    fn black_hole_detected(&mut self) -> bool {
        self.finish_loss_burst();

        if self.suspicious_loss_bursts.len() <= BLACK_HOLE_THRESHOLD {
            return false;
        }

        self.suspicious_loss_bursts.clear();

        true
    }

    /// Marks the end of the current loss burst, checking whether it was suspicious
    fn finish_loss_burst(&mut self) {
        let Some(burst) = self.current_loss_burst.take() else {
            return;
        };
        // If a loss burst contains a packet smaller than the minimum MTU or a more recently
        // transmitted packet, it is not suspicious.
        if burst.smallest_packet_size <= self.min_mtu
            || (burst.latest_non_probe < self.largest_post_loss_packet
                && burst.smallest_packet_size <= self.acked_mtu)
        {
            return;
        }
        // The loss burst is now deemed suspicious.

        // A suspicious loss burst more recent than `largest_post_loss_packet` invalidates it. This
        // makes `acked_mtu` a conservative approximation. Ideally we'd update `safe_mtu` and
        // `largest_post_loss_packet` to describe the largest acknowledged packet sent later than
        // this burst, but that would require tracking the size of an unpredictable number of
        // recently acknowledged packets, and erring on the side of false positives is safe.
        if burst.latest_non_probe > self.largest_post_loss_packet {
            self.acked_mtu = self.min_mtu;
        }

        let burst = LossBurst {
            smallest_packet_size: burst.smallest_packet_size,
        };

        if self.suspicious_loss_bursts.len() <= BLACK_HOLE_THRESHOLD {
            self.suspicious_loss_bursts.push(burst);
            return;
        }

        // To limit memory use, only track the most suspicious loss bursts.
        let smallest = self
            .suspicious_loss_bursts
            .iter_mut()
            .min_by_key(|prev| prev.smallest_packet_size)
            .filter(|prev| prev.smallest_packet_size < burst.smallest_packet_size);
        if let Some(smallest) = smallest {
            *smallest = burst;
        }
    }

    #[cfg(test)]
    fn suspicious_loss_burst_count(&self) -> usize {
        self.suspicious_loss_bursts.len()
    }

    #[cfg(test)]
    fn largest_non_probe_lost(&self) -> Option<u64> {
        self.current_loss_burst.as_ref().map(|x| x.latest_non_probe)
    }
}

#[derive(Copy, Clone, Debug)]
struct LossBurst {
    smallest_packet_size: u16,
}

#[derive(Copy, Clone, Debug)]
struct CurrentLossBurst {
    smallest_packet_size: u16,
    latest_non_probe: u64,
}

// Corresponds to the RFC's `MAX_PROBES` constant (see
// https://www.rfc-editor.org/rfc/rfc8899#section-5.1.2)
const MAX_PROBE_RETRANSMITS: usize = 3;
/// Maximum number of suspicious loss bursts that will not trigger black hole detection
const BLACK_HOLE_THRESHOLD: usize = 3;

#[cfg(test)]
mod tests {
    use std::println;

    use super::*;
    use crate::Duration;
    use crate::MAX_UDP_PAYLOAD;
    use assert_matches::assert_matches;

    fn default_mtud() -> MtuDiscovery {
        let config = MtuDiscoveryConfig::default();
        MtuDiscovery::new(1_200, 1_200, None, config)
    }

    fn completed(mtud: &MtuDiscovery) -> bool {
        matches!(mtud.state.as_ref().unwrap().phase, Phase::Complete(_))
    }

    /// Drives mtud until it reaches `Phase::Completed`
    fn drive_to_completion(
        mtud: &mut MtuDiscovery,
        now: Instant,
        link_payload_size_limit: u16,
    ) -> Vec<u16> {
        let mut probed_sizes = Vec::new();
        for probe_pn in 1..100 {
            let result = mtud.poll_transmit(now, probe_pn);

            if completed(mtud) {
                break;
            }

            // "Send" next probe
            assert!(result.is_some());
            let probe_size = result.unwrap();
            probed_sizes.push(probe_size);

            if probe_size <= link_payload_size_limit {
                mtud.on_acked(SpaceKind::Data, probe_pn, probe_size);
            } else {
                mtud.on_probe_lost();
            }
        }
        probed_sizes
    }

    #[test]
    fn black_hole_detector_ignores_burst_containing_non_suspicious_packet() {
        let mut mtud = default_mtud();
        mtud.on_non_probe_lost(2, 1300);
        mtud.on_non_probe_lost(3, 1300);
        assert_eq!(mtud.black_hole_detector.largest_non_probe_lost(), Some(3));
        assert_eq!(mtud.black_hole_detector.suspicious_loss_burst_count(), 0);

        mtud.on_non_probe_lost(4, 800);
        assert!(!mtud.black_hole_detected(Instant::now()));
        assert_eq!(mtud.black_hole_detector.largest_non_probe_lost(), None);
        assert_eq!(mtud.black_hole_detector.suspicious_loss_burst_count(), 0);
    }

    #[test]
    fn black_hole_detector_counts_burst_containing_only_suspicious_packets() {
        let mut mtud = default_mtud();
        mtud.on_non_probe_lost(2, 1300);
        mtud.on_non_probe_lost(3, 1300);
        assert_eq!(mtud.black_hole_detector.largest_non_probe_lost(), Some(3));
        assert_eq!(mtud.black_hole_detector.suspicious_loss_burst_count(), 0);

        assert!(!mtud.black_hole_detected(Instant::now()));
        assert_eq!(mtud.black_hole_detector.largest_non_probe_lost(), None);
        assert_eq!(mtud.black_hole_detector.suspicious_loss_burst_count(), 1);
    }

    #[test]
    fn black_hole_detector_ignores_empty_burst() {
        let mut mtud = default_mtud();
        assert!(!mtud.black_hole_detected(Instant::now()));
        assert_eq!(mtud.black_hole_detector.suspicious_loss_burst_count(), 0);
    }

    #[test]
    fn mtu_discovery_disabled_does_nothing() {
        let mut mtud = MtuDiscovery::disabled(1_200, 1_200);
        let probe_size = mtud.poll_transmit(Instant::now(), 0);
        assert_eq!(probe_size, None);
    }

    #[test]
    fn mtu_discovery_disabled_lost_four_packet_bursts_triggers_black_hole_detection() {
        let mut mtud = MtuDiscovery::disabled(1_400, 1_250);
        let now = Instant::now();

        for i in 0..4 {
            // The packets are never contiguous, so each one has its own burst
            mtud.on_non_probe_lost(i * 2, 1300);
        }

        assert!(mtud.black_hole_detected(now));
        assert_eq!(mtud.current_mtu, 1250);
        assert_matches!(mtud.state, None);
    }

    #[test]
    fn mtu_discovery_lost_two_packet_bursts_does_not_trigger_black_hole_detection() {
        let mut mtud = default_mtud();
        let now = Instant::now();

        for i in 0..2 {
            mtud.on_non_probe_lost(i, 1300);
            assert!(!mtud.black_hole_detected(now));
        }
    }

    #[test]
    fn mtu_discovery_lost_four_packet_bursts_triggers_black_hole_detection_and_resets_timer() {
        let mut mtud = default_mtud();
        let now = Instant::now();

        for i in 0..4 {
            // The packets are never contiguous, so each one has its own burst
            mtud.on_non_probe_lost(i * 2, 1300);
        }

        assert!(mtud.black_hole_detected(now));
        assert_eq!(mtud.current_mtu, 1200);
        if let Phase::Complete(next_mtud_activation) = mtud.state.unwrap().phase {
            assert_eq!(next_mtud_activation, now + Duration::from_secs(60));
        } else {
            panic!("Unexpected MTUD phase!");
        }
    }

    #[test]
    fn mtu_discovery_after_complete_reactivates_when_interval_elapsed() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(9_000);
        let mut mtud = MtuDiscovery::new(1_200, 1_200, None, config);
        let now = Instant::now();
        drive_to_completion(&mut mtud, now, 1_500);

        // Polling right after completion does not cause new packets to be sent
        assert_eq!(mtud.poll_transmit(now, 42), None);
        assert!(completed(&mtud));
        assert_eq!(mtud.current_mtu, 1_471);

        // Polling after the interval has passed does (taking the current mtu as lower bound)
        assert_eq!(
            mtud.poll_transmit(now + Duration::from_secs(600), 43),
            Some(5235)
        );

        match mtud.state.unwrap().phase {
            Phase::Searching(state) => {
                assert_eq!(state.lower_bound, 1_471);
                assert_eq!(state.upper_bound, 9_000);
            }
            _ => {
                panic!("Unexpected MTUD phase!")
            }
        }
    }

    #[test]
    fn mtu_discovery_lost_three_probes_lowers_probe_size() {
        let mut mtud = default_mtud();

        let mut probe_sizes = (0..4).map(|i| {
            let probe_size = mtud.poll_transmit(Instant::now(), i);
            assert!(probe_size.is_some(), "no probe returned for packet {i}");

            mtud.on_probe_lost();
            probe_size.unwrap()
        });

        // After the first probe is lost, it gets retransmitted twice
        let first_probe_size = probe_sizes.next().unwrap();
        for _ in 0..2 {
            assert_eq!(probe_sizes.next().unwrap(), first_probe_size)
        }

        // After the third probe is lost, we decrement our probe size
        let fourth_probe_size = probe_sizes.next().unwrap();
        assert!(fourth_probe_size < first_probe_size);
        assert_eq!(
            fourth_probe_size,
            first_probe_size - (first_probe_size - 1_200) / 2 - 1
        );
    }

    #[test]
    fn mtu_discovery_with_peer_max_udp_payload_size_clamps_upper_bound() {
        let mut mtud = default_mtud();

        mtud.on_peer_max_udp_payload_size_received(1300);
        let probed_sizes = drive_to_completion(&mut mtud, Instant::now(), 1500);

        assert_eq!(mtud.state.as_ref().unwrap().peer_max_udp_payload_size, 1300);
        assert_eq!(mtud.current_mtu, 1300);
        let expected_probed_sizes = &[1250, 1275, 1300];
        assert_eq!(probed_sizes, expected_probed_sizes);
        assert!(completed(&mtud));
    }

    #[test]
    fn mtu_discovery_with_previous_peer_max_udp_payload_size_clamps_upper_bound() {
        let mut mtud = MtuDiscovery::new(1500, 1_200, Some(1400), MtuDiscoveryConfig::default());

        assert_eq!(mtud.current_mtu, 1400);
        assert_eq!(mtud.state.as_ref().unwrap().peer_max_udp_payload_size, 1400);

        let probed_sizes = drive_to_completion(&mut mtud, Instant::now(), 1500);

        assert_eq!(mtud.current_mtu, 1400);
        assert!(probed_sizes.is_empty());
        assert!(completed(&mtud));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "Transport parameters received after MTU probing started")]
    fn mtu_discovery_with_peer_max_udp_payload_size_during_search_panics() {
        let mut mtud = default_mtud();
        assert!(mtud.poll_transmit(Instant::now(), 0).is_some());
        assert!(matches!(
            mtud.state.as_ref().unwrap().phase,
            Phase::Searching(_)
        ));
        mtud.on_peer_max_udp_payload_size_received(1300);
    }

    #[test]
    fn mtu_discovery_with_1500_limit() {
        let mut mtud = default_mtud();

        let probed_sizes = drive_to_completion(&mut mtud, Instant::now(), 1500);

        let expected_probed_sizes = &[1326, 1389, 1420, 1452];
        assert_eq!(probed_sizes, expected_probed_sizes);
        assert_eq!(mtud.current_mtu, 1452);
        assert!(completed(&mtud));
    }

    #[test]
    fn mtu_discovery_with_1500_limit_and_10000_upper_bound() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(10_000);
        let mut mtud = MtuDiscovery::new(1_200, 1_200, None, config);

        let probed_sizes = drive_to_completion(&mut mtud, Instant::now(), 1500);

        let expected_probed_sizes = &[
            5600, 5600, 5600, 3399, 3399, 3399, 2299, 2299, 2299, 1749, 1749, 1749, 1474, 1611,
            1611, 1611, 1542, 1542, 1542, 1507, 1507, 1507,
        ];
        assert_eq!(probed_sizes, expected_probed_sizes);
        assert_eq!(mtud.current_mtu, 1474);
        assert!(completed(&mtud));
    }

    #[test]
    fn mtu_discovery_no_lost_probes_finds_maximum_udp_payload() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(MAX_UDP_PAYLOAD);
        let mut mtud = MtuDiscovery::new(1200, 1200, None, config);

        drive_to_completion(&mut mtud, Instant::now(), u16::MAX);

        assert_eq!(mtud.current_mtu, 65527);
        assert!(completed(&mtud));
    }

    #[test]
    fn mtu_discovery_lost_half_of_probes_finds_maximum_udp_payload() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(MAX_UDP_PAYLOAD);
        let mut mtud = MtuDiscovery::new(1200, 1200, None, config);

        let now = Instant::now();
        let mut iterations = 0;
        for i in 1..100 {
            iterations += 1;

            let probe_pn = i * 2 - 1;
            let other_pn = i * 2;

            let result = mtud.poll_transmit(Instant::now(), probe_pn);

            if completed(&mtud) {
                break;
            }

            // "Send" next probe
            assert!(result.is_some());
            assert!(mtud.in_flight_mtu_probe().is_some());

            // Nothing else to send while the probe is in-flight
            assert_matches!(mtud.poll_transmit(now, other_pn), None);

            if i % 2 == 0 {
                // ACK probe and ensure it results in an increase of current_mtu
                let previous_max_size = mtud.current_mtu;
                mtud.on_acked(SpaceKind::Data, probe_pn, result.unwrap());
                println!(
                    "ACK packet {}. Previous MTU = {previous_max_size}. New MTU = {}",
                    result.unwrap(),
                    mtud.current_mtu
                );
                // assert!(mtud.current_mtu > previous_max_size);
            } else {
                mtud.on_probe_lost();
            }
        }

        assert_eq!(iterations, 25);
        assert_eq!(mtud.current_mtu, 65527);
        assert!(completed(&mtud));
    }

    #[test]
    fn search_state_lower_bound_higher_than_upper_bound_clamps_upper_bound() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(1400);

        let state = SearchState::new(1500, u16::MAX, &config);
        assert_eq!(state.lower_bound, 1500);
        assert_eq!(state.upper_bound, 1500);
    }

    #[test]
    fn search_state_lower_bound_higher_than_peer_max_udp_payload_size_clamps_lower_bound() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(9000);

        let state = SearchState::new(1500, 1300, &config);
        assert_eq!(state.lower_bound, 1300);
        assert_eq!(state.upper_bound, 1300);
    }

    #[test]
    fn search_state_upper_bound_higher_than_peer_max_udp_payload_size_clamps_upper_bound() {
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(9000);

        let state = SearchState::new(1200, 1450, &config);
        assert_eq!(state.lower_bound, 1200);
        assert_eq!(state.upper_bound, 1450);
    }

    // Loss of packets larger than have been acknowledged should indicate a black hole
    #[test]
    fn simple_black_hole_detection() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 2, 1300);
        for i in 0..BLACK_HOLE_THRESHOLD {
            bhd.on_non_probe_lost(i as u64 * 2, 1400);
        }
        // But not before `BLACK_HOLE_THRESHOLD + 1` bursts
        assert!(!bhd.black_hole_detected());
        bhd.on_non_probe_lost(BLACK_HOLE_THRESHOLD as u64 * 2, 1400);
        assert!(bhd.black_hole_detected());
    }

    // Loss of packets followed in transmission order by confirmation of a larger packet should not
    // indicate a black hole
    #[test]
    fn non_suspicious_bursts() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 2, 1500);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 2, 1400);
        }
        assert!(!bhd.black_hole_detected());
    }

    // Loss of packets smaller than have been acknowledged previously should still indicate a black
    // hole
    #[test]
    fn dynamic_mtu_reduction() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked(0, 1500);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 2, 1400);
        }
        assert!(bhd.black_hole_detected());
    }

    // Bursts containing heterogeneous packets are judged based on the smallest
    #[test]
    fn mixed_non_suspicious_bursts() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 3, 1400);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 3, 1500);
            bhd.on_non_probe_lost(i as u64 * 3 + 1, 1300);
        }
        assert!(!bhd.black_hole_detected());
    }

    // Multi-packet bursts are only counted once
    #[test]
    fn bursts_count_once() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 3, 1400);
        for i in 0..(BLACK_HOLE_THRESHOLD) {
            bhd.on_non_probe_lost(i as u64 * 3, 1500);
            bhd.on_non_probe_lost(i as u64 * 3 + 1, 1500);
        }
        assert!(!bhd.black_hole_detected());
        bhd.on_non_probe_lost(BLACK_HOLE_THRESHOLD as u64 * 3, 1500);
        assert!(bhd.black_hole_detected());
    }

    // Non-suspicious bursts don't interfere with detection of suspicious bursts
    #[test]
    fn interleaved_bursts() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 4, 1400);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 4, 1500);
            bhd.on_non_probe_lost(i as u64 * 4 + 2, 1300);
        }
        assert!(bhd.black_hole_detected());
    }

    // Bursts that are non-suspicious before a delivered packet become suspicious past it
    #[test]
    fn suspicious_after_acked() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 2, 1400);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 2, 1300);
        }
        assert!(
            !bhd.black_hole_detected(),
            "1300 byte losses preceding a 1400 byte delivery are not suspicious"
        );
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost((BLACK_HOLE_THRESHOLD as u64 + 1 + i as u64) * 2, 1300);
        }
        assert!(
            bhd.black_hole_detected(),
            "1300 byte losses following a 1400 byte delivery are suspicious"
        );
    }

    // Loss bursts that precede the delivery of another packet of the largest size seen so far
    // are not suspicious: that delivery proves the path still carries packets of that size, even
    // though it does not raise `acked_mtu`. This is the steady state of a bulk transfer, where
    // every packet is full-size and one ACK typically both confirms new packets and reveals
    // older losses.
    #[test]
    fn equal_size_delivery_clears_preceding_bursts() {
        let mut bhd = BlackHoleDetector::new(1200);
        // A full-size packet was delivered long ago...
        bhd.on_non_probe_acked(0, 1400);
        // ...and a newer full-size packet is delivered now, before loss detection runs
        bhd.on_non_probe_acked((BLACK_HOLE_THRESHOLD + 1) as u64 * 2, 1400);
        // Loss detection then reveals bursts that were transmitted before that delivery
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(i as u64 * 2 + 1, 1400);
        }
        assert!(
            !bhd.black_hole_detected(),
            "full-size losses preceding a full-size delivery are not suspicious"
        );
        // Full-size losses transmitted after the last delivery are still suspicious
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost((BLACK_HOLE_THRESHOLD as u64 + 1 + i as u64) * 2 + 1, 1400);
        }
        assert!(
            bhd.black_hole_detected(),
            "full-size losses following the last full-size delivery are suspicious"
        );
    }

    // Acknowledgment of a packet marks prior loss bursts with the same packet size as
    // non-suspicious
    #[test]
    fn retroactively_non_suspicious() {
        let mut bhd = BlackHoleDetector::new(1200);
        for i in 0..BLACK_HOLE_THRESHOLD {
            bhd.on_non_probe_lost(i as u64 * 2, 1400);
        }
        bhd.on_non_probe_acked(BLACK_HOLE_THRESHOLD as u64 * 2, 1400);
        bhd.on_non_probe_lost(BLACK_HOLE_THRESHOLD as u64 * 2 + 1, 1400);
        assert!(!bhd.black_hole_detected());
    }

    // Ongoing deliveries at the same proven MTU advance `largest_post_loss_packet` so
    // discontiguous earlier losses swept in one batch do not trigger a false black hole,
    // while losses sent strictly after the latest proven delivery still detect a real black hole.
    #[test]
    fn same_mtu_acks_advance_largest_post_loss_packet() {
        let mut bhd = BlackHoleDetector::new(1200);
        bhd.on_non_probe_acked(10, 1452);
        bhd.on_non_probe_acked(100, 1452);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(80 + i as u64 * 2, 1452);
        }
        assert!(
            !bhd.black_hole_detected(),
            "losses preceding the latest 1452-byte delivery must not trigger a false black hole"
        );
        // Min-MTU deliveries after a real black hole starts must not advance the watermark.
        bhd.on_non_probe_acked(200, 1200);
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            bhd.on_non_probe_lost(101 + i as u64 * 2, 1452);
        }
        assert!(
            bhd.black_hole_detected(),
            "losses following the latest 1452-byte delivery must still detect a real black hole"
        );
    }

    #[test]
    fn sub_base_emsgsize_steps_down_and_binary_searches_up_to_1186() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);

        // 1200B fails locally with EMSGSIZE on a 1214-byte IPv4 VPN (max UDP payload 1186B).
        // Finer 5-rung ladder steps 1200 -> 1152 and marks 1152 as the proven sub-base cap.
        assert_eq!(
            mtud.on_msg_too_big(now, 1200, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
            Some(1152)
        );
        assert_eq!(mtud.current_mtu(), 1152);
        assert_eq!(mtud.proven_sub_base_cap, Some(1152));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1152);

        // DPLPMTUD searches upward within [1152, 1199] and converges near 1186B.
        let mut pn = 10;
        while let Some(probe_size) = mtud.poll_transmit(now, pn) {
            if probe_size <= 1186 {
                assert!(mtud.on_acked(SpaceKind::Data, pn, probe_size));
            } else {
                // Synchronous EMSGSIZE tightens upper_bound immediately without 3 PTO retries.
                assert_eq!(
                    mtud.on_msg_too_big(now, probe_size, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
                    None
                );
            }
            pn += 1;
            assert!(pn < 30, "binary search must converge quickly");
        }
        assert!(
            (1165..=1186).contains(&mtud.current_mtu()),
            "expected converged sub-base MTU near 1186, got {}",
            mtud.current_mtu()
        );
    }

    #[test]
    fn sub_base_initial_cap_and_stepped_black_hole_recovery() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1452), MtuDiscoveryConfig::default());
        assert!(mtud.set_initial_cap(1186, crate::config::SUB_BASE_PLPMTU_FLOOR, true));
        assert_eq!(mtud.current_mtu(), 1186);
        assert_eq!(mtud.proven_sub_base_cap, Some(1186));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1186);
        // First round respects local NIC cap (no wasted probes above 1186B).
        assert_eq!(mtud.poll_transmit(now, 1), None);

        // Steady-state loss bursts at the proven cap (1186B) must NOT trigger black hole
        // collapse below the proven cap.
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            mtud.on_non_probe_lost(10 + i as u64 * 2, 1186);
        }
        assert!(!mtud.black_hole_detected(now));
        assert_eq!(mtud.current_mtu(), 1186);

        // If the local tunnel genuinely shrinks mid-session, explicit EMSGSIZE steps down
        // conservatively along the 5-rung ladder (1186 -> 1152, not straight to 548).
        assert_eq!(
            mtud.on_msg_too_big(now, 1186, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
            Some(1152)
        );
        assert_eq!(mtud.current_mtu(), 1152);
        assert_eq!(mtud.proven_sub_base_cap, Some(1152));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1152);
    }

    #[test]
    fn emsgsize_does_not_linear_walk_upper_bound() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);
        assert!(mtud.set_initial_cap(1186, crate::config::SUB_BASE_PLPMTU_FLOOR, false));
        let mut probes = 0u64;
        while let Some(probe_size) = mtud.poll_transmit(now, probes + 1) {
            probes += 1;
            assert!(
                probes <= 5,
                "EMSGSIZE search must stop cleanly without 1-byte walk (probes={probes}, last={probe_size})"
            );
            assert_eq!(
                mtud.on_msg_too_big(now, probe_size, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
                None
            );
        }
        assert_eq!(mtud.current_mtu(), 1186);
    }

    #[test]
    fn standard_path_steps_to_1200_before_sub_base() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1452, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);
        assert_eq!(
            mtud.on_msg_too_big(now, 1452, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
            Some(1200)
        );
        assert_eq!(mtud.current_mtu(), 1200);
        assert_eq!(mtud.proven_sub_base_cap, None);
        assert_eq!(mtud.black_hole_detector.min_mtu, 1200);
        // Only a subsequent failure at <= 1200B steps below BASE_PLPMTU.
        assert_eq!(
            mtud.on_msg_too_big(now, 1200, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
            Some(1152)
        );
        assert_eq!(mtud.current_mtu(), 1152);
        assert_eq!(mtud.proven_sub_base_cap, Some(1152));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1152);
    }

    #[test]
    fn steady_state_loss_bursts_on_standard_path_never_drop_below_1200() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1452, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);
        // Enabling sub-base capability must NOT lower black_hole_detector.min_mtu below 1200B.
        assert_eq!(mtud.proven_sub_base_cap, None);
        assert_eq!(mtud.black_hole_detector.min_mtu, 1200);

        // Heavy non-probe loss bursts at 1452B trigger black hole recovery down to 1200B.
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            mtud.on_non_probe_lost(10 + i as u64 * 2, 1452);
        }
        assert!(mtud.black_hole_detected(now));
        assert_eq!(mtud.current_mtu(), 1200);

        // Repeated non-probe loss bursts at 1200B (e.g. Wi-Fi jitter / congestion) must NEVER
        // drop current_mtu below 1200B.
        for round in 0..3u64 {
            for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
                mtud.on_non_probe_lost(100 + round * 20 + i as u64 * 2, 1200);
            }
            assert!(!mtud.black_hole_detected(now + Duration::from_secs(round + 1)));
            assert_eq!(mtud.current_mtu(), 1200);
        }
    }

    #[test]
    fn sub_base_probed_black_hole_resets_to_proven_cap_and_upward_probe_clears_it() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);

        // Explicit EMSGSIZE at 1200B proves sub-base cap 1152B.
        assert_eq!(
            mtud.on_msg_too_big(now, 1200, Some(crate::config::SUB_BASE_PLPMTU_FLOOR)),
            Some(1152)
        );
        assert_eq!(mtud.proven_sub_base_cap, Some(1152));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1152);

        // Upward probe within [1152, 1199] succeeds at 1175B (< 1200B), keeping proven cap 1152B.
        let probe1 = mtud.poll_transmit(now, 10).unwrap();
        assert_eq!(probe1, 1175);
        assert!(mtud.on_acked(SpaceKind::Data, 10, probe1));
        assert_eq!(mtud.current_mtu(), 1175);
        assert_eq!(mtud.proven_sub_base_cap, Some(1152));
        assert_eq!(mtud.black_hole_detector.min_mtu, 1152);

        // Black hole at 1175B resets back to proven_sub_base_cap (1152B), not lower.
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            mtud.on_non_probe_lost(20 + i as u64 * 2, 1175);
        }
        assert!(mtud.black_hole_detected(now));
        assert_eq!(mtud.current_mtu(), 1152);

        // After black_hole_cooldown (60s), search restarts up to peer_max_udp_payload_size (1452B).
        let after_cooldown = now + Duration::from_secs(60);
        let probe2 = mtud.poll_transmit(after_cooldown, 40).unwrap();
        assert!(probe2 >= 1200, "expected upward probe >= 1200B, got {probe2}");
        assert!(mtud.on_acked(SpaceKind::Data, 40, probe2));
        assert_eq!(mtud.current_mtu(), probe2);
        // Upward probe ACK >= 1200B clears proven_sub_base_cap and restores 1200B floor.
        assert_eq!(mtud.proven_sub_base_cap, None);
        assert_eq!(mtud.black_hole_detector.min_mtu, 1200);

        // A later black hole now resets to 1200B (not 1152B).
        for i in 0..(BLACK_HOLE_THRESHOLD + 1) {
            mtud.on_non_probe_lost(60 + i as u64 * 2, probe2);
        }
        assert!(mtud.black_hole_detected(after_cooldown + Duration::from_secs(1)));
        assert_eq!(mtud.current_mtu(), 1200);
    }

    #[test]
    fn unverified_sub_base_step_down_clears_on_1200b_proof_but_proven_cap_stays() {
        let now = Instant::now();
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1452), MtuDiscoveryConfig::default());
        mtud.enable_sub_base_plpmtu(crate::config::SUB_BASE_PLPMTU_FLOOR);

        // Track an earlier 1200B challenge token, then step down unverified to 1152B and send a
        // 1152B challenge token.
        mtud.record_challenge_sent_mtu(0x1111, 1200);
        assert!(mtud.on_low_mtu_fallback(
            now,
            1152,
            crate::config::SUB_BASE_PLPMTU_FLOOR,
            Some(1199),
        ));
        mtud.record_challenge_sent_mtu(0x2222, 1152);
        assert_eq!(mtud.current_mtu(), 1152);
        assert_eq!(mtud.proven_sub_base_cap(), None);

        // Late response matches 0x1111 -> sent MTU was 1200B (and pending records are cleared).
        assert_eq!(mtud.take_challenge_sent_mtu(0x1111), Some(1200));
        assert_eq!(mtud.take_challenge_sent_mtu(0x2222), None);

        // Clearing the unverified step-down restores 1200B and re-enables upward probing > 1200B.
        assert!(mtud.clear_unverified_sub_base_step_down());
        assert_eq!(mtud.current_mtu(), 1200);
        assert_eq!(mtud.proven_sub_base_cap(), None);
        assert_eq!(mtud.black_hole_detector.min_mtu, 1200);
        let probe = mtud.poll_transmit(now, 1).unwrap();
        assert!(probe > 1200, "expected upward probe > 1200B, got {probe}");

        // Once a sub-base cap IS explicitly proven, `clear_unverified_sub_base_step_down` must not
        // clobber it.
        assert!(mtud.on_low_mtu_fallback(
            now,
            1152,
            crate::config::SUB_BASE_PLPMTU_FLOOR,
            Some(1199),
        ));
        mtud.confirm_sub_base_cap(1152);
        assert!(!mtud.clear_unverified_sub_base_step_down());
        assert_eq!(mtud.current_mtu(), 1152);
        assert_eq!(mtud.proven_sub_base_cap(), Some(1152));
    }

    #[test]
    fn hard_upper_bound_caps_miortc_at_1160_across_initial_peer_params_and_interval_refresh() {
        let now = Instant::now();
        let config = MtuDiscoveryConfig::default();
        let interval = config.interval;
        let mut mtud = MtuDiscovery::new(1200, 1200, None, config);
        assert!(mtud.set_hard_upper_bound(1160, crate::config::SUB_BASE_PLPMTU_FLOOR));
        assert_eq!(mtud.current_mtu(), 1160);

        // Peer advertising 1452B must never lift the hard 1160B cap.
        mtud.on_peer_max_udp_payload_size_received(1452);
        assert_eq!(mtud.current_mtu(), 1160);
        assert_eq!(mtud.poll_transmit(now, 1), None);

        // Interval refresh must also stay capped at 1160B.
        let refreshed = now + interval + Duration::from_secs(1);
        assert_eq!(mtud.poll_transmit(refreshed, 2), None);
        assert_eq!(mtud.current_mtu(), 1160);

        // Stepping down further (e.g. 960B) may probe back up, but never above 1160B.
        assert!(mtud.on_low_mtu_fallback(
            refreshed,
            960,
            crate::config::SUB_BASE_PLPMTU_FLOOR,
            None,
        ));
        let mut pn = 10;
        while let Some(probe) = mtud.poll_transmit(refreshed, pn) {
            assert!(
                probe <= 1160,
                "hard-capped path must never probe above 1160B, got {probe}"
            );
            mtud.on_acked(SpaceKind::Data, pn, probe);
            pn += 1;
        }
        assert!(mtud.current_mtu() <= 1160);
    }

    #[test]
    fn local_egress_cap_clamps_without_sub_base_and_refreshes_bidirectionally() {
        let now = Instant::now();
        let mut config = MtuDiscoveryConfig::default();
        config.upper_bound(1500);
        let interval = config.interval;
        let mut mtud = MtuDiscovery::new(1200, 1200, Some(1500), config);

        // Setting a dynamic local egress cap of 1352B (e.g. IPv6 WLAN MTU 1400) must clamp
        // probes without enabling sub-base PLPMTU.
        assert!(!mtud.set_local_egress_cap(Some(1352)));
        assert_eq!(mtud.sub_base_floor, None);
        let probed_v6 = drive_to_completion(&mut mtud, now, 1500);
        assert!(!probed_v6.is_empty());
        assert!(probed_v6.iter().all(|&p| p <= 1352));
        assert_eq!(mtud.current_mtu(), 1352);
        assert!(completed(&mtud));

        // Unlike `initial_upper_bound`, `local_egress_cap` is NOT consumed by `.take()` across
        // interval refreshes.
        let after_interval = now + interval + Duration::from_secs(1);
        assert_eq!(mtud.poll_transmit(after_interval, 200), None);
        assert_eq!(mtud.current_mtu(), 1352);

        // Switching to a higher-MTU link (e.g. IPv4 PPPoE 1464B) raises the ceiling immediately.
        assert!(!mtud.set_local_egress_cap(Some(1464)));
        let probed_v4 = drive_to_completion(&mut mtud, after_interval, 1500);
        assert!(!probed_v4.is_empty());
        assert!(probed_v4.iter().all(|&p| p > 1352 && p <= 1464));
        assert_eq!(mtud.current_mtu(), 1464);

        // Switching back to a narrower link lowers `current_mtu` immediately and suppresses probes.
        assert!(mtud.set_local_egress_cap(Some(1352)));
        assert_eq!(mtud.current_mtu(), 1352);
        assert_eq!(mtud.poll_transmit(after_interval, 300), None);

        // Clearing `local_egress_cap` (`None` / Unknown) restores upward probing to config upper_bound.
        assert!(!mtud.set_local_egress_cap(None));
        let probed_unclamped = drive_to_completion(&mut mtud, after_interval, 1500);
        assert!(!probed_unclamped.is_empty());
        assert!(probed_unclamped.iter().all(|&p| p <= 1500));
        assert_eq!(mtud.current_mtu(), 1500);

        // A sub-1200 local cap when sub-base is not enabled clamps at `base_min_mtu` (1200B)
        // and never triggers `enable_sub_base_plpmtu`.
        assert!(mtud.set_local_egress_cap(Some(1100)));
        assert_eq!(mtud.sub_base_floor, None);
        assert_eq!(mtud.current_mtu(), 1200);
        assert_eq!(mtud.poll_transmit(after_interval, 400), None);
    }
}

//! Parsec-style dynamic congestion bitrate and frame-rate controller for
//! desktop streaming.
//!
//! Pure, deterministic state machine with zero OS dependencies:
//! - Intersects the policy budget (2 Mbps to the negotiated ceiling) with encoder limits.
//! - Fast step-down on media backlog/reset, RTT inflation, or packet loss.
//! - Drops effective FPS (`Custom -> 120 -> 60 -> 30`) only after bitrate hits the feasible floor.
//! - Smooth, conservative step-up recovery only after sustained healthy steady state.
//! - Enforces hysteresis (`>= 20%` delta) and cooldown (`>= 1.8 s`) for encoder
//!   reopen (AMD AMF), plus conservative rate-limiting for in-place bitrate updates
//!   (NVENC / QSV), preventing oscillation or bitrate flapping.

use std::time::{Duration, Instant};

use crate::{
    desktop_stream_wire::{Codec, StreamSettings, TargetFps},
    path_selection::MemberPathKind,
};

/// A single telemetry interval with at least this many lost packets is a real
/// burst and steps the bitrate down immediately.
pub const LOSS_BURST_PACKETS: u64 = 4;
/// Consecutive lossy / RTT-inflated telemetry intervals treated as sustained.
pub const SUSTAINED_INTERVALS: u32 = 2;

pub const MIN_BITRATE_KBPS: u32 = 2_000;
pub const MAX_BITRATE_KBPS: u32 = 200_000;

/// Minimum tight VBV buffer size in bits (256 kbits = 32 KiB).
pub const MIN_VBV_BUFFER_BITS: u32 = 256_000;
/// Maximum tight VBV buffer size in bits (32 Mbits = 4 MiB).
pub const MAX_VBV_BUFFER_BITS: u32 = 32 * 1024 * 1024;

/// Minimum relative bitrate change required before triggering an AMD AMF
/// same-device encoder reopen (`>= 20%`).
pub const REOPEN_HYSTERESIS_RATIO: f64 = 0.20;
/// Cooldown between congestion-driven encoder reopens (`1.8 s`, within the
/// `1.5–2.0 s` target window).
pub const REOPEN_COOLDOWN: Duration = Duration::from_millis(1_800);

/// Minimum relative bitrate change for in-place NVENC / QSV updates (`>= 10%`).
pub const IN_PLACE_HYSTERESIS_RATIO: f64 = 0.10;
/// Cooldown between in-place bitrate updates (`1000 ms`) so FFmpeg NVENC
/// internal `forceIDR=1` reconfigures never spam IDR bursts under congestion.
pub const IN_PLACE_COOLDOWN: Duration = Duration::from_millis(1_000);

/// Minimum spacing between consecutive congestion step-downs so a single burst
/// of signals does not collapse bitrate multiple steps in a few milliseconds.
pub const STEP_DOWN_DEBOUNCE: Duration = Duration::from_millis(500);

/// Sustained healthy duration required before stepping bitrate or FPS back up.
pub const RECOVERY_STEADY_DURATION: Duration = Duration::from_secs(3);

/// Fast multiplicative step-down factor on congestion.
pub const STEP_DOWN_FACTOR: f64 = 0.70;
/// Conservative multiplicative step-up factor during recovery.
pub const STEP_UP_FACTOR: f64 = 1.15;
/// Minimum additive step-up (kbps) during recovery so low bitrates progress cleanly.
pub const STEP_UP_MIN_KBPS: u32 = 500;

/// Compute the tight ~2-frame VBV buffer size in bits matching `miocube-windows-media`.
pub fn tight_vbv_buffer_bits(bitrate_kbps: u32, fps: u32) -> u32 {
    let fps = u64::from(fps.max(1));
    let bitrate_bps = u64::from(bitrate_kbps).saturating_mul(1000);
    let two_frames = bitrate_bps.saturating_mul(2) / fps;
    two_frames.clamp(
        u64::from(MIN_VBV_BUFFER_BITS),
        u64::from(MAX_VBV_BUFFER_BITS),
    ) as u32
}

/// Compute the bitrate ceiling (kbps) from stream settings and encoded
/// dimensions. Direct and relay paths use the same ceiling.
pub fn effective_ceiling_kbps(
    settings: StreamSettings,
    width: u32,
    height: u32,
    _route: Option<MemberPathKind>,
) -> u32 {
    if let Some(explicit) = settings.max_bitrate.cap_kbps() {
        return explicit.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let is_h264 = settings.codec == Codec::H264;
    let base: u32 = if pixels >= 3840 * 2160 {
        if is_h264 { 38_000 } else { 30_000 }
    } else if pixels >= 2560 * 1440 {
        if is_h264 { 26_000 } else { 20_000 }
    } else if pixels >= 1920 * 1080 {
        if is_h264 { 20_000 } else { 15_000 }
    } else if is_h264 {
        12_000
    } else {
        10_000
    };
    let fps_scaled = match settings.target_fps {
        TargetFps::Fps30 => (u64::from(base) * 3 / 4) as u32,
        TargetFps::Fps60 => base,
        TargetFps::Fps120 => (u64::from(base) * 5 / 4) as u32,
        TargetFps::Custom(_) => {
            // Smoothly scale Auto ceiling from 1.25x at 120 FPS up to 1.50x at 240 FPS.
            let fps = u64::from(settings.target_fps.as_u16());
            let scaled = u64::from(base).saturating_mul(480 + fps) / 480;
            u32::try_from(scaled).unwrap_or(MAX_BITRATE_KBPS)
        }
    };
    fps_scaled.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransportSample {
    pub rtt_ms: Option<u64>,
    pub packet_loss_delta: u64,
    pub route: Option<MemberPathKind>,
    /// Selected QUIC `PathId` (as `u32`). When the path changes, baseline RTT
    /// and consecutive loss/RTT streaks are reset so switching from a 5 ms LAN
    /// path to an 80 ms overlay/relay path is not misclassified as congestion.
    pub path_id: Option<u32>,
}

/// Latest service observation. Both totals are scoped to one selected path.
/// The sender clock is used for ordering, never as a local Instant.
#[derive(Clone, Copy, Debug)]
pub struct StreamObservation {
    pub path_generation: u64,
    pub sample_ms: u64,
    pub packet_loss_total: u64,
    pub delivered_total: u64,
    pub route: Option<MemberPathKind>,
    pub path_id: Option<u32>,
    pub rtt_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RateAction {
    None,
    UpdateBitrateInPlace {
        bitrate_kbps: u32,
        vbv_buffer_bits: u32,
    },
    ReopenEncoder {
        bitrate_kbps: u32,
        vbv_buffer_bits: u32,
        fps: TargetFps,
    },
}

#[derive(Clone, Debug)]
pub struct CongestionRateController {
    settings: StreamSettings,
    route: Option<MemberPathKind>,
    path_id: Option<u32>,
    ceiling_kbps: u32,
    floor_kbps: u32,
    fps_limit: TargetFps,
    target_bitrate_kbps: u32,
    effective_fps: TargetFps,
    applied_bitrate_kbps: u32,
    applied_fps: TargetFps,
    baseline_rtt_ms: Option<u64>,
    plateau: Option<RttPlateau>,
    last_observation: Option<Instant>,
    remote: Option<StreamObservation>,
    sustained_kbps: u32,
    last_step_down_at: Option<Instant>,
    healthy_since: Option<Instant>,
    last_applied_at: Option<Instant>,
    force_immediate_apply: bool,
    live_bitrate: bool,
    /// Consecutive telemetry intervals that reported any packet loss.
    loss_streak: u32,
    /// Consecutive telemetry intervals with RTT above the inflation threshold.
    rtt_streak: u32,
}

#[derive(Clone, Debug)]
struct RttPlateau {
    rtt: u64,
    since: Instant,
    samples: u32,
    probing: bool,
}

impl CongestionRateController {
    pub fn new(
        settings: StreamSettings,
        width: u32,
        height: u32,
        route: Option<MemberPathKind>,
        now: Instant,
    ) -> Self {
        let ceiling_kbps = effective_ceiling_kbps(settings, width, height, route);
        let fps_limit = settings.target_fps.normalized();
        Self {
            settings,
            route,
            path_id: None,
            ceiling_kbps,
            floor_kbps: MIN_BITRATE_KBPS,
            fps_limit,
            target_bitrate_kbps: ceiling_kbps,
            effective_fps: fps_limit,
            applied_bitrate_kbps: ceiling_kbps,
            applied_fps: fps_limit,
            baseline_rtt_ms: None,
            plateau: None,
            last_observation: None,
            remote: None,
            sustained_kbps: 0,
            last_step_down_at: None,
            healthy_since: Some(now),
            last_applied_at: Some(now),
            force_immediate_apply: false,
            live_bitrate: false,
            loss_streak: 0,
            rtt_streak: 0,
        }
    }

    pub fn ceiling_kbps(&self) -> u32 {
        self.ceiling_kbps
    }

    pub fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps
    }

    pub fn effective_fps(&self) -> TargetFps {
        self.effective_fps
    }

    pub fn applied_bitrate_kbps(&self) -> u32 {
        self.applied_bitrate_kbps
    }

    pub fn applied_fps(&self) -> TargetFps {
        self.applied_fps
    }

    pub fn settings(&self) -> StreamSettings {
        self.settings
    }

    /// Apply a user-initiated `StreamSettings` or encode-dimension update.
    /// Resets target FPS and bitrate ceiling immediately (bypassing congestion
    /// cooldown/hysteresis on the next `poll_action`).
    pub fn on_settings_changed(
        &mut self,
        now: Instant,
        settings: StreamSettings,
        width: u32,
        height: u32,
        route: Option<MemberPathKind>,
    ) {
        let old_ceiling = self.ceiling_kbps;
        let max_bitrate_changed = self.settings.max_bitrate != settings.max_bitrate;
        self.settings = settings;
        self.route = route;
        self.ceiling_kbps = effective_ceiling_kbps(settings, width, height, route);
        self.floor_kbps = MIN_BITRATE_KBPS;
        let fps_limit = settings.target_fps.normalized();
        self.fps_limit = fps_limit;
        self.effective_fps = fps_limit;
        if max_bitrate_changed || self.ceiling_kbps != old_ceiling {
            self.target_bitrate_kbps = self.ceiling_kbps;
        } else {
            self.target_bitrate_kbps = self
                .target_bitrate_kbps
                .clamp(MIN_BITRATE_KBPS, self.ceiling_kbps);
        }
        self.healthy_since = Some(now);
        // Only arm immediate apply when the new settings actually change the
        // target bitrate or FPS relative to what is already applied; otherwise
        // clear the flag so a no-op settings update cannot bypass cooldown on
        // a later congestion step.
        self.force_immediate_apply = self.target_bitrate_kbps != self.applied_bitrate_kbps
            || self.effective_fps != self.applied_fps;
    }

    /// Plan a hardware candidate without committing a failed encoder attempt.
    /// The configured FPS prices Auto; only the achievable cadence limits recovery.
    pub fn for_encoder(
        mut self,
        settings: StreamSettings,
        size: (u32, u32),
        max_fps: TargetFps,
        kbps: std::ops::RangeInclusive<u32>,
    ) -> Option<Self> {
        let ceiling = effective_ceiling_kbps(settings, size.0, size.1, self.route).min(*kbps.end());
        let floor = MIN_BITRATE_KBPS.max(*kbps.start());
        if ceiling < floor {
            return None;
        }
        let fps_limit = settings.target_fps.normalized().min(max_fps.normalized());
        self.effective_fps = if settings.target_fps != self.settings.target_fps
            || self.effective_fps == self.fps_limit
        {
            fps_limit
        } else {
            self.effective_fps.min(fps_limit)
        };
        self.target_bitrate_kbps = if settings.max_bitrate != self.settings.max_bitrate
            || self.target_bitrate_kbps == self.ceiling_kbps
        {
            ceiling
        } else {
            self.target_bitrate_kbps.clamp(floor, ceiling)
        };
        self.settings = settings;
        self.floor_kbps = floor;
        self.ceiling_kbps = ceiling;
        self.fps_limit = fps_limit;
        Some(self)
    }

    /// Record a send-backlog drop or media-stream backlog reset signal.
    pub fn on_backlog_reset(&mut self, now: Instant) {
        self.plateau = None;
        self.trigger_congestion(now);
    }

    /// Feed periodic transport telemetry (RTT, packet loss delta, route, path id).
    pub fn on_transport_sample(&mut self, now: Instant, sample: TransportSample) {
        self.observe_delivery(now, sample, false);
    }

    pub(crate) fn observe_remote(&mut self, now: Instant, next: StreamObservation) {
        if let Some(prev) = self.remote
            && (next.path_generation < prev.path_generation || next.sample_ms <= prev.sample_ms)
        {
            return;
        }
        let previous = self.remote.replace(next).filter(|prev| {
            prev.path_generation == next.path_generation
                && prev.route == next.route
                && prev.path_id == next.path_id
        });
        if previous.is_none() {
            self.baseline_rtt_ms = None;
            self.loss_streak = 0;
            self.rtt_streak = 0;
            self.healthy_since = None;
            self.plateau = None;
            self.sustained_kbps = 0;
        }
        let sample = TransportSample {
            route: next.route,
            path_id: next.path_id,
            rtt_ms: next.rtt_ms,
            packet_loss_delta: next
                .packet_loss_total
                .saturating_sub(previous.map_or(0, |p| p.packet_loss_total)),
        };
        self.observe_delivery(
            now,
            sample,
            previous.is_some_and(|p| next.delivered_total > p.delivered_total),
        );
    }

    #[cfg(windows)]
    pub(super) fn set_live_bitrate(&mut self, supported: bool) {
        self.live_bitrate = supported;
    }

    pub(crate) fn observe_delivery(
        &mut self,
        now: Instant,
        sample: TransportSample,
        drained: bool,
    ) {
        if self
            .last_observation
            .replace(now)
            .is_some_and(|last| now.saturating_duration_since(last) > RECOVERY_STEADY_DURATION)
        {
            self.healthy_since = None;
            self.plateau = None;
            self.loss_streak = 0;
            self.rtt_streak = 0;
        }
        let path_switched = match (self.path_id, sample.path_id) {
            (Some(prev), Some(next)) => prev != next,
            _ => false,
        };
        let route_switched = sample.route.is_some() && sample.route != self.route;
        if sample.path_id.is_some() {
            self.path_id = sample.path_id;
        }
        if route_switched {
            self.route = sample.route;
        }
        if path_switched || route_switched {
            // Re-anchor RTT baseline and streaks on path/route change so a
            // legitimate 5 ms LAN -> 80 ms Overlay/Relay switch never traps
            // bitrate/FPS at the 2 Mbps / 30 FPS congestion floor.
            self.baseline_rtt_ms = sample.rtt_ms;
            self.plateau = None;
            self.sustained_kbps = 0;
            self.healthy_since = None;
            self.loss_streak = 0;
            self.rtt_streak = 0;
        }

        // Isolated Wi-Fi reordering/loss (1-2 packets in one interval) must
        // not step the bitrate down: require a real burst or consecutive
        // lossy intervals.
        if sample.packet_loss_delta > 0 {
            self.loss_streak = self.loss_streak.saturating_add(1);
        } else {
            self.loss_streak = 0;
        }
        let mut congested = sample.packet_loss_delta >= LOSS_BURST_PACKETS
            || self.loss_streak >= SUSTAINED_INTERVALS;
        if !drained || sample.packet_loss_delta != 0 || sample.rtt_ms.is_none() {
            self.plateau = None;
        }
        if let Some(rtt_ms) = sample.rtt_ms {
            match self.baseline_rtt_ms {
                None => {
                    self.baseline_rtt_ms = Some(rtt_ms);
                }
                Some(baseline) => {
                    let threshold = baseline.saturating_mul(2).max(baseline.saturating_add(40));
                    let severe = baseline.saturating_mul(3).max(baseline.saturating_add(80));
                    if rtt_ms <= threshold {
                        self.plateau = None;
                    }
                    if rtt_ms > threshold {
                        // Require sustained ACK movement at a reduced applied
                        // rate, then verify a small upward probe before rebasing.
                        if drained
                            && sample.packet_loss_delta == 0
                            && rtt_ms <= 500
                            && (self.plateau.is_some()
                                || self.applied_bitrate_kbps < self.ceiling_kbps)
                            && self.stable_after_cut(now, rtt_ms)
                        {
                            return;
                        }
                        self.rtt_streak = self.rtt_streak.saturating_add(1);
                        if rtt_ms > severe || self.rtt_streak >= SUSTAINED_INTERVALS {
                            congested = true;
                        }
                    } else if rtt_ms < baseline {
                        self.rtt_streak = 0;
                        self.baseline_rtt_ms = Some(rtt_ms);
                    } else {
                        self.rtt_streak = 0;
                        // Gentle upward drift for baseline so legitimate route changes settle.
                        let nudged = (baseline.saturating_mul(15).saturating_add(rtt_ms)) / 16;
                        self.baseline_rtt_ms = Some(nudged);
                    }
                }
            }
        }

        if congested {
            self.trigger_congestion(now);
            return;
        }

        if sample.packet_loss_delta > 0 || self.rtt_streak > 0 {
            self.healthy_since = None;
            return;
        }
        if sample.rtt_ms.is_none() && !drained {
            self.healthy_since = None;
            return;
        }
        // Healthy sample: track sustained steady state before stepping up.
        let healthy_since = *self.healthy_since.get_or_insert(now);
        let verified = drained && self.target_bitrate_kbps < self.sustained_kbps;
        let interval = if verified {
            Duration::from_secs(1)
        } else {
            RECOVERY_STEADY_DURATION
        };
        if now.saturating_duration_since(healthy_since) >= interval {
            if drained {
                self.sustained_kbps = self.sustained_kbps.max(self.applied_bitrate_kbps);
            }
            self.step_up_recovery(now);
        }
    }

    /// Decide whether the encoder should update bitrate in-place, reopen, or stay
    /// unchanged given backend capability, hysteresis, and cooldown rules.
    pub fn poll_action(&self, now: Instant, supports_inplace_bitrate: bool) -> RateAction {
        let action = self.planned_action(supports_inplace_bitrate);
        let cooldown = match action {
            RateAction::None => return action,
            RateAction::UpdateBitrateInPlace { .. } => IN_PLACE_COOLDOWN,
            RateAction::ReopenEncoder { .. } => REOPEN_COOLDOWN,
        };
        if !self.force_immediate_apply
            && self
                .last_applied_at
                .is_some_and(|at| now.saturating_duration_since(at) < cooldown)
        {
            return RateAction::None;
        }
        action
    }

    fn planned_action(&self, supports_inplace_bitrate: bool) -> RateAction {
        let target_kbps = self
            .target_bitrate_kbps
            .clamp(self.floor_kbps, self.ceiling_kbps);
        let target_fps = self.effective_fps;
        let vbv_buffer_bits = tight_vbv_buffer_bits(target_kbps, target_fps.as_u32());

        let fps_changed = target_fps != self.applied_fps;
        let bitrate_changed = target_kbps != self.applied_bitrate_kbps;
        if !fps_changed && !bitrate_changed {
            return RateAction::None;
        }

        let in_place = supports_inplace_bitrate && !fps_changed;
        let threshold = if in_place {
            IN_PLACE_HYSTERESIS_RATIO
        } else {
            REOPEN_HYSTERESIS_RATIO
        };
        let boundary = target_kbps == self.floor_kbps || target_kbps == self.ceiling_kbps;
        if !self.force_immediate_apply
            && !fps_changed
            && !boundary
            && relative_delta(self.applied_bitrate_kbps, target_kbps) < threshold
        {
            return RateAction::None;
        }
        if in_place {
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: target_kbps,
                vbv_buffer_bits,
            }
        } else {
            RateAction::ReopenEncoder {
                bitrate_kbps: target_kbps,
                vbv_buffer_bits,
                fps: target_fps,
            }
        }
    }

    /// Record that the encoder has actually applied `(bitrate_kbps, fps)`.
    pub fn mark_applied(&mut self, now: Instant, bitrate_kbps: u32, fps: TargetFps) {
        self.applied_bitrate_kbps = bitrate_kbps;
        self.applied_fps = fps;
        self.last_applied_at = Some(now);
        self.force_immediate_apply = false;
    }

    fn stable_after_cut(&mut self, now: Instant, rtt: u64) -> bool {
        if self
            .plateau
            .as_ref()
            .is_some_and(|p| p.rtt.abs_diff(rtt) > 3)
        {
            self.plateau = None;
            return false;
        }
        // A target inside the encoder's dead band never becomes an action,
        // even after cooldown. Sample the rate that is actually on the wire.
        let pending = self.planned_action(self.live_bitrate) != RateAction::None;
        let plateau = self.plateau.get_or_insert(RttPlateau {
            rtt,
            since: now,
            samples: 0,
            probing: false,
        });
        self.healthy_since = None;
        if pending {
            plateau.since = now;
            plateau.samples = 0;
            return true;
        }
        plateau.samples += 1;
        if plateau.samples >= 6
            && now.saturating_duration_since(plateau.since) >= Duration::from_secs(2)
        {
            if plateau.probing {
                self.baseline_rtt_ms = Some(plateau.rtt);
                self.rtt_streak = 0;
                self.plateau = None;
                self.healthy_since = Some(now);
            } else {
                // Reach the reopen threshold even on encoders without live RC.
                self.target_bitrate_kbps =
                    (self.applied_bitrate_kbps * 5 / 4).min(self.ceiling_kbps);
                plateau.probing = true;
                plateau.since = now;
                plateau.samples = 0;
            }
        }
        true
    }

    fn trigger_congestion(&mut self, now: Instant) {
        self.healthy_since = None;
        if self
            .last_step_down_at
            .is_some_and(|at| now.saturating_duration_since(at) < STEP_DOWN_DEBOUNCE)
        {
            return;
        }
        self.last_step_down_at = Some(now);

        if self.target_bitrate_kbps > self.floor_kbps {
            let reduced = ((f64::from(self.target_bitrate_kbps)) * STEP_DOWN_FACTOR).round() as u32;
            self.target_bitrate_kbps = reduced.clamp(self.floor_kbps, self.ceiling_kbps);
        } else if let Some(lower_fps) = self.effective_fps.step_down() {
            // Only drop FPS once bitrate has already reached the feasible bitrate floor.
            self.effective_fps = lower_fps;
        }
    }

    fn step_up_recovery(&mut self, now: Instant) {
        if let Some(higher_fps) = self.effective_fps.step_up_toward(self.fps_limit) {
            self.effective_fps = higher_fps;
            self.healthy_since = Some(now);
            return;
        }
        if self.target_bitrate_kbps < self.ceiling_kbps {
            let scaled = ((f64::from(self.target_bitrate_kbps)) * STEP_UP_FACTOR).ceil() as u32;
            let stepped = scaled.max(self.target_bitrate_kbps.saturating_add(STEP_UP_MIN_KBPS));
            self.target_bitrate_kbps = stepped.min(self.ceiling_kbps);
            self.healthy_since = Some(now);
        }
    }
}

fn relative_delta(from: u32, to: u32) -> f64 {
    if from == 0 {
        return 1.0;
    }
    let diff = from.abs_diff(to);
    f64::from(diff) / f64::from(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream_wire::{EncodeResolutionCap, MaxBitrate};

    #[test]
    fn remote_samples_coalesce_without_replaying_loss_or_crossing_paths() {
        let now = Instant::now();
        let settings = StreamSettings::with_codec(Codec::H264);
        let mut rate = CongestionRateController::new(settings, 1920, 1080, None, now);
        let ceiling = rate.target_bitrate_kbps();
        let mut sample = StreamObservation {
            path_generation: 1,
            sample_ms: 250,
            packet_loss_total: 1,
            delivered_total: 1,
            route: Some(MemberPathKind::Direct),
            path_id: Some(7),
            rtt_ms: Some(10),
        };
        rate.observe_remote(now, sample);
        rate.observe_remote(now + Duration::from_millis(300), sample);
        assert_eq!(rate.last_observation, Some(now));
        assert_eq!(rate.target_bitrate_kbps(), ceiling);
        sample.sample_ms = 1000;
        sample.packet_loss_total += LOSS_BURST_PACKETS;
        rate.observe_remote(now + Duration::from_millis(750), sample);
        let reduced = rate.target_bitrate_kbps();
        assert!(reduced < ceiling);
        sample.sample_ms = 1750;
        sample.path_generation += 1;
        sample.packet_loss_total = 0;
        sample.rtt_ms = Some(120);
        rate.observe_remote(now + Duration::from_millis(1500), sample);
        assert_eq!(rate.baseline_rtt_ms, Some(120));
        assert_eq!(rate.target_bitrate_kbps(), reduced);
    }

    #[test]
    fn auto_ceiling_scales_by_resolution_codec_and_fps_regardless_of_route() {
        let mut s = StreamSettings {
            codec: Codec::Av1,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Auto,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        assert_eq!(
            effective_ceiling_kbps(s, 3840, 2160, Some(MemberPathKind::Direct)),
            30_000
        );
        assert_eq!(
            effective_ceiling_kbps(s, 2560, 1440, Some(MemberPathKind::Direct)),
            20_000
        );
        assert_eq!(
            effective_ceiling_kbps(s, 1920, 1080, Some(MemberPathKind::Direct)),
            15_000
        );
        assert_eq!(
            effective_ceiling_kbps(s, 1280, 720, Some(MemberPathKind::Direct)),
            10_000
        );
        assert_eq!(
            effective_ceiling_kbps(s, 3840, 2160, Some(MemberPathKind::Relay)),
            30_000
        );
        // H.264 4K @ 120 FPS stays capped at 50 Mbps.
        s.codec = Codec::H264;
        s.target_fps = TargetFps::Fps120;
        let h264_4k_120 = effective_ceiling_kbps(s, 3840, 2160, Some(MemberPathKind::Direct));
        assert!(h264_4k_120 <= MAX_BITRATE_KBPS);
        assert_eq!(h264_4k_120, 47_500);
        // Explicit preset is honored regardless of relay.
        s.max_bitrate = MaxBitrate::Mbps10;
        assert_eq!(
            effective_ceiling_kbps(s, 3840, 2160, Some(MemberPathKind::Relay)),
            10_000
        );
    }

    #[test]
    fn congestion_steps_down_bitrate_first_and_only_drops_fps_at_2mbps_floor() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Av1,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);
        assert_eq!(rc.target_bitrate_kbps(), 10_000);
        assert_eq!(rc.effective_fps(), TargetFps::Fps120);

        // Step down repeatedly on backlog resets spaced beyond debounce.
        let mut t = t0;
        while rc.target_bitrate_kbps() > MIN_BITRATE_KBPS {
            t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
            rc.on_backlog_reset(t);
            // FPS must NEVER drop while bitrate is still above the 2 Mbps floor.
            assert_eq!(rc.effective_fps(), TargetFps::Fps120);
            assert!(rc.target_bitrate_kbps() >= MIN_BITRATE_KBPS);
        }
        assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);
        assert_eq!(rc.effective_fps(), TargetFps::Fps120);

        // Next congestion event at 2 Mbps floor drops 120 -> 60 FPS.
        t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
        rc.on_backlog_reset(t);
        assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);
        assert_eq!(rc.effective_fps(), TargetFps::Fps60);

        // Next congestion event at 2 Mbps floor drops 60 -> 30 FPS.
        t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
        rc.on_backlog_reset(t);
        assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);
        assert_eq!(rc.effective_fps(), TargetFps::Fps30);

        // Further congestion stays clamped at 2 Mbps / 30 FPS.
        t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
        rc.on_backlog_reset(t);
        assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);
        assert_eq!(rc.effective_fps(), TargetFps::Fps30);
    }

    #[test]
    fn rtt_inflation_and_packet_loss_trigger_step_down_and_steady_state_recovers_smoothly() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);

        // Establish 10 ms baseline RTT.
        let mut t = t0 + Duration::from_millis(200);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(10),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert_eq!(rc.target_bitrate_kbps(), 10_000);

        // RTT inflated to 80 ms (> max(20, 50), < severe max(30, 90)): the
        // first interval is tolerated, the second consecutive one steps down.
        t += Duration::from_millis(600);
        let spike = TransportSample {
            rtt_ms: Some(80),
            packet_loss_delta: 0,
            route: Some(MemberPathKind::Direct),
            path_id: Some(1),
        };
        rc.on_transport_sample(t, spike);
        assert_eq!(rc.target_bitrate_kbps(), 10_000);
        t += Duration::from_millis(250);
        rc.on_transport_sample(t, spike);
        assert_eq!(rc.target_bitrate_kbps(), 7_000);

        // A 4-packet loss burst triggers another step-down to 4_900 kbps.
        t += Duration::from_millis(600);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(12),
                packet_loss_delta: 4,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert_eq!(rc.target_bitrate_kbps(), 4_900);

        // Healthy samples before RECOVERY_STEADY_DURATION do NOT step up yet.
        t += Duration::from_millis(500);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(11),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        t += Duration::from_secs(2);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(11),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert_eq!(rc.target_bitrate_kbps(), 4_900);

        // After >= RECOVERY_STEADY_DURATION, smooth recovery steps up toward ceiling.
        t += Duration::from_secs(1);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(11),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert!(rc.target_bitrate_kbps() > 4_900);
        assert!(rc.target_bitrate_kbps() < 10_000);

        // Sustained healthy intervals eventually return to the full 10 Mbps ceiling.
        for _ in 0..10 {
            t += RECOVERY_STEADY_DURATION;
            rc.on_transport_sample(
                t,
                TransportSample {
                    rtt_ms: Some(10),
                    packet_loss_delta: 0,
                    route: Some(MemberPathKind::Direct),
                    path_id: Some(1),
                },
            );
        }
        assert_eq!(rc.target_bitrate_kbps(), 10_000);
    }

    fn constant_settings() -> StreamSettings {
        StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        }
    }

    fn sample(rtt_ms: u64, packet_loss_delta: u64) -> TransportSample {
        TransportSample {
            rtt_ms: Some(rtt_ms),
            packet_loss_delta,
            route: Some(MemberPathKind::Direct),
            path_id: Some(1),
        }
    }

    #[test]
    fn same_path_shift_requires_delivery_and_a_stable_rate_probe() {
        let start = Instant::now();
        for (growing, drained) in [(false, true), (true, true), (false, false)] {
            let mut rc = CongestionRateController::new(
                constant_settings(),
                1920,
                1080,
                Some(MemberPathKind::Direct),
                start,
            );
            // Establish the path before shifting RTT so the first real cut
            // can be applied immediately rather than accumulating in cooldown.
            let steady = start + REOPEN_COOLDOWN;
            rc.observe_delivery(steady, sample(10, 0), true);
            for tick in 1..=28 {
                let t = steady + Duration::from_millis(tick * 250);
                let rtt = if growing { 60 + tick * 5 } else { 60 };
                rc.observe_delivery(t, sample(rtt, 0), drained);
                if let RateAction::ReopenEncoder {
                    bitrate_kbps, fps, ..
                } = rc.poll_action(t, false)
                {
                    rc.mark_applied(t, bitrate_kbps, fps);
                }
            }
            if growing || !drained {
                assert_eq!(rc.baseline_rtt_ms, Some(10));
                assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);
            } else {
                assert_eq!(rc.baseline_rtt_ms, Some(60));
                assert!(rc.target_bitrate_kbps() > 7_000);
            }
        }
    }

    #[test]
    fn isolated_wifi_packet_loss_does_not_step_down_but_sustained_or_burst_loss_does() {
        let t0 = Instant::now();
        let mut rc = CongestionRateController::new(
            constant_settings(),
            1920,
            1080,
            Some(MemberPathKind::Direct),
            t0,
        );
        let mut t = t0;
        let tick = Duration::from_millis(250);
        // Isolated 1- and 2-packet intervals separated by clean intervals.
        for loss in [0, 1, 0, 2, 0, 1, 0] {
            t += tick;
            rc.on_transport_sample(t, sample(10, loss));
            assert_eq!(rc.target_bitrate_kbps(), 10_000, "loss {loss}");
        }
        // Two consecutive lossy intervals are sustained loss.
        t += tick;
        rc.on_transport_sample(t, sample(10, 1));
        assert_eq!(rc.target_bitrate_kbps(), 10_000);
        t += tick;
        rc.on_transport_sample(t, sample(10, 1));
        assert_eq!(rc.target_bitrate_kbps(), 7_000);

        // A single 4-packet burst steps down immediately (after debounce).
        let mut rc = CongestionRateController::new(
            constant_settings(),
            1920,
            1080,
            Some(MemberPathKind::Direct),
            t0,
        );
        rc.on_transport_sample(t0 + tick, sample(10, 4));
        assert_eq!(rc.target_bitrate_kbps(), 7_000);
    }

    #[test]
    fn rtt_spikes_need_two_intervals_unless_severe_and_backlog_reset_is_immediate() {
        let t0 = Instant::now();
        let tick = Duration::from_millis(250);
        let new = || {
            let mut rc = CongestionRateController::new(
                constant_settings(),
                1920,
                1080,
                Some(MemberPathKind::Direct),
                t0,
            );
            rc.on_transport_sample(t0 + tick, sample(10, 0));
            rc
        };
        // Severe spike (> max(30, 90)) is immediate.
        let mut rc = new();
        rc.on_transport_sample(t0 + tick * 2, sample(100, 0));
        assert_eq!(rc.target_bitrate_kbps(), 7_000);

        // A single inflated interval followed by recovery never steps down.
        let mut rc = new();
        rc.on_transport_sample(t0 + tick * 2, sample(80, 0));
        rc.on_transport_sample(t0 + tick * 3, sample(10, 0));
        rc.on_transport_sample(t0 + tick * 4, sample(80, 0));
        assert_eq!(rc.target_bitrate_kbps(), 10_000);

        // Backlog reset is always immediate.
        let mut rc = new();
        rc.on_backlog_reset(t0 + tick * 2);
        assert_eq!(rc.target_bitrate_kbps(), 7_000);
    }

    #[test]
    fn hysteresis_and_cooldown_prevent_amf_reopen_flapping_while_nvenc_updates_in_place() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);

        // Single congestion drops 10_000 -> 7_000 (30% delta).
        let t1 = t0 + Duration::from_millis(500);
        rc.on_backlog_reset(t1);
        assert_eq!(rc.target_bitrate_kbps(), 7_000);

        // NVENC/QSV (in-place): 500 ms < 1000 ms cooldown -> suppressed to avoid IDR spam.
        assert_eq!(rc.poll_action(t1, true), RateAction::None);

        // At 1000 ms cooldown elapsed, 30% >= 10% -> applies in-place on NVENC/QSV!
        let t1_inplace = t0 + IN_PLACE_COOLDOWN;
        assert_eq!(
            rc.poll_action(t1_inplace, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 7_000,
                vbv_buffer_bits: tight_vbv_buffer_bits(7_000, 60),
            }
        );

        // AMD AMF (reopen required): 1000 ms < 1.8 s cooldown -> still suppressed!
        assert_eq!(rc.poll_action(t1_inplace, false), RateAction::None);

        // At 1.8 s cooldown elapsed, 30% >= 20% hysteresis -> triggers AMF reopen!
        let t2 = t0 + REOPEN_COOLDOWN;
        assert_eq!(
            rc.poll_action(t2, false),
            RateAction::ReopenEncoder {
                bitrate_kbps: 7_000,
                vbv_buffer_bits: tight_vbv_buffer_bits(7_000, 60),
                fps: TargetFps::Fps60,
            }
        );
        rc.mark_applied(t2, 7_000, TargetFps::Fps60);
        assert_eq!(rc.poll_action(t2, false), RateAction::None);

        // One recovery step raises 7_000 -> 8_050 (15% delta < 20% AMF hysteresis).
        // Even after cooldown elapses, AMF reopen stays suppressed until delta >= 20%!
        let t3 = t2 + Duration::from_secs(1);
        rc.on_transport_sample(t3, sample(10, 0));
        let t4 = t3 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t4, sample(10, 0));
        assert_eq!(rc.target_bitrate_kbps(), 8_050);
        assert_eq!(rc.poll_action(t4, false), RateAction::None);
        // NVENC/QSV accepts 15% >= 10% in-place.
        assert_eq!(
            rc.poll_action(t4, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 8_050,
                vbv_buffer_bits: tight_vbv_buffer_bits(8_050, 60),
            }
        );

        let mut shifted = rc.clone();
        let mut applied = Vec::new();
        for tick in 1..=36 {
            let at = t4 + Duration::from_millis(tick * 250);
            shifted.observe_delivery(at, sample(60, 0), true);
            if let RateAction::ReopenEncoder {
                bitrate_kbps, fps, ..
            } = shifted.poll_action(at, false)
            {
                shifted.mark_applied(at, bitrate_kbps, fps);
                applied.push(bitrate_kbps);
            }
        }
        assert_eq!(applied, [8_750, 10_000]);
        assert_eq!(shifted.baseline_rtt_ms, Some(60));

        // Second recovery step raises 8_050 -> 9_258 (~32% delta >= 20%) -> AMF reopens!
        let t5 = t4 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t5, sample(10, 0));
        assert!(rc.target_bitrate_kbps() >= 9_250);
        assert!(matches!(
            rc.poll_action(t5, false),
            RateAction::ReopenEncoder { .. }
        ));
    }

    #[test]
    fn user_settings_change_bypasses_cooldown_and_applies_immediately() {
        let t0 = Instant::now();
        let initial = StreamSettings::with_codec(Codec::Av1);
        let mut rc =
            CongestionRateController::new(initial, 1920, 1080, Some(MemberPathKind::Direct), t0);
        let t1 = t0 + Duration::from_millis(100);
        let updated = StreamSettings {
            codec: Codec::Av1,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps20,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        rc.on_settings_changed(t1, updated, 1920, 1080, Some(MemberPathKind::Direct));
        assert_eq!(
            rc.poll_action(t1, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 20_000,
                vbv_buffer_bits: tight_vbv_buffer_bits(20_000, 60),
            }
        );
        assert_eq!(
            rc.poll_action(t1, false),
            RateAction::ReopenEncoder {
                bitrate_kbps: 20_000,
                vbv_buffer_bits: tight_vbv_buffer_bits(20_000, 60),
                fps: TargetFps::Fps60,
            }
        );
    }

    #[test]
    fn noop_settings_update_clears_immediate_flag_and_does_not_bypass_cooldown() {
        let t0 = Instant::now();
        let initial = StreamSettings::with_codec(Codec::Av1);
        let mut rc =
            CongestionRateController::new(initial, 1920, 1080, Some(MemberPathKind::Direct), t0);
        // Applying identical bitrate/FPS settings must clear `force_immediate_apply`.
        let t1 = t0 + Duration::from_millis(100);
        let same_rate = StreamSettings {
            codec: Codec::Hevc,
            ..initial
        };
        rc.on_settings_changed(t1, same_rate, 1920, 1080, Some(MemberPathKind::Direct));
        assert_eq!(rc.poll_action(t1, false), RateAction::None);
        assert_eq!(rc.poll_action(t1, true), RateAction::None);

        // A congestion step-down 200 ms later must STILL respect cooldown (not bypass it).
        let t2 = t0 + Duration::from_millis(300);
        rc.on_backlog_reset(t2);
        assert_eq!(rc.target_bitrate_kbps(), 7_000);
        assert_eq!(rc.poll_action(t2, true), RateAction::None);
        assert_eq!(rc.poll_action(t2, false), RateAction::None);
    }

    #[test]
    fn amf_boundary_reopen_allowed_after_cooldown_even_under_hysteresis_threshold() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);

        // Drop 10_000 -> 7_000, apply at t1 = t0 + REOPEN_COOLDOWN.
        let t1 = t0 + REOPEN_COOLDOWN;
        rc.on_backlog_reset(t1);
        rc.mark_applied(t1, 7_000, TargetFps::Fps60);

        // Two healthy recovery intervals bring target from 7_000 -> 8_050 -> 9_258,
        // apply at 9_258 (~7.4% below the 10_000 ceiling).
        let t2 = t1 + Duration::from_secs(1);
        rc.on_transport_sample(t2, sample(10, 0));
        let t3 = t2 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t3, sample(10, 0));
        let t4 = t3 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t4, sample(10, 0));
        let applied_mid = rc.target_bitrate_kbps();
        assert!(applied_mid >= 9_200 && applied_mid < 10_000);
        rc.mark_applied(t4, applied_mid, TargetFps::Fps60);

        // Next recovery reaches exact ceiling (10_000, < 20% delta from ~9_258).
        let t5 = t4 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t5, sample(10, 0));
        assert_eq!(rc.target_bitrate_kbps(), 10_000);

        // Before REOPEN_COOLDOWN (reset by setting mark_applied right before boundary),
        // AMF must stay suppressed; once REOPEN_COOLDOWN elapses, boundary reopen fires.
        rc.mark_applied(t5, applied_mid, TargetFps::Fps60);
        assert_eq!(
            rc.poll_action(t5 + Duration::from_millis(500), false),
            RateAction::None
        );
        assert_eq!(
            rc.poll_action(t5 + REOPEN_COOLDOWN, false),
            RateAction::ReopenEncoder {
                bitrate_kbps: 10_000,
                vbv_buffer_bits: tight_vbv_buffer_bits(10_000, 60),
                fps: TargetFps::Fps60,
            }
        );
    }

    #[test]
    fn path_and_route_switch_resets_rtt_baseline_instead_of_trapping_at_floor() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Auto,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);
        let mut t = t0;
        let tick = Duration::from_millis(600);

        // Warm up on a 5 ms LAN path (path_id = 1).
        t += tick;
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(5),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        // Also accumulate a 1-interval loss/RTT streak right before switching.
        t += tick;
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(50),
                packet_loss_delta: 1,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );

        // Change just the path ID or just the route. One lost packet on each
        // side of the switch is not sustained loss on the new path.
        for (route, path_id) in [(MemberPathKind::Direct, 2), (MemberPathKind::Relay, 1)] {
            let mut switched = rc.clone();
            let mut now = t;
            for packet_loss_delta in [1, 0, 0] {
                now += tick;
                switched.on_transport_sample(
                    now,
                    TransportSample {
                        rtt_ms: Some(80),
                        packet_loss_delta,
                        route: Some(route),
                        path_id: Some(path_id),
                    },
                );
                assert_eq!(switched.baseline_rtt_ms, Some(80));
                assert_eq!(switched.ceiling_kbps(), 18_750);
                assert_eq!(switched.target_bitrate_kbps(), 18_750);
                assert_eq!(switched.effective_fps(), TargetFps::Fps120);
            }
        }
    }

    #[test]
    fn custom_bitrate_ceiling_up_to_200_mbps_and_vbv_buffer_bounds() {
        let mut settings = constant_settings();
        settings.max_bitrate = MaxBitrate::CustomMbps(150);
        assert_eq!(
            effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct)),
            150_000
        );
        settings.max_bitrate = MaxBitrate::CustomMbps(200);
        assert_eq!(
            effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct)),
            200_000
        );
        // Above MAX_CUSTOM_MAX_BITRATE_MBPS stays clamped at 200 Mbps.
        settings.max_bitrate = MaxBitrate::CustomMbps(250);
        assert_eq!(
            effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct)),
            MAX_BITRATE_KBPS
        );

        // Tight ~2-frame VBV calculation and 32 Mbit ceiling clamp.
        assert_eq!(tight_vbv_buffer_bits(150_000, 60), 5_000_000);
        assert_eq!(tight_vbv_buffer_bits(200_000, 60), 6_666_666);
        assert_eq!(tight_vbv_buffer_bits(200_000, 10), MAX_VBV_BUFFER_BITS);

        // Auto mode with custom high FPS scales monotonically above 120 FPS and stays <= 200 Mbps.
        settings.max_bitrate = MaxBitrate::Auto;
        settings.codec = Codec::Av1;
        settings.target_fps = TargetFps::Fps120;
        let av1_120 = effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct));
        settings.target_fps = TargetFps::Custom(160);
        let av1_160 = effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct));
        settings.target_fps = TargetFps::Custom(240);
        let av1_240 = effective_ceiling_kbps(settings, 3840, 2160, Some(MemberPathKind::Direct));
        assert!(av1_120 < av1_160);
        assert!(av1_160 < av1_240);
        assert!(av1_240 <= MAX_BITRATE_KBPS);
    }

    #[test]
    fn custom_160_fps_steps_down_at_floor_and_recovers_back_to_custom_160() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Custom(160),
            max_bitrate: MaxBitrate::Mbps10,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: false,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 2560, 1440, Some(MemberPathKind::Direct), t0);
        assert_eq!(rc.effective_fps(), TargetFps::Custom(160));
        assert_eq!(rc.target_bitrate_kbps(), 10_000);

        let mut t = t0;
        while rc.target_bitrate_kbps() > MIN_BITRATE_KBPS {
            t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
            rc.on_backlog_reset(t);
            assert_eq!(rc.effective_fps(), TargetFps::Custom(160));
        }
        assert_eq!(rc.target_bitrate_kbps(), MIN_BITRATE_KBPS);

        // Step down FPS: Custom(160) -> 120 -> 60 -> 30.
        for expected in [TargetFps::Fps120, TargetFps::Fps60, TargetFps::Fps30] {
            t += STEP_DOWN_DEBOUNCE + Duration::from_millis(50);
            rc.on_backlog_reset(t);
            assert_eq!(rc.effective_fps(), expected);
        }

        // Seed healthy state, then verify smooth step-up: 30 -> 60 -> 120 -> Custom(160).
        t += Duration::from_millis(500);
        rc.on_transport_sample(t, sample(10, 0));
        assert_eq!(rc.effective_fps(), TargetFps::Fps30);

        for expected in [
            TargetFps::Fps60,
            TargetFps::Fps120,
            TargetFps::Custom(160),
        ] {
            t += RECOVERY_STEADY_DURATION;
            rc.on_transport_sample(t, sample(10, 0));
            assert_eq!(rc.effective_fps(), expected);
        }

        // Once FPS reaches Custom(160), further healthy intervals recover bitrate.
        t += RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t, sample(10, 0));
        assert_eq!(rc.effective_fps(), TargetFps::Custom(160));
        assert!(rc.target_bitrate_kbps() > MIN_BITRATE_KBPS);
    }
}

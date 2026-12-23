//! Parsec-style dynamic congestion bitrate and frame-rate controller for
//! desktop streaming.
//!
//! Pure, deterministic state machine with zero OS dependencies:
//! - Intersects the policy budget (2 Mbps to the negotiated ceiling) with encoder limits.
//! - Fast step-down on media backlog/reset, RTT inflation, or packet loss.
//! - Drops effective FPS (`Custom -> 120 -> 60 -> 30`) only after bitrate hits the feasible floor.
//! - Smooth, conservative step-up recovery only after sustained healthy steady state.
//! - Enforces hysteresis (`>= 12%` delta) and cooldown (`>= 1.8 s`) for encoder
//!   reopen (AMD AMF), plus conservative rate-limiting for in-place bitrate updates
//!   (NVENC / QSV), preventing oscillation or bitrate flapping.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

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

/// Absolute minimum VBV buffer size in bits (256 kbits = 32 KiB).
pub const MIN_VBV_BUFFER_BITS: u32 = 256_000;
/// Parsec-aligned default VBV floor in bits (2 Mbits = 250 KiB).
pub const DEFAULT_MIN_VBV_BITS: u32 = 2_000_000;
/// Maximum VBV buffer size in bits (64 Mbits = 8 MiB) covering up to 200 Mbps x 250ms.
pub const MAX_VBV_BUFFER_BITS: u32 = 64 * 1024 * 1024;

/// Minimum relative bitrate change required before triggering an AMD AMF
/// same-device encoder reopen (`>= 12%`), lowered so early `-15%` RTT cuts and
/// `+14%` bandwidth probes apply cleanly without dead-band starvation.
pub const REOPEN_HYSTERESIS_RATIO: f64 = 0.12;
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

/// Sustained healthy duration required before stepping bitrate or FPS back up
/// when no soft ceiling is active.
pub const RECOVERY_STEADY_DURATION: Duration = Duration::from_secs(3);
/// Fast recovery interval while still safely below `0.90 * soft_ceiling_kbps`.
pub const FAST_RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
/// Probe interval when testing bandwidth at or above `0.90 * soft_ceiling_kbps`.
pub const SOFT_CEILING_PROBE_INTERVAL: Duration = Duration::from_secs(4);
/// Maximum exponential backoff shift applied after repeated failed probes (`4s -> 8s -> 16s`).
const MAX_PROBE_BACKOFF_SHIFT: u32 = 2;
/// Sustained healthy duration at/above `soft_ceiling_kbps` before decaying it.
pub const SOFT_CEILING_DECAY_DURATION: Duration = Duration::from_secs(15);
/// Rolling window used to measure actual encoded send load before probing.
const SEND_LOAD_WINDOW: Duration = Duration::from_secs(2);
/// Minimum actual-to-applied send load ratio (%) required before probing upward
/// near/above `soft_ceiling_kbps`, avoiding idle-screen probe oscillations.
const LOAD_GATE_MIN_RATIO_PCT: u64 = 55;
/// Low-load cut suppression thresholds (Parsec `cwindow >= 101 pkts` analogue):
/// ignore isolated 1-interval loss bursts or early +25ms RTT jitters when the
/// stream is clearly idle/light (< 25% of applied bitrate AND < 8 Mbps).
/// Sustained multi-interval loss, severe RTT (> +60ms), and backlog resets still cut.
const CUT_LOAD_GATE_MAX_RATIO_PCT: u64 = 25;
const CUT_LOAD_GATE_MAX_KBPS: u32 = 8_000;
/// Ratio (%) of `soft_ceiling_kbps` below which recovery runs without load gating.
const SOFT_CEILING_RECOVERY_RATIO_PCT: u64 = 90;

/// Fast multiplicative step-down factor on packet loss or backlog resets.
pub const STEP_DOWN_FACTOR: f64 = 0.70;
/// Moderate multiplicative step-down factor on early RTT bufferbloat (`+25 ms` x2).
pub const EARLY_RTT_STEP_DOWN_FACTOR: f64 = 0.85;
/// Strong multiplicative step-down factor on severe RTT spike (`+60 ms` x1).
pub const SEVERE_RTT_STEP_DOWN_FACTOR: f64 = 0.75;
/// Early RTT inflation additive floor above baseline (ms).
const EARLY_RTT_INFLATION_MS: u64 = 25;
/// Severe RTT inflation additive floor above baseline (ms).
const SEVERE_RTT_INFLATION_MS: u64 = 60;
/// Conservative multiplicative step-up factor during recovery.
pub const STEP_UP_FACTOR: f64 = 1.15;
/// Probe multiplicative step-up factor near/above `soft_ceiling_kbps` (`>= 12%`
/// hysteresis so AMD AMF applies the probe on the first step).
pub const PROBE_STEP_UP_FACTOR: f64 = 1.14;
/// Minimum additive step-up (kbps) during normal recovery.
pub const STEP_UP_MIN_KBPS: u32 = 500;
/// Minimum additive step-up (kbps) when probing above `soft_ceiling_kbps`.
pub const PROBE_STEP_UP_MIN_KBPS: u32 = 3_000;

/// Compute the Parsec-aligned 250ms VBV buffer size in bits tied to the user's
/// configured ceiling bitrate (`max(2 Mbits, ceiling_kbps * 250)`), matching
/// `miocube-windows-media`.
pub fn vbv_buffer_bits_for_ceiling(ceiling_kbps: u32) -> u32 {
    let quarter_sec_bits = u64::from(ceiling_kbps).saturating_mul(250);
    quarter_sec_bits
        .max(u64::from(DEFAULT_MIN_VBV_BITS))
        .min(u64::from(MAX_VBV_BUFFER_BITS)) as u32
}

/// Compatibility wrapper delegating to [`vbv_buffer_bits_for_ceiling`].
pub fn tight_vbv_buffer_bits(bitrate_kbps: u32, _fps: u32) -> u32 {
    vbv_buffer_bits_for_ceiling(bitrate_kbps)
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
    applied_vbv_buffer_bits: u32,
    applied_fps: TargetFps,
    baseline_rtt_ms: Option<u64>,
    plateau: Option<RttPlateau>,
    last_observation: Option<Instant>,
    remote: Option<StreamObservation>,
    sustained_kbps: u32,
    soft_ceiling_kbps: Option<u32>,
    healthy_at_soft_elapsed: Duration,
    last_soft_decay_tick: Option<Instant>,
    probe_active_elapsed: Duration,
    last_probe_tick: Option<Instant>,
    probe_backoff_shift: u32,
    last_applied_was_cut: bool,
    send_samples: VecDeque<(Instant, u32)>,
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
            applied_vbv_buffer_bits: vbv_buffer_bits_for_ceiling(ceiling_kbps),
            applied_fps: fps_limit,
            baseline_rtt_ms: None,
            plateau: None,
            last_observation: None,
            remote: None,
            sustained_kbps: 0,
            soft_ceiling_kbps: None,
            healthy_at_soft_elapsed: Duration::ZERO,
            last_soft_decay_tick: None,
            probe_active_elapsed: Duration::ZERO,
            last_probe_tick: None,
            probe_backoff_shift: 0,
            last_applied_was_cut: false,
            send_samples: VecDeque::with_capacity(16),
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

    /// Parsec-aligned 250ms VBV buffer size tied to `self.ceiling_kbps` so
    /// congestion bitrate step-downs never shrink VBV and crush motion QP.
    pub fn vbv_buffer_bits(&self) -> u32 {
        vbv_buffer_bits_for_ceiling(self.ceiling_kbps)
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
        let stream_profile_changed = self.settings.codec != settings.codec
            || self.settings.resolution_cap != settings.resolution_cap
            || self.settings.target_fps != settings.target_fps
            || max_bitrate_changed;
        self.settings = settings;
        self.route = route;
        self.ceiling_kbps = effective_ceiling_kbps(settings, width, height, route);
        self.floor_kbps = MIN_BITRATE_KBPS;
        let fps_limit = settings.target_fps.normalized();
        self.fps_limit = fps_limit;
        self.effective_fps = fps_limit;
        if max_bitrate_changed || self.ceiling_kbps != old_ceiling {
            self.target_bitrate_kbps = self.ceiling_kbps;
            self.clear_soft_ceiling();
        } else {
            self.target_bitrate_kbps = self
                .target_bitrate_kbps
                .clamp(MIN_BITRATE_KBPS, self.ceiling_kbps);
            if stream_profile_changed {
                self.clear_soft_ceiling();
            } else if let Some(soft) = self.soft_ceiling_kbps {
                self.soft_ceiling_kbps = Some(soft.clamp(self.floor_kbps, self.ceiling_kbps));
            }
        }
        self.healthy_since = Some(now);
        self.last_applied_was_cut = false;
        // Only arm immediate apply when the new settings actually change the
        // target bitrate or FPS relative to what is already applied; otherwise
        // clear the flag so a no-op settings update cannot bypass cooldown on
        // a later congestion step.
        self.force_immediate_apply = self.target_bitrate_kbps != self.applied_bitrate_kbps
            || self.effective_fps != self.applied_fps
            || self.vbv_buffer_bits() != self.applied_vbv_buffer_bits;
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
        if settings.max_bitrate != self.settings.max_bitrate
            || settings.codec != self.settings.codec
            || ceiling != self.ceiling_kbps
        {
            self.clear_soft_ceiling();
        } else if let Some(soft) = self.soft_ceiling_kbps {
            self.soft_ceiling_kbps = Some(soft.clamp(floor, ceiling));
        }
        self.settings = settings;
        self.floor_kbps = floor;
        self.ceiling_kbps = ceiling;
        self.fps_limit = fps_limit;
        Some(self)
    }

    /// Record the actual encoded send rate over the latest telemetry interval.
    /// Used to verify real network load before probing upward or updating
    /// `sustained_kbps`, so static desktop traffic never mimics full-load headroom.
    pub fn record_actual_send_kbps(&mut self, now: Instant, kbps: u32) {
        self.prune_send_samples(now);
        self.send_samples.push_back((now, kbps));
        while self.send_samples.len() > 16 {
            self.send_samples.pop_front();
        }
    }

    pub fn soft_ceiling_kbps(&self) -> Option<u32> {
        self.soft_ceiling_kbps
    }

    fn clear_soft_ceiling(&mut self) {
        self.soft_ceiling_kbps = None;
        self.healthy_at_soft_elapsed = Duration::ZERO;
        self.last_soft_decay_tick = None;
        self.probe_active_elapsed = Duration::ZERO;
        self.last_probe_tick = None;
        self.probe_backoff_shift = 0;
    }

    fn prune_send_samples(&mut self, now: Instant) {
        while let Some(&(at, _)) = self.send_samples.front() {
            if now.saturating_duration_since(at) > SEND_LOAD_WINDOW + Duration::from_secs(1) {
                self.send_samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn recent_peak_send_kbps(&self, now: Instant) -> Option<u32> {
        let mut peak: Option<u32> = None;
        for &(at, kbps) in &self.send_samples {
            if now.saturating_duration_since(at) <= SEND_LOAD_WINDOW {
                peak = Some(peak.map_or(kbps, |prev| prev.max(kbps)));
            }
        }
        peak
    }

    /// Record a send-backlog drop or media-stream backlog reset signal.
    pub fn on_backlog_reset(&mut self, now: Instant) {
        self.plateau = None;
        self.trigger_congestion_with_factor(now, STEP_DOWN_FACTOR);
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
            self.clear_soft_ceiling();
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
            self.healthy_at_soft_elapsed = Duration::ZERO;
            self.last_soft_decay_tick = None;
            self.last_probe_tick = None;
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
            self.clear_soft_ceiling();
            self.healthy_since = None;
            self.loss_streak = 0;
            self.rtt_streak = 0;
        }

        self.prune_send_samples(now);
        let peak_send_kbps = self.recent_peak_send_kbps(now);
        let low_load_idle = peak_send_kbps.is_some_and(|peak| {
            peak < CUT_LOAD_GATE_MAX_KBPS
                && u64::from(peak) * 100
                    < u64::from(self.applied_bitrate_kbps) * CUT_LOAD_GATE_MAX_RATIO_PCT
        });

        // Isolated Wi-Fi reordering/loss (1-2 packets in one interval) must
        // not step the bitrate down: require a real burst or consecutive
        // lossy intervals. Under low-load idle (< 25% of applied & < 8 Mbps),
        // suppress single-interval loss bursts while still cutting on sustained
        // multi-interval loss.
        if sample.packet_loss_delta > 0 {
            self.loss_streak = self.loss_streak.saturating_add(1);
        } else {
            self.loss_streak = 0;
        }
        let mut congestion_factor: Option<f64> = if self.loss_streak >= SUSTAINED_INTERVALS
            || (!low_load_idle && sample.packet_loss_delta >= LOSS_BURST_PACKETS)
        {
            Some(STEP_DOWN_FACTOR)
        } else {
            None
        };
        if !drained || sample.packet_loss_delta != 0 || sample.rtt_ms.is_none() {
            self.plateau = None;
        }
        let mut rtt_inflated = false;
        if let Some(rtt_ms) = sample.rtt_ms {
            match self.baseline_rtt_ms {
                None => {
                    self.baseline_rtt_ms = Some(rtt_ms);
                }
                Some(baseline) => {
                    let threshold = baseline
                        .saturating_mul(2)
                        .max(baseline.saturating_add(EARLY_RTT_INFLATION_MS));
                    let severe = baseline
                        .saturating_mul(3)
                        .max(baseline.saturating_add(SEVERE_RTT_INFLATION_MS));
                    if rtt_ms <= threshold {
                        self.plateau = None;
                    }
                    if rtt_ms > threshold {
                        rtt_inflated = true;
                        // Require sustained ACK movement at a reduced applied
                        // rate, then verify a small upward probe before rebasing.
                        if drained
                            && sample.packet_loss_delta == 0
                            && rtt_ms <= 500
                            && (self.plateau.is_some()
                                || (self.last_applied_was_cut
                                    && self.applied_bitrate_kbps < self.ceiling_kbps))
                            && self.stable_after_cut(now, rtt_ms)
                        {
                            return;
                        }
                        if rtt_ms > severe {
                            self.rtt_streak = self.rtt_streak.saturating_add(1);
                            congestion_factor = Some(
                                congestion_factor.map_or(SEVERE_RTT_STEP_DOWN_FACTOR, |f| {
                                    f.min(SEVERE_RTT_STEP_DOWN_FACTOR)
                                }),
                            );
                        } else if !low_load_idle {
                            self.rtt_streak = self.rtt_streak.saturating_add(1);
                            if self.rtt_streak >= SUSTAINED_INTERVALS {
                                congestion_factor = Some(
                                    congestion_factor.map_or(EARLY_RTT_STEP_DOWN_FACTOR, |f| {
                                        f.min(EARLY_RTT_STEP_DOWN_FACTOR)
                                    }),
                                );
                            }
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

        if let Some(factor) = congestion_factor {
            self.trigger_congestion_with_factor(now, factor);
            return;
        }

        if sample.packet_loss_delta > 0 || self.rtt_streak > 0 || rtt_inflated {
            self.healthy_since = None;
            self.healthy_at_soft_elapsed = Duration::ZERO;
            self.last_soft_decay_tick = None;
            self.last_probe_tick = None;
            return;
        }
        if sample.rtt_ms.is_none() && !drained {
            self.healthy_since = None;
            self.healthy_at_soft_elapsed = Duration::ZERO;
            self.last_soft_decay_tick = None;
            self.last_probe_tick = None;
            return;
        }

        let load_active = match peak_send_kbps {
            Some(peak) => {
                u64::from(peak) * 100
                    >= u64::from(self.applied_bitrate_kbps) * LOAD_GATE_MIN_RATIO_PCT
            }
            None => true,
        };

        // Decay `soft_ceiling_kbps` only after 15s of accumulated active-load
        // healthy delivery at/above `soft_ceiling_kbps` (never during idle).
        if let Some(soft) = self.soft_ceiling_kbps {
            if self.applied_bitrate_kbps >= soft {
                if load_active {
                    if let Some(prev_tick) = self.last_soft_decay_tick {
                        let dt = now
                            .saturating_duration_since(prev_tick)
                            .min(RECOVERY_STEADY_DURATION);
                        self.healthy_at_soft_elapsed =
                            self.healthy_at_soft_elapsed.saturating_add(dt);
                    }
                    self.last_soft_decay_tick = Some(now);
                    if self.healthy_at_soft_elapsed >= SOFT_CEILING_DECAY_DURATION {
                        self.clear_soft_ceiling();
                    }
                } else {
                    self.last_soft_decay_tick = None;
                }
            } else {
                self.healthy_at_soft_elapsed = Duration::ZERO;
                self.last_soft_decay_tick = None;
            }
        }

        // If an upward bitrate step is already pending (waiting for AMD reopen
        // cooldown to apply `target_bitrate_kbps > applied_bitrate_kbps`), pause
        // additional upward stepping until `mark_applied` confirms it on the wire.
        if self.target_bitrate_kbps > self.applied_bitrate_kbps
            && self.planned_action(self.live_bitrate) != RateAction::None
        {
            self.healthy_since = Some(now);
            self.last_probe_tick = Some(now);
            return;
        }

        // Healthy sample: recover quickly below 90% of `soft_ceiling_kbps`, and
        // probe upward toward `ceiling_kbps` only under active load when near/above
        // `soft_ceiling_kbps`.
        let healthy_since = *self.healthy_since.get_or_insert(now);
        let in_soft_probe_zone = self.effective_fps == self.fps_limit
            && self.target_bitrate_kbps < self.ceiling_kbps
            && self.soft_ceiling_kbps.is_some_and(|soft| {
                u64::from(self.target_bitrate_kbps) * 100
                    >= u64::from(soft) * SOFT_CEILING_RECOVERY_RATIO_PCT
            });
        if in_soft_probe_zone {
            if !load_active {
                // Static desktop: pause probe progress without losing prior credit.
                self.last_probe_tick = None;
                return;
            }
            if let Some(prev_tick) = self.last_probe_tick {
                let dt = now
                    .saturating_duration_since(prev_tick)
                    .min(RECOVERY_STEADY_DURATION);
                self.probe_active_elapsed = self.probe_active_elapsed.saturating_add(dt);
            }
            self.last_probe_tick = Some(now);
            let probe_interval = SOFT_CEILING_PROBE_INTERVAL
                .saturating_mul(1u32 << self.probe_backoff_shift.min(MAX_PROBE_BACKOFF_SHIFT));
            if self.probe_active_elapsed >= probe_interval {
                if drained {
                    let verified_kbps = peak_send_kbps
                        .map_or(self.applied_bitrate_kbps, |peak| {
                            peak.min(self.applied_bitrate_kbps)
                        });
                    self.sustained_kbps = self.sustained_kbps.max(verified_kbps);
                }
                self.probe_active_elapsed = Duration::ZERO;
                self.last_probe_tick = Some(now);
                // Previous upward rate held steady through the full probe window; reset backoff.
                if !self.last_applied_was_cut {
                    self.probe_backoff_shift = 0;
                }
                self.step_up_probe(now);
            }
            return;
        }
        self.probe_active_elapsed = Duration::ZERO;
        self.last_probe_tick = None;

        let verified = drained && self.target_bitrate_kbps < self.sustained_kbps;
        let interval = if verified {
            Duration::from_secs(1)
        } else if self.soft_ceiling_kbps.is_some() && self.effective_fps == self.fps_limit {
            FAST_RECOVERY_INTERVAL
        } else {
            RECOVERY_STEADY_DURATION
        };
        if now.saturating_duration_since(healthy_since) >= interval {
            if drained {
                let verified_kbps = peak_send_kbps
                    .map_or(self.applied_bitrate_kbps, |peak| {
                        peak.min(self.applied_bitrate_kbps)
                    });
                self.sustained_kbps = self.sustained_kbps.max(verified_kbps);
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
        let vbv_buffer_bits = self.vbv_buffer_bits();

        let fps_changed = target_fps != self.applied_fps;
        let bitrate_changed = target_kbps != self.applied_bitrate_kbps;
        let vbv_changed = vbv_buffer_bits != self.applied_vbv_buffer_bits;
        if !fps_changed && !bitrate_changed && !vbv_changed {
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
        self.last_applied_was_cut = bitrate_kbps < self.applied_bitrate_kbps;
        self.applied_bitrate_kbps = bitrate_kbps;
        self.applied_vbv_buffer_bits = self.vbv_buffer_bits();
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
        self.healthy_at_soft_elapsed = Duration::ZERO;
        self.last_soft_decay_tick = None;
        self.last_probe_tick = None;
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
                self.clear_soft_ceiling();
                self.healthy_since = Some(now);
            } else {
                // Reach the reopen threshold even on encoders without live RC,
                // while respecting any observed soft ceiling.
                let probe_cap = self
                    .soft_ceiling_kbps
                    .map_or(self.ceiling_kbps, |s| s.min(self.ceiling_kbps))
                    .max(self.applied_bitrate_kbps);
                let probed = u32::try_from(u64::from(self.applied_bitrate_kbps) * 5 / 4)
                    .unwrap_or(self.ceiling_kbps);
                self.target_bitrate_kbps = probed.min(probe_cap);
                plateau.probing = true;
                plateau.since = now;
                plateau.samples = 0;
            }
        }
        true
    }

    fn trigger_congestion_with_factor(&mut self, now: Instant, factor: f64) {
        self.healthy_since = None;
        self.healthy_at_soft_elapsed = Duration::ZERO;
        self.last_soft_decay_tick = None;
        self.probe_active_elapsed = Duration::ZERO;
        self.last_probe_tick = None;
        if self
            .last_step_down_at
            .is_some_and(|at| now.saturating_duration_since(at) < STEP_DOWN_DEBOUNCE)
        {
            return;
        }
        self.last_step_down_at = Some(now);

        if self.soft_ceiling_kbps.is_some() && !self.last_applied_was_cut {
            self.probe_backoff_shift = self
                .probe_backoff_shift
                .saturating_add(1)
                .min(MAX_PROBE_BACKOFF_SHIFT);
        }
        let hi = self.applied_bitrate_kbps.max(self.floor_kbps);
        let observed_ceiling = self
            .recent_peak_send_kbps(now)
            .map(|peak| {
                let min_floor = (u64::from(self.applied_bitrate_kbps) * 70 / 100) as u32;
                let lo = min_floor.max(self.floor_kbps).min(hi);
                peak.clamp(lo, hi)
            })
            .unwrap_or(hi)
            .clamp(self.floor_kbps, self.ceiling_kbps);
        self.soft_ceiling_kbps = Some(match self.soft_ceiling_kbps {
            Some(prev) if self.applied_bitrate_kbps > prev => observed_ceiling,
            Some(prev) => prev.min(observed_ceiling),
            None => observed_ceiling,
        });

        let base = self.applied_bitrate_kbps.min(self.target_bitrate_kbps);
        if base > self.floor_kbps {
            let reduced = ((f64::from(base)) * factor).round() as u32;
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
        }
        self.healthy_since = Some(now);
        self.last_probe_tick = Some(now);
    }

    fn step_up_probe(&mut self, now: Instant) {
        if self.target_bitrate_kbps < self.ceiling_kbps {
            let scaled =
                ((f64::from(self.target_bitrate_kbps)) * PROBE_STEP_UP_FACTOR).ceil() as u32;
            let stepped =
                scaled.max(self.target_bitrate_kbps.saturating_add(PROBE_STEP_UP_MIN_KBPS));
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

        // Moderate RTT inflation to 45 ms (> early max(20, 35), < severe max(30, 70)):
        // first interval is tolerated, second consecutive interval cuts gently by 0.85x.
        t += Duration::from_millis(600);
        let moderate_spike = TransportSample {
            rtt_ms: Some(45),
            packet_loss_delta: 0,
            route: Some(MemberPathKind::Direct),
            path_id: Some(1),
        };
        rc.on_transport_sample(t, moderate_spike);
        assert_eq!(rc.target_bitrate_kbps(), 10_000);
        t += Duration::from_millis(250);
        rc.on_transport_sample(t, moderate_spike);
        assert_eq!(rc.target_bitrate_kbps(), 8_500);

        // Severe RTT spike to 80 ms (> severe max(30, 70)) cuts immediately by 0.75x.
        t += Duration::from_millis(600);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(80),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert_eq!(rc.target_bitrate_kbps(), 6_375);

        // A 4-packet loss burst triggers a 0.70x step-down to 4_463 kbps.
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
        assert_eq!(rc.target_bitrate_kbps(), 4_463);

        // Healthy samples before FAST_RECOVERY_INTERVAL do NOT step up yet.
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
        t += Duration::from_millis(1_500);
        rc.on_transport_sample(
            t,
            TransportSample {
                rtt_ms: Some(11),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
            },
        );
        assert_eq!(rc.target_bitrate_kbps(), 4_463);

        // After >= FAST_RECOVERY_INTERVAL, smooth recovery steps up toward ceiling.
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
        assert!(rc.target_bitrate_kbps() > 4_463);
        assert!(rc.target_bitrate_kbps() < 10_000);

        // Sustained healthy intervals eventually probe and return to the full 10 Mbps ceiling.
        for _ in 0..20 {
            t += Duration::from_secs(1);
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
        // Severe spike (> max(30, 70)) is immediate and applies SEVERE_RTT_STEP_DOWN_FACTOR.
        let mut rc = new();
        rc.on_transport_sample(t0 + tick * 2, sample(100, 0));
        assert_eq!(rc.target_bitrate_kbps(), 7_500);

        // A single early-tier inflated interval (50 ms > 35 ms, <= 70 ms)
        // followed by recovery never steps down.
        let mut rc = new();
        rc.on_transport_sample(t0 + tick * 2, sample(50, 0));
        rc.on_transport_sample(t0 + tick * 3, sample(10, 0));
        rc.on_transport_sample(t0 + tick * 4, sample(50, 0));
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
        // VBV stays bound to the 10 Mbps user ceiling rather than shrinking to 7 Mbps.
        let t1_inplace = t0 + IN_PLACE_COOLDOWN;
        assert_eq!(
            rc.poll_action(t1_inplace, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 7_000,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(10_000),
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
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(10_000),
                fps: TargetFps::Fps60,
            }
        );
        rc.mark_applied(t2, 7_000, TargetFps::Fps60);
        assert_eq!(rc.poll_action(t2, false), RateAction::None);

        // A 10.5% delta (7_000 -> 7_735) is >= 10% NVENC hysteresis but < 12%
        // AMD AMF hysteresis: NVENC updates in-place while AMF stays suppressed.
        let mut sub_hysteresis = rc.clone();
        sub_hysteresis.target_bitrate_kbps = 7_735;
        let t_sub = t2 + REOPEN_COOLDOWN;
        assert_eq!(sub_hysteresis.poll_action(t_sub, false), RateAction::None);
        assert_eq!(
            sub_hysteresis.poll_action(t_sub, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 7_735,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(10_000),
            }
        );

        // One recovery step raises 7_000 -> 8_050 (15% delta >= 12% AMF hysteresis):
        // after REOPEN_COOLDOWN elapses, both NVENC and AMD apply cleanly.
        let t3 = t2 + Duration::from_secs(1);
        rc.on_transport_sample(t3, sample(10, 0));
        let t4 = t3 + FAST_RECOVERY_INTERVAL;
        rc.on_transport_sample(t4, sample(10, 0));
        assert_eq!(rc.target_bitrate_kbps(), 8_050);
        assert_eq!(
            rc.poll_action(t4, true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 8_050,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(10_000),
            }
        );
        assert_eq!(
            rc.poll_action(t4, false),
            RateAction::ReopenEncoder {
                bitrate_kbps: 8_050,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(10_000),
                fps: TargetFps::Fps60,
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
        assert!(applied.contains(&10_000), "applied={applied:?}");
        assert_eq!(shifted.baseline_rtt_ms, Some(60));

        // Apply the 8_050 step (as the capture host does after ReopenEncoder),
        // then after a healthy probe window (2 x 2s ticks) target raises 8_050 -> 9_258.
        rc.mark_applied(t4, 8_050, TargetFps::Fps60);
        let t5_mid = t4 + Duration::from_secs(2);
        rc.on_transport_sample(t5_mid, sample(10, 0));
        let t5 = t4 + SOFT_CEILING_PROBE_INTERVAL;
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
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(20_000),
            }
        );
        assert_eq!(
            rc.poll_action(t1, false),
            RateAction::ReopenEncoder {
                bitrate_kbps: 20_000,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(20_000),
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

        // Two healthy recovery intervals bring target from 7_000 -> 8_050 (applied) -> 9_258,
        // apply at 9_258 (~7.4% below the 10_000 ceiling).
        let t2 = t1 + Duration::from_secs(1);
        rc.on_transport_sample(t2, sample(10, 0));
        let t3 = t2 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t3, sample(10, 0));
        assert_eq!(rc.target_bitrate_kbps(), 8_050);
        rc.mark_applied(t3, 8_050, TargetFps::Fps60);
        let t4 = t3 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t4, sample(10, 0));
        let applied_mid = rc.target_bitrate_kbps();
        assert!(applied_mid >= 9_200 && applied_mid < 10_000);
        rc.mark_applied(t4, applied_mid, TargetFps::Fps60);

        // Next probe reaches exact ceiling (10_000, < 12% delta from ~9_258).
        let mut t5 = t4;
        for _ in 0..4 {
            t5 += Duration::from_secs(1);
            rc.on_transport_sample(t5, sample(10, 0));
        }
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

        // Parsec-aligned 250ms VBV calculation and 64 Mbit ceiling clamp.
        assert_eq!(vbv_buffer_bits_for_ceiling(50_000), 12_500_000);
        assert_eq!(vbv_buffer_bits_for_ceiling(150_000), 37_500_000);
        assert_eq!(vbv_buffer_bits_for_ceiling(200_000), 50_000_000);
        assert_eq!(vbv_buffer_bits_for_ceiling(300_000), MAX_VBV_BUFFER_BITS);
        assert_eq!(vbv_buffer_bits_for_ceiling(2_000), DEFAULT_MIN_VBV_BITS);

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

    #[test]
    fn idle_load_gate_pauses_probe_and_prevents_false_sustained_kbps() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps50,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 3072, 1920, Some(MemberPathKind::Direct), t0);
        let mut t = t0;

        // 1. Static desktop at 50M ceiling only sends 7.3M: must NOT stamp sustained_kbps=50M.
        for _ in 0..20 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 7_300);
            rc.observe_delivery(t, sample(5, 0), true);
        }
        assert!(rc.sustained_kbps <= 7_300);

        // 2. Burst scroll sends 44M and triggers early RTT cut (5ms -> 35ms x2 -> 0.85x = 42.5M).
        t += Duration::from_millis(250);
        rc.record_actual_send_kbps(t, 44_000);
        rc.observe_delivery(t, sample(35, 0), true);
        t += Duration::from_millis(250);
        rc.record_actual_send_kbps(t, 44_000);
        rc.observe_delivery(t, sample(35, 0), true);
        assert_eq!(rc.target_bitrate_kbps(), 42_500);
        assert_eq!(rc.soft_ceiling_kbps(), Some(44_000));
        rc.mark_applied(t, 42_500, TargetFps::Fps120);

        // 3. User stops scrolling (idle 6M < 55% of 42.5M): even after 12s healthy,
        // probe timer stays paused and never thrashes back into the 44M wall.
        for _ in 0..48 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 6_000);
            rc.observe_delivery(t, sample(5, 0), true);
        }
        assert_eq!(rc.target_bitrate_kbps(), 42_500);

        // 4. User scrolls again (38M >= 55% of 42.5M) on healthy Wi-Fi: after 4s active load,
        // probes upward (+14%) and reaches 50M ceiling on the next probe.
        for _ in 0..17 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 38_000);
            rc.observe_delivery(t, sample(5, 0), true);
        }
        let probed = rc.target_bitrate_kbps();
        assert!(probed >= 48_000, "expected >=48M probe, got {probed}");
        assert!(matches!(
            rc.poll_action(t, false),
            RateAction::ReopenEncoder { .. }
        ));
        rc.mark_applied(t, probed, TargetFps::Fps120);

        for _ in 0..17 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 45_000);
            rc.observe_delivery(t, sample(5, 0), true);
        }
        assert_eq!(rc.target_bitrate_kbps(), 50_000);
        rc.mark_applied(t, 50_000, TargetFps::Fps120);

        // 5. 15s sustained healthy at/above soft_ceiling_kbps under active load decays it cleanly.
        for _ in 0..64 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 45_000);
            rc.observe_delivery(t, sample(5, 0), true);
        }
        assert_eq!(rc.soft_ceiling_kbps(), None);
    }

    #[test]
    fn soft_ceiling_clears_on_path_switch_remote_reset_and_settings_change() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps50,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: true,
        };
        let mut base =
            CongestionRateController::new(settings, 1920, 1080, Some(MemberPathKind::Direct), t0);
        let t1 = t0 + Duration::from_millis(600);
        base.observe_delivery(t1, sample(5, 0), true);
        base.on_backlog_reset(t1 + Duration::from_millis(600));
        assert!(base.soft_ceiling_kbps().is_some());

        // 1. Path switch clears soft_ceiling_kbps.
        let mut by_path = base.clone();
        by_path.observe_delivery(
            t1 + Duration::from_secs(1),
            TransportSample {
                rtt_ms: Some(5),
                packet_loss_delta: 0,
                route: Some(MemberPathKind::Direct),
                path_id: Some(2),
            },
            true,
        );
        assert_eq!(by_path.soft_ceiling_kbps(), None);

        // 2. Remote path_generation change clears soft_ceiling_kbps.
        let mut by_remote = base.clone();
        by_remote.observe_remote(
            t1 + Duration::from_secs(1),
            StreamObservation {
                path_generation: 2,
                sample_ms: 1_500,
                packet_loss_total: 0,
                delivered_total: 10,
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
                rtt_ms: Some(5),
            },
        );
        assert_eq!(by_remote.soft_ceiling_kbps(), None);

        // 3. User bitrate ceiling or codec change clears soft_ceiling_kbps.
        let mut by_settings = base.clone();
        let mut changed = settings;
        changed.max_bitrate = MaxBitrate::Mbps30;
        by_settings.on_settings_changed(
            t1 + Duration::from_secs(1),
            changed,
            1920,
            1080,
            Some(MemberPathKind::Direct),
        );
        assert_eq!(by_settings.soft_ceiling_kbps(), None);
        assert_eq!(by_settings.target_bitrate_kbps(), 30_000);

        let mut by_codec = base.clone();
        let mut codec_changed = settings;
        codec_changed.codec = Codec::H264;
        by_codec.on_settings_changed(
            t1 + Duration::from_secs(1),
            codec_changed,
            1920,
            1080,
            Some(MemberPathKind::Direct),
        );
        assert_eq!(by_codec.soft_ceiling_kbps(), None);

        // 4. Higher encoder floor than applied bitrate never panics on congestion.
        let mut high_floor = base
            .for_encoder(settings, (1920, 1080), TargetFps::Fps120, 12_000..=50_000)
            .expect("valid encoder range");
        high_floor.mark_applied(t1 + Duration::from_secs(1), 8_000, TargetFps::Fps120);
        high_floor.record_actual_send_kbps(t1 + Duration::from_secs(2), 7_000);
        high_floor.on_backlog_reset(t1 + Duration::from_secs(2));
        assert!(high_floor.soft_ceiling_kbps().unwrap() >= 12_000);
    }

    #[test]
    fn sixty_second_fluctuating_45m_wifi_settles_smoothly_and_recovers_to_50m_on_60m_link() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps50,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: true,
        };
        let mut rc =
            CongestionRateController::new(settings, 3072, 1920, Some(MemberPathKind::Direct), t0);
        let mut t = t0;
        let mut applied = rc.target_bitrate_kbps();
        let mut reopens = 0u32;

        // Warm-up (1s): idle desktop establishes the true 5 ms LAN baseline RTT
        // before high-motion scrolling begins.
        for _ in 0..4 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, 6_000);
            rc.observe_delivery(t, sample(5, 0), true);
        }

        // Phase 1 (60s): 45M Wi-Fi wall during active scroll. When applied > 44M,
        // RTT climbs to 38ms; when applied <= 44M, RTT stays 5ms.
        for _ in 0..240 {
            t += Duration::from_millis(250);
            let actual = applied.min(45_000);
            let rtt = if applied > 44_000 { 38 } else { 5 };
            rc.record_actual_send_kbps(t, actual);
            rc.observe_delivery(t, sample(rtt, 0), true);
            if let RateAction::ReopenEncoder {
                bitrate_kbps, fps, ..
            } = rc.poll_action(t, false)
            {
                rc.mark_applied(t, bitrate_kbps, fps);
                applied = bitrate_kbps;
                reopens += 1;
            }
        }
        assert!(applied >= 36_000 && applied <= 45_000, "applied={applied}");
        assert!(reopens <= 20, "too many reopens={reopens}");
        assert_eq!(rc.effective_fps(), TargetFps::Fps120);

        // Phase 2 (30s): Wi-Fi link improves to 60M -> probes climb cleanly to full 50M ceiling.
        for _ in 0..120 {
            t += Duration::from_millis(250);
            rc.record_actual_send_kbps(t, applied);
            rc.observe_delivery(t, sample(5, 0), true);
            if let RateAction::ReopenEncoder {
                bitrate_kbps, fps, ..
            } = rc.poll_action(t, false)
            {
                rc.mark_applied(t, bitrate_kbps, fps);
                applied = bitrate_kbps;
            }
        }
        assert_eq!(applied, 50_000);
        assert_eq!(rc.target_bitrate_kbps(), 50_000);
    }

    #[test]
    fn low_load_idle_ignores_isolated_loss_and_early_rtt_but_cuts_on_sustained_or_severe() {
        let t0 = Instant::now();
        let settings = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps50,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: true,
        };
        let make_idle = || {
            let mut rc = CongestionRateController::new(
                settings,
                3072,
                1920,
                Some(MemberPathKind::Direct),
                t0,
            );
            rc.record_actual_send_kbps(t0 + Duration::from_millis(250), 3_000);
            rc.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
            rc
        };

        // 1. Isolated 1-interval loss burst while idle (3 Mbps < 25% of 50M & < 8 Mbps)
        // must NOT cut bitrate or arm soft_ceiling.
        let mut rc = make_idle();
        rc.record_actual_send_kbps(t0 + Duration::from_millis(500), 3_000);
        rc.observe_delivery(t0 + Duration::from_millis(500), sample(5, 22), true);
        assert_eq!(rc.target_bitrate_kbps(), 50_000);
        assert_eq!(rc.soft_ceiling_kbps(), None);
        // Recovery back to 0 loss resets streak cleanly.
        rc.record_actual_send_kbps(t0 + Duration::from_millis(750), 3_000);
        rc.observe_delivery(t0 + Duration::from_millis(750), sample(5, 0), true);
        assert_eq!(rc.target_bitrate_kbps(), 50_000);

        // 2. Sustained 2-interval loss even while idle MUST still cut.
        rc.record_actual_send_kbps(t0 + Duration::from_millis(1_000), 3_000);
        rc.observe_delivery(t0 + Duration::from_millis(1_000), sample(5, 2), true);
        assert_eq!(rc.target_bitrate_kbps(), 50_000);
        rc.record_actual_send_kbps(t0 + Duration::from_millis(1_250), 3_000);
        rc.observe_delivery(t0 + Duration::from_millis(1_250), sample(5, 2), true);
        assert_eq!(rc.target_bitrate_kbps(), 35_000);

        // 3. Early RTT jitter (+30ms) while idle must NOT cut AND must NOT pre-arm
        // rtt_streak so a single active early-RTT tick does not cut prematurely.
        let mut rc_rtt = make_idle();
        for i in 1..=4 {
            let at = t0 + Duration::from_millis(250 + i * 250);
            rc_rtt.record_actual_send_kbps(at, 3_000);
            rc_rtt.observe_delivery(at, sample(35, 0), true);
        }
        assert_eq!(rc_rtt.target_bitrate_kbps(), 50_000);
        assert_eq!(rc_rtt.soft_ceiling_kbps(), None);
        // Load ramps to active (25 Mbps): first early RTT tick (streak 1 < 2) must NOT cut.
        rc_rtt.record_actual_send_kbps(t0 + Duration::from_millis(1_500), 25_000);
        rc_rtt.observe_delivery(t0 + Duration::from_millis(1_500), sample(35, 0), true);
        assert_eq!(rc_rtt.target_bitrate_kbps(), 50_000);
        // Second consecutive active early RTT tick cuts cleanly (-15%).
        rc_rtt.record_actual_send_kbps(t0 + Duration::from_millis(1_750), 25_000);
        rc_rtt.observe_delivery(t0 + Duration::from_millis(1_750), sample(35, 0), true);
        assert_eq!(rc_rtt.target_bitrate_kbps(), 42_500);

        // 4. Severe RTT spike (> +60ms) while idle MUST still cut.
        let mut rc_severe = make_idle();
        rc_severe.record_actual_send_kbps(t0 + Duration::from_millis(500), 3_000);
        rc_severe.observe_delivery(t0 + Duration::from_millis(500), sample(85, 0), true);
        assert_eq!(rc_severe.target_bitrate_kbps(), 37_500);

        // 5. Backlog reset while idle MUST still cut immediately.
        let mut rc_backlog = make_idle();
        rc_backlog.on_backlog_reset(t0 + Duration::from_millis(500));
        assert_eq!(rc_backlog.target_bitrate_kbps(), 35_000);
    }

    #[test]
    fn active_load_and_low_ceiling_streams_cut_normally_on_loss_and_early_rtt() {
        let t0 = Instant::now();
        let s50 = StreamSettings {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps50,
            host_display_mode: crate::desktop_stream_wire::HostDisplayMode::KeepHost,
            display_id: None,
            client_monitor_size: None,
            constant_fps: true,
            audio_enabled: true,
        };
        // 1. Active 50M stream sending 25 Mbps cuts on single loss burst.
        let mut rc50 =
            CongestionRateController::new(s50, 3072, 1920, Some(MemberPathKind::Direct), t0);
        rc50.record_actual_send_kbps(t0 + Duration::from_millis(250), 25_000);
        rc50.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
        rc50.record_actual_send_kbps(t0 + Duration::from_millis(500), 25_000);
        rc50.observe_delivery(t0 + Duration::from_millis(500), sample(5, 4), true);
        assert_eq!(rc50.target_bitrate_kbps(), 35_000);

        // 2. Active 50M stream cuts on 2 consecutive early RTT (+30ms) ticks.
        let mut rc_early =
            CongestionRateController::new(s50, 3072, 1920, Some(MemberPathKind::Direct), t0);
        rc_early.record_actual_send_kbps(t0 + Duration::from_millis(250), 25_000);
        rc_early.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
        rc_early.record_actual_send_kbps(t0 + Duration::from_millis(500), 25_000);
        rc_early.observe_delivery(t0 + Duration::from_millis(500), sample(35, 0), true);
        assert_eq!(rc_early.target_bitrate_kbps(), 50_000);
        rc_early.record_actual_send_kbps(t0 + Duration::from_millis(750), 25_000);
        rc_early.observe_delivery(t0 + Duration::from_millis(750), sample(35, 0), true);
        assert_eq!(rc_early.target_bitrate_kbps(), 42_500);

        // 3. Exact boundary peak == 8_000 kbps (not < 8_000) cuts normally.
        let mut rc_8m =
            CongestionRateController::new(s50, 3072, 1920, Some(MemberPathKind::Direct), t0);
        rc_8m.record_actual_send_kbps(t0 + Duration::from_millis(250), 8_000);
        rc_8m.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
        rc_8m.record_actual_send_kbps(t0 + Duration::from_millis(500), 8_000);
        rc_8m.observe_delivery(t0 + Duration::from_millis(500), sample(5, 4), true);
        assert_eq!(rc_8m.target_bitrate_kbps(), 35_000);

        // 4. No actual send sample recorded yet (`peak_send_kbps == None`) cuts normally.
        let mut rc_none =
            CongestionRateController::new(s50, 3072, 1920, Some(MemberPathKind::Direct), t0);
        rc_none.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
        rc_none.observe_delivery(t0 + Duration::from_millis(500), sample(5, 4), true);
        assert_eq!(rc_none.target_bitrate_kbps(), 35_000);

        // 5. Low-ceiling 10M stream at exact 25% boundary (2_500 kbps, even though < 8 Mbps)
        // MUST still cut on single loss burst (both `< 25%` AND `< 8 Mbps` required).
        let s10 = StreamSettings {
            max_bitrate: MaxBitrate::Mbps10,
            ..s50
        };
        let mut rc10 =
            CongestionRateController::new(s10, 1920, 1080, Some(MemberPathKind::Direct), t0);
        rc10.record_actual_send_kbps(t0 + Duration::from_millis(250), 2_500);
        rc10.observe_delivery(t0 + Duration::from_millis(250), sample(5, 0), true);
        rc10.record_actual_send_kbps(t0 + Duration::from_millis(500), 2_500);
        rc10.observe_delivery(t0 + Duration::from_millis(500), sample(5, 4), true);
        assert_eq!(rc10.target_bitrate_kbps(), 7_000);

        // 6. Ceiling-only change (e.g., congested 50M -> 20M, then user sets cap to 20M)
        // still emits an immediate VBV update (12.5M -> 5.0M) even though bitrate matches.
        let mut rc_vbv =
            CongestionRateController::new(s50, 3072, 1920, Some(MemberPathKind::Direct), t0);
        rc_vbv.mark_applied(t0 + Duration::from_secs(1), 20_000, TargetFps::Fps120);
        let s20 = StreamSettings {
            max_bitrate: MaxBitrate::Mbps20,
            ..s50
        };
        rc_vbv.on_settings_changed(
            t0 + Duration::from_millis(1_100),
            s20,
            3072,
            1920,
            Some(MemberPathKind::Direct),
        );
        assert_eq!(
            rc_vbv.poll_action(t0 + Duration::from_millis(1_100), true),
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: 20_000,
                vbv_buffer_bits: vbv_buffer_bits_for_ceiling(20_000),
            }
        );
    }
}

//! Parsec-style dynamic congestion bitrate and frame-rate controller for
//! desktop streaming.
//!
//! Pure, deterministic state machine with zero OS dependencies:
//! - Bounds effective bitrate within `[MIN_BITRATE_KBPS (2_000), effective_ceiling_kbps]`.
//! - Fast step-down on media backlog/reset, RTT inflation, or packet loss.
//! - Drops effective FPS (`120 -> 60 -> 30`) only after bitrate hits the 2 Mbps floor.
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
pub const MAX_BITRATE_KBPS: u32 = 50_000;
pub const AUTO_RELAY_CAP_KBPS: u32 = 8_000;

/// Minimum tight VBV buffer size in bits (256 kbits = 32 KiB).
pub const MIN_VBV_BUFFER_BITS: u32 = 256_000;
/// Maximum tight VBV buffer size in bits (16 Mbits = 2 MiB).
pub const MAX_VBV_BUFFER_BITS: u32 = 16 * 1024 * 1024;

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

/// Compute the tight ~2-frame VBV buffer size in bits matching `miopunch-windows-media`.
pub fn tight_vbv_buffer_bits(bitrate_kbps: u32, fps: u32) -> u32 {
    let fps = u64::from(fps.max(1));
    let bitrate_bps = u64::from(bitrate_kbps).saturating_mul(1000);
    let two_frames = bitrate_bps.saturating_mul(2) / fps;
    two_frames.clamp(
        u64::from(MIN_VBV_BUFFER_BITS),
        u64::from(MAX_VBV_BUFFER_BITS),
    ) as u32
}

/// Compute the effective bitrate ceiling (kbps) for `settings`, encoded
/// `(width, height)`, and current transport `route`.
pub fn effective_ceiling_kbps(
    settings: StreamSettings,
    width: u32,
    height: u32,
    route: Option<MemberPathKind>,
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
    };
    let routed = match route {
        Some(MemberPathKind::Relay) => fps_scaled.min(AUTO_RELAY_CAP_KBPS),
        _ => fps_scaled,
    };
    routed.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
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
    width: u32,
    height: u32,
    route: Option<MemberPathKind>,
    path_id: Option<u32>,
    ceiling_kbps: u32,
    target_bitrate_kbps: u32,
    effective_fps: TargetFps,
    applied_bitrate_kbps: u32,
    applied_fps: TargetFps,
    baseline_rtt_ms: Option<u64>,
    last_step_down_at: Option<Instant>,
    healthy_since: Option<Instant>,
    last_applied_at: Option<Instant>,
    force_immediate_apply: bool,
    /// Consecutive telemetry intervals that reported any packet loss.
    loss_streak: u32,
    /// Consecutive telemetry intervals with RTT above the inflation threshold.
    rtt_streak: u32,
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
        Self {
            settings,
            width,
            height,
            route,
            path_id: None,
            ceiling_kbps,
            target_bitrate_kbps: ceiling_kbps,
            effective_fps: settings.target_fps,
            applied_bitrate_kbps: ceiling_kbps,
            applied_fps: settings.target_fps,
            baseline_rtt_ms: None,
            last_step_down_at: None,
            healthy_since: Some(now),
            last_applied_at: Some(now),
            force_immediate_apply: false,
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
        self.width = width;
        self.height = height;
        self.route = route;
        self.ceiling_kbps = effective_ceiling_kbps(settings, width, height, route);
        self.effective_fps = settings.target_fps;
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

    /// Record a send-backlog drop or media-stream backlog reset signal.
    pub fn on_backlog_reset(&mut self, now: Instant) {
        self.trigger_congestion(now);
    }

    /// Feed periodic transport telemetry (RTT, packet loss delta, route, path id).
    pub fn on_transport_sample(&mut self, now: Instant, sample: TransportSample) {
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
            self.ceiling_kbps =
                effective_ceiling_kbps(self.settings, self.width, self.height, self.route);
            if self.target_bitrate_kbps > self.ceiling_kbps {
                self.target_bitrate_kbps = self.ceiling_kbps;
            }
        }
        if path_switched || route_switched {
            // Re-anchor RTT baseline and streaks on path/route change so a
            // legitimate 5 ms LAN -> 80 ms Overlay/Relay switch never traps
            // bitrate/FPS at the 2 Mbps / 30 FPS congestion floor.
            self.baseline_rtt_ms = sample.rtt_ms;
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
        if let Some(rtt_ms) = sample.rtt_ms {
            match self.baseline_rtt_ms {
                None => {
                    self.baseline_rtt_ms = Some(rtt_ms);
                }
                Some(baseline) => {
                    let threshold = baseline.saturating_mul(2).max(baseline.saturating_add(40));
                    let severe = baseline.saturating_mul(3).max(baseline.saturating_add(80));
                    if rtt_ms > threshold {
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

        // Healthy sample: track sustained steady state before stepping up.
        let healthy_since = *self.healthy_since.get_or_insert(now);
        if now.saturating_duration_since(healthy_since) >= RECOVERY_STEADY_DURATION {
            self.step_up_recovery(now);
        }
    }

    /// Decide whether the encoder should update bitrate in-place, reopen, or stay
    /// unchanged given backend capability, hysteresis, and cooldown rules.
    pub fn poll_action(&self, now: Instant, supports_inplace_bitrate: bool) -> RateAction {
        let target_kbps = self
            .target_bitrate_kbps
            .clamp(MIN_BITRATE_KBPS, self.ceiling_kbps);
        let target_fps = self.effective_fps;
        let vbv_buffer_bits = tight_vbv_buffer_bits(target_kbps, target_fps.as_u32());

        let fps_changed = target_fps != self.applied_fps;
        let bitrate_changed = target_kbps != self.applied_bitrate_kbps;
        if !fps_changed && !bitrate_changed {
            return RateAction::None;
        }

        // FPS change always requires reopening the encoder so hardware RC timing
        // matches the new frame interval. Respect reopen cooldown unless user-forced.
        if fps_changed {
            if !self.force_immediate_apply
                && self
                    .last_applied_at
                    .is_some_and(|at| now.saturating_duration_since(at) < REOPEN_COOLDOWN)
            {
                return RateAction::None;
            }
            return RateAction::ReopenEncoder {
                bitrate_kbps: target_kbps,
                vbv_buffer_bits,
                fps: target_fps,
            };
        }

        // Bitrate-only change.
        if self.force_immediate_apply {
            return if supports_inplace_bitrate {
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
            };
        }

        let rel_delta = relative_delta(self.applied_bitrate_kbps, target_kbps);
        let hits_boundary = target_kbps == MIN_BITRATE_KBPS || target_kbps == self.ceiling_kbps;

        if supports_inplace_bitrate {
            if self
                .last_applied_at
                .is_some_and(|at| now.saturating_duration_since(at) < IN_PLACE_COOLDOWN)
            {
                return RateAction::None;
            }
            if rel_delta < IN_PLACE_HYSTERESIS_RATIO && !hits_boundary {
                return RateAction::None;
            }
            RateAction::UpdateBitrateInPlace {
                bitrate_kbps: target_kbps,
                vbv_buffer_bits,
            }
        } else {
            // AMD AMF reopen path: strict >= 20% hysteresis (or boundary arrival)
            // and >= 1.8 s cooldown so AMF never flaps yet can still finish
            // stepping cleanly onto the floor or ceiling once cooldown elapses.
            if self
                .last_applied_at
                .is_some_and(|at| now.saturating_duration_since(at) < REOPEN_COOLDOWN)
            {
                return RateAction::None;
            }
            if rel_delta < REOPEN_HYSTERESIS_RATIO && !hits_boundary {
                return RateAction::None;
            }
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

    fn trigger_congestion(&mut self, now: Instant) {
        self.healthy_since = None;
        if self
            .last_step_down_at
            .is_some_and(|at| now.saturating_duration_since(at) < STEP_DOWN_DEBOUNCE)
        {
            return;
        }
        self.last_step_down_at = Some(now);

        if self.target_bitrate_kbps > MIN_BITRATE_KBPS {
            let reduced = ((f64::from(self.target_bitrate_kbps)) * STEP_DOWN_FACTOR).round() as u32;
            self.target_bitrate_kbps = reduced.clamp(MIN_BITRATE_KBPS, self.ceiling_kbps);
        } else if let Some(lower_fps) = self.effective_fps.step_down() {
            // Only drop FPS once bitrate has already reached the 2 Mbps floor.
            self.effective_fps = lower_fps;
        }
    }

    fn step_up_recovery(&mut self, now: Instant) {
        if self.effective_fps < self.settings.target_fps {
            if let Some(higher_fps) = self.effective_fps.step_up() {
                self.effective_fps = higher_fps.min(self.settings.target_fps);
                self.healthy_since = Some(now);
                return;
            }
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
    fn auto_ceiling_scales_by_resolution_codec_fps_and_relay_and_caps_at_50mbps() {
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
        // Relay caps Auto bitrate cleanly at 8 Mbps.
        assert_eq!(
            effective_ceiling_kbps(s, 3840, 2160, Some(MemberPathKind::Relay)),
            AUTO_RELAY_CAP_KBPS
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
        rc.on_transport_sample(t3, TransportSample::default());
        let t4 = t3 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t4, TransportSample::default());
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

        // Second recovery step raises 8_050 -> 9_258 (~32% delta >= 20%) -> AMF reopens!
        let t5 = t4 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t5, TransportSample::default());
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
        rc.on_transport_sample(t2, TransportSample::default());
        let t3 = t2 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t3, TransportSample::default());
        let t4 = t3 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t4, TransportSample::default());
        let applied_mid = rc.target_bitrate_kbps();
        assert!(applied_mid >= 9_200 && applied_mid < 10_000);
        rc.mark_applied(t4, applied_mid, TargetFps::Fps60);

        // Next recovery reaches exact ceiling (10_000, < 20% delta from ~9_258).
        let t5 = t4 + RECOVERY_STEADY_DURATION;
        rc.on_transport_sample(t5, TransportSample::default());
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

        // Switch to an 80 ms Overlay direct path (path_id = 2): baseline RTT
        // must re-anchor to 80 ms and streaks clear, so sustained 80-85 ms
        // samples never step bitrate/FPS down.
        for _ in 0..8 {
            t += tick;
            rc.on_transport_sample(
                t,
                TransportSample {
                    rtt_ms: Some(82),
                    packet_loss_delta: 0,
                    route: Some(MemberPathKind::Direct),
                    path_id: Some(2),
                },
            );
        }
        assert_eq!(rc.target_bitrate_kbps(), rc.ceiling_kbps());
        assert_eq!(rc.effective_fps(), TargetFps::Fps120);

        // Now switch to an 80 ms Relay path (path_id = 3): ceiling caps at
        // AUTO_RELAY_CAP_KBPS (8 Mbps), but steady 80 ms RTT never triggers
        // congestion collapse down to 2 Mbps / 30 FPS.
        for _ in 0..8 {
            t += tick;
            rc.on_transport_sample(
                t,
                TransportSample {
                    rtt_ms: Some(80),
                    packet_loss_delta: 0,
                    route: Some(MemberPathKind::Relay),
                    path_id: Some(3),
                },
            );
        }
        assert_eq!(rc.ceiling_kbps(), AUTO_RELAY_CAP_KBPS);
        assert_eq!(rc.target_bitrate_kbps(), AUTO_RELAY_CAP_KBPS);
        assert_eq!(rc.effective_fps(), TargetFps::Fps120);
    }
}

//! Pure cross-platform Rust audio DSP engine for Windows desktop stream playback.
//!
//! Contains zero `unsafe` code and zero OS dependencies:
//! - [`AdaptiveJitterBuffer`]: 40 ms initial target fill, adaptive 60–100 ms under
//!   jitter with slow steady-state recovery, bounded 160 ms overrun cap enforced
//!   before append with 5 ms cross-fade, 5 ms soft fade-out/fade-in across
//!   underruns, epoch resets, and silent-heartbeat transitions, epoch-scoped
//!   wrap-safe monotonic sequence admission, and non-finite PCM sanitization.
//! - [`ClockDriftController`]: EWMA buffer fill controller sampled every 1–2 s
//!   with ±5 ms (±240 samples/ch) deadband computing `swr_set_compensation`
//!   parameters scaled to the configured interval (`interval_ms * 48`) and
//!   clamped to ±0.1%..±0.3%, guarded against non-finite observations.
//! - [`VolumeRamp`]: discrete viewer levels (`Muted`, `25%`, `50%`, `75%`,
//!   `100%`) using perceptual `level^2` curve and 5 ms (240 samples/ch) linear
//!   gain ramp with literal `0.0` output at gain `0.0`.

use std::{collections::VecDeque, time::Duration};

pub use miocube_core::desktop_stream_wire::{
    AUDIO_CHANNELS, AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES_PER_CH,
    AUDIO_SAMPLE_RATE,
};
pub const AUDIO_FRAME_INTERLEAVED_SAMPLES: usize = AUDIO_FRAME_SAMPLES_PER_CH * AUDIO_CHANNELS;
/// 5 ms soft fade / cross-fade duration in samples per channel (`48_000 * 0.005`).
pub const AUDIO_FADE_SAMPLES_PER_CH: usize = 240;
/// 5 ms viewer volume / mute ramp duration in samples per channel (`48_000 * 0.005`).
pub const AUDIO_VOLUME_RAMP_SAMPLES_PER_CH: usize = 240;

/// Initial jitter buffer target fill: 40 ms (2 Opus frames).
pub const JITTER_INITIAL_TARGET_SAMPLES_PER_CH: usize = 2 * AUDIO_FRAME_SAMPLES_PER_CH;
/// Maximum adaptive jitter buffer target fill: 100 ms (5 Opus frames).
pub const JITTER_MAX_TARGET_SAMPLES_PER_CH: usize = 5 * AUDIO_FRAME_SAMPLES_PER_CH;
/// Hard buffer ceiling before trimming oldest frames: 160 ms (8 Opus frames).
pub const JITTER_HARD_MAX_SAMPLES_PER_CH: usize = 8 * AUDIO_FRAME_SAMPLES_PER_CH;

/// Drift controller deadband: ±5 ms (±240 samples/ch @ 48 kHz).
pub const DRIFT_DEADBAND_SAMPLES: f64 = 240.0;
/// Default `swr_set_compensation` window at 1 s interval: 48,000 samples @ 48 kHz.
pub const DRIFT_COMPENSATION_DISTANCE: i32 = AUDIO_SAMPLE_RATE as i32;
/// Minimum active drift adjustment magnitude at 1 s interval: ±0.1% (±48 samples/sec).
pub const DRIFT_MIN_DELTA_SAMPLES: i32 = 48;
/// Maximum active drift adjustment magnitude at 1 s interval: ±0.3% (±144 samples/sec).
pub const DRIFT_MAX_DELTA_SAMPLES: i32 = 144;
/// Default drift controller evaluation interval: 1 second.
pub const DRIFT_DEFAULT_SAMPLE_INTERVAL_US: u64 = 1_000_000;
/// Maximum recommended drift controller evaluation interval: 2 seconds.
pub const DRIFT_MAX_SAMPLE_INTERVAL_US: u64 = 2_000_000;

const JITTER_NOISE_FLOOR_US: f64 = 4_000.0;
const JITTER_ATTACK_ALPHA: f64 = 0.25;
const JITTER_DECAY_ALPHA: f64 = 0.04;
const JITTER_MAX_TRANSIT_DELTA_US: u64 = 200_000;
/// Consecutive steady frames required before stepping target fill down by one frame.
const JITTER_STEADY_FRAMES_PER_RECOVERY_STEP: u32 = 50;

const DRIFT_EWMA_ALPHA: f64 = 0.35;
/// Excess error (beyond deadband) that reaches maximum ±0.3% compensation (40 ms).
const DRIFT_FULL_SCALE_EXCESS_SAMPLES: f64 = 1_920.0;

#[inline]
fn sanitize_pcm_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Wrap-safe monotonic sequence check (RFC 1982 half-space on `u64`).
#[inline]
fn is_seq_newer(seq: u64, last: u64) -> bool {
    let delta = seq.wrapping_sub(last);
    delta > 0 && delta < (1u64 << 63)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaybackPhase {
    Priming,
    Playing,
    Underrun,
}

/// Summary returned from pushing audio or a silent heartbeat into [`AdaptiveJitterBuffer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JitterPushOutcome {
    pub admitted: bool,
    pub buffered_samples_per_ch: usize,
    pub target_fill_samples_per_ch: usize,
    pub trimmed_samples_per_ch: usize,
}

/// Output mode produced by [`AdaptiveJitterBuffer::pop`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PopMode {
    /// Still filling up to initial target level; silence (or epoch fade-out) was written.
    Priming,
    /// Normal audio playback (including post-recovery fade-in or cross-fade).
    Audio,
    /// Host is explicitly silent (silent-heartbeat mode); silence/fade-out written with no underrun.
    SilentHeartbeat,
    /// Buffer starved unexpectedly; soft fade-out to silence was applied.
    Underrun,
}

/// Snapshot of [`AdaptiveJitterBuffer`] telemetry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterBufferStats {
    pub current_epoch: u64,
    pub buffered_samples_per_ch: usize,
    pub target_fill_samples_per_ch: usize,
    pub buffered_ms: f64,
    pub target_fill_ms: f64,
    pub jitter_ms: f64,
    pub underrun_count: u64,
    pub overrun_trim_count: u64,
    pub trimmed_samples_per_ch: u64,
    pub silent_heartbeat_count: u64,
    pub dropped_stale_seq_count: u64,
}

/// Adaptive jitter buffer with soft 5 ms fade-out/fade-in, bounded 160 ms
/// pre-append overrun cross-fading, and epoch-scoped wrap-safe sequence admission.
#[derive(Debug)]
pub struct AdaptiveJitterBuffer {
    samples: VecDeque<f32>,
    current_epoch: u64,
    phase: PlaybackPhase,
    target_fill_samples: usize,
    jitter_us: f64,
    steady_frames: u32,
    last_audio_arrival_us: Option<u64>,
    last_admitted_seq: Option<u64>,
    in_silent_mode: bool,
    pending_silence_fade: bool,
    pending_fade_in: bool,
    last_output: [f32; AUDIO_CHANNELS],
    fade_out_start: [f32; AUDIO_CHANNELS],
    fade_out_remaining: usize,
    fade_in_start: [f32; AUDIO_CHANNELS],
    fade_in_pos: usize,
    fade_in_total: usize,
    underrun_count: u64,
    overrun_trim_count: u64,
    trimmed_samples_per_ch: u64,
    silent_heartbeat_count: u64,
    dropped_stale_seq_count: u64,
}

impl Default for AdaptiveJitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveJitterBuffer {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(JITTER_HARD_MAX_SAMPLES_PER_CH * AUDIO_CHANNELS),
            current_epoch: 0,
            phase: PlaybackPhase::Priming,
            target_fill_samples: JITTER_INITIAL_TARGET_SAMPLES_PER_CH,
            jitter_us: 0.0,
            steady_frames: 0,
            last_audio_arrival_us: None,
            last_admitted_seq: None,
            in_silent_mode: false,
            pending_silence_fade: false,
            pending_fade_in: false,
            last_output: [0.0; AUDIO_CHANNELS],
            fade_out_start: [0.0; AUDIO_CHANNELS],
            fade_out_remaining: 0,
            fade_in_start: [0.0; AUDIO_CHANNELS],
            fade_in_pos: 0,
            fade_in_total: 0,
            underrun_count: 0,
            overrun_trim_count: 0,
            trimmed_samples_per_ch: 0,
            silent_heartbeat_count: 0,
            dropped_stale_seq_count: 0,
        }
    }

    /// Advances to a new audio epoch (e.g. on stream reset or host device change).
    ///
    /// Clears queued audio and sequence tracking while preserving the last
    /// rendered stereo sample so [`Self::pop`] applies a 5 ms (240-sample)
    /// fade-out during priming and a matching 5 ms fade-in when the new epoch
    /// begins playing.
    pub fn reset(&mut self) {
        let next_epoch = self.current_epoch.wrapping_add(1);
        self.begin_epoch(next_epoch);
    }

    /// Transitions to `new_epoch` if it is newer than the current epoch,
    /// preserving `last_output` for click-free 5 ms fade-out / fade-in.
    /// Redundant or older epoch notifications are no-ops.
    pub fn begin_epoch(&mut self, new_epoch: u64) {
        if new_epoch <= self.current_epoch {
            return;
        }
        let had_active_audio = self.last_output[0] != 0.0
            || self.last_output[1] != 0.0
            || self.phase == PlaybackPhase::Playing;
        self.samples.clear();
        self.current_epoch = new_epoch;
        self.phase = PlaybackPhase::Priming;
        self.target_fill_samples = JITTER_INITIAL_TARGET_SAMPLES_PER_CH;
        self.jitter_us = 0.0;
        self.steady_frames = 0;
        self.last_audio_arrival_us = None;
        self.last_admitted_seq = None;
        self.in_silent_mode = false;
        self.pending_silence_fade = false;
        self.fade_in_pos = 0;
        self.fade_in_total = 0;
        if self.last_output[0] != 0.0 || self.last_output[1] != 0.0 {
            self.fade_out_start = self.last_output;
            self.fade_out_remaining = AUDIO_FADE_SAMPLES_PER_CH;
        }
        if had_active_audio {
            self.pending_fade_in = true;
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.current_epoch
    }

    pub fn buffered_samples_per_ch(&self) -> usize {
        self.samples.len() / AUDIO_CHANNELS
    }

    pub fn target_fill_samples_per_ch(&self) -> usize {
        self.target_fill_samples
    }

    pub fn buffered_ms(&self) -> f64 {
        samples_to_ms(self.buffered_samples_per_ch())
    }

    pub fn target_fill_ms(&self) -> f64 {
        samples_to_ms(self.target_fill_samples)
    }

    pub fn is_priming(&self) -> bool {
        self.phase == PlaybackPhase::Priming
    }

    pub fn is_in_silent_mode(&self) -> bool {
        self.in_silent_mode
    }

    pub fn stats(&self) -> JitterBufferStats {
        let buffered = self.buffered_samples_per_ch();
        JitterBufferStats {
            current_epoch: self.current_epoch,
            buffered_samples_per_ch: buffered,
            target_fill_samples_per_ch: self.target_fill_samples,
            buffered_ms: samples_to_ms(buffered),
            target_fill_ms: samples_to_ms(self.target_fill_samples),
            jitter_ms: self.jitter_us / 1_000.0,
            underrun_count: self.underrun_count,
            overrun_trim_count: self.overrun_trim_count,
            trimmed_samples_per_ch: self.trimmed_samples_per_ch,
            silent_heartbeat_count: self.silent_heartbeat_count,
            dropped_stale_seq_count: self.dropped_stale_seq_count,
        }
    }

    /// Push decoded interleaved stereo 48 kHz `f32` PCM samples in the current epoch.
    pub fn push_audio(
        &mut self,
        seq: u64,
        interleaved_pcm: &[f32],
        arrival_us: u64,
    ) -> JitterPushOutcome {
        self.push_audio_in_epoch(self.current_epoch, seq, interleaved_pcm, arrival_us)
    }

    /// Push decoded interleaved stereo 48 kHz `f32` PCM samples with explicit epoch
    /// and wrap-safe monotonic sequence admission.
    pub fn push_audio_in_epoch(
        &mut self,
        epoch: u64,
        seq: u64,
        interleaved_pcm: &[f32],
        arrival_us: u64,
    ) -> JitterPushOutcome {
        if !self.admit_epoch_and_seq(epoch, seq) {
            return JitterPushOutcome {
                admitted: false,
                buffered_samples_per_ch: self.buffered_samples_per_ch(),
                target_fill_samples_per_ch: self.target_fill_samples,
                trimmed_samples_per_ch: 0,
            };
        }

        let usable_per_ch = interleaved_pcm.len() / AUDIO_CHANNELS;
        if usable_per_ch == 0 {
            self.last_admitted_seq = Some(seq);
            return JitterPushOutcome {
                admitted: true,
                buffered_samples_per_ch: self.buffered_samples_per_ch(),
                target_fill_samples_per_ch: self.target_fill_samples,
                trimmed_samples_per_ch: 0,
            };
        }

        let resuming_from_silence = self.in_silent_mode;
        self.in_silent_mode = false;
        self.pending_silence_fade = false;
        self.update_jitter_estimate(seq, usable_per_ch, arrival_us);
        self.last_admitted_seq = Some(seq);

        let pre_append_samples_per_ch = self.buffered_samples_per_ch();
        let pre_append_tail = self.tail_sample();

        let trimmed = self.append_bounded_sanitized_pcm(interleaved_pcm, usable_per_ch);

        if resuming_from_silence {
            if pre_append_samples_per_ch == 0 || trimmed >= pre_append_samples_per_ch {
                if self.phase == PlaybackPhase::Playing {
                    self.fade_out_remaining = 0;
                    self.fade_in_start = self.last_output;
                    self.fade_in_pos = 0;
                    self.fade_in_total = AUDIO_FADE_SAMPLES_PER_CH;
                    self.pending_fade_in = false;
                } else {
                    self.pending_fade_in = true;
                }
            } else {
                // Blend the start of the newly appended PCM smoothly from
                // the queued silence tail over 5 ms (240 samples/ch), even when
                // still Priming or in Underrun, so leading silence never consumes
                // the fade-in ramp before audible PCM begins.
                let insert_start = pre_append_samples_per_ch - trimmed;
                let available_new = self.buffered_samples_per_ch().saturating_sub(insert_start);
                let blend_len = AUDIO_FADE_SAMPLES_PER_CH.min(available_new);
                for frame_idx in 0..blend_len {
                    let base = (insert_start + frame_idx) * AUDIO_CHANNELS;
                    if frame_idx == 0 {
                        self.samples[base] = pre_append_tail[0];
                        self.samples[base + 1] = pre_append_tail[1];
                    } else {
                        let w = frame_idx as f32 / AUDIO_FADE_SAMPLES_PER_CH as f32;
                        let inv_w = 1.0 - w;
                        self.samples[base] = pre_append_tail[0] * inv_w + self.samples[base] * w;
                        self.samples[base + 1] =
                            pre_append_tail[1] * inv_w + self.samples[base + 1] * w;
                    }
                }
                self.pending_fade_in = false;
            }
        }

        JitterPushOutcome {
            admitted: true,
            buffered_samples_per_ch: self.buffered_samples_per_ch(),
            target_fill_samples_per_ch: self.target_fill_samples,
            trimmed_samples_per_ch: trimmed,
        }
    }

    /// Push an explicit host silent-heartbeat notification (`FLAG_SILENT`) in the current epoch.
    pub fn push_silent_heartbeat(
        &mut self,
        seq: u64,
        samples_per_ch: usize,
        arrival_us: u64,
    ) -> JitterPushOutcome {
        self.push_silent_heartbeat_in_epoch(self.current_epoch, seq, samples_per_ch, arrival_us)
    }

    /// Push an explicit host silent-heartbeat notification (`FLAG_SILENT`) with
    /// epoch-scoped, wrap-safe monotonic sequence admission.
    ///
    /// Stale or duplicate heartbeats are rejected so they can never flip active
    /// playback into silence. Transitioning from active audio to silence applies
    /// a 5 ms (240-sample) soft fade-out.
    pub fn push_silent_heartbeat_in_epoch(
        &mut self,
        epoch: u64,
        seq: u64,
        samples_per_ch: usize,
        _arrival_us: u64,
    ) -> JitterPushOutcome {
        if !self.admit_epoch_and_seq(epoch, seq) {
            return JitterPushOutcome {
                admitted: false,
                buffered_samples_per_ch: self.buffered_samples_per_ch(),
                target_fill_samples_per_ch: self.target_fill_samples,
                trimmed_samples_per_ch: 0,
            };
        }

        let entering_silence = !self.in_silent_mode;
        self.in_silent_mode = true;
        if entering_silence {
            self.pending_silence_fade = true;
        }
        self.last_audio_arrival_us = None;
        self.last_admitted_seq = Some(seq);
        self.silent_heartbeat_count += 1;

        if samples_per_ch > 0 {
            let buffered = self.buffered_samples_per_ch();
            let room = self
                .target_fill_samples
                .min(JITTER_HARD_MAX_SAMPLES_PER_CH)
                .saturating_sub(buffered);
            let to_push = samples_per_ch.min(room);
            if to_push > 0 {
                let tail = self.tail_sample();
                let need_fade = self.pending_silence_fade && (tail[0] != 0.0 || tail[1] != 0.0);
                if need_fade {
                    let fade_frames = to_push.min(AUDIO_FADE_SAMPLES_PER_CH);
                    for i in 0..fade_frames {
                        let remaining = AUDIO_FADE_SAMPLES_PER_CH - 1 - i;
                        if remaining == 0 {
                            self.samples.push_back(0.0);
                            self.samples.push_back(0.0);
                        } else {
                            let gain = remaining as f32 / AUDIO_FADE_SAMPLES_PER_CH as f32;
                            self.samples.push_back(tail[0] * gain);
                            self.samples.push_back(tail[1] * gain);
                        }
                    }
                    // Consume the epoch fade-out so pop() will not replay it after
                    // draining the fade samples we just queued.
                    self.fade_out_remaining = 0;
                    if fade_frames == AUDIO_FADE_SAMPLES_PER_CH {
                        self.pending_silence_fade = false;
                    }
                    let zeros = to_push - fade_frames;
                    if zeros > 0 {
                        self.samples
                            .extend(std::iter::repeat_n(0.0f32, zeros * AUDIO_CHANNELS));
                    }
                } else {
                    if tail[0] == 0.0 && tail[1] == 0.0 {
                        self.pending_silence_fade = false;
                        self.fade_out_remaining = 0;
                    }
                    // Do not accumulate stale zero-padding while already empty in
                    // Underrun; pop() synthesizes silence directly and resuming
                    // audio will prime cleanly without leading silence latency.
                    if !(self.phase == PlaybackPhase::Underrun && buffered == 0) {
                        self.samples
                            .extend(std::iter::repeat_n(0.0f32, to_push * AUDIO_CHANNELS));
                    }
                }
            }
        }

        JitterPushOutcome {
            admitted: true,
            buffered_samples_per_ch: self.buffered_samples_per_ch(),
            target_fill_samples_per_ch: self.target_fill_samples,
            trimmed_samples_per_ch: 0,
        }
    }

    /// Pull interleaved stereo `f32` PCM samples for the playback device.
    pub fn pop(&mut self, out_interleaved: &mut [f32]) -> PopMode {
        let requested_per_ch = out_interleaved.len() / AUDIO_CHANNELS;
        let used_floats = requested_per_ch * AUDIO_CHANNELS;
        for trailing in &mut out_interleaved[used_floats..] {
            *trailing = 0.0;
        }
        if requested_per_ch == 0 {
            return match self.phase {
                PlaybackPhase::Priming => PopMode::Priming,
                PlaybackPhase::Playing => PopMode::Audio,
                PlaybackPhase::Underrun => PopMode::Underrun,
            };
        }

        match self.phase {
            PlaybackPhase::Priming => {
                if self.in_silent_mode {
                    return self.pop_silent_mode(&mut out_interleaved[..used_floats]);
                }
                if self.buffered_samples_per_ch() < self.target_fill_samples {
                    // Renders 5 ms fade-out after epoch reset, or literal 0.0 when silent.
                    self.write_fade_out_or_silence(&mut out_interleaved[..used_floats]);
                    return PopMode::Priming;
                }
                self.phase = PlaybackPhase::Playing;
                if self.pending_fade_in {
                    self.pending_fade_in = false;
                    self.fade_out_remaining = 0;
                    self.fade_in_start = self.last_output;
                    self.fade_in_pos = 0;
                    self.fade_in_total = AUDIO_FADE_SAMPLES_PER_CH;
                }
            }
            PlaybackPhase::Underrun => {
                if self.in_silent_mode {
                    return self.pop_silent_mode(&mut out_interleaved[..used_floats]);
                }
                if self.buffered_samples_per_ch() < self.target_fill_samples {
                    self.write_fade_out_or_silence(&mut out_interleaved[..used_floats]);
                    return PopMode::Underrun;
                }
                // Recover with 5 ms linear fade-in (or cross-fade from last_output).
                self.phase = PlaybackPhase::Playing;
                self.pending_fade_in = false;
                self.fade_out_remaining = 0;
                self.fade_in_start = self.last_output;
                self.fade_in_pos = 0;
                self.fade_in_total = AUDIO_FADE_SAMPLES_PER_CH;
            }
            PlaybackPhase::Playing => {}
        }

        // Playing phase
        let avail = self.buffered_samples_per_ch();
        if avail >= requested_per_ch {
            self.drain_into(&mut out_interleaved[..used_floats]);
            return if self.in_silent_mode {
                PopMode::SilentHeartbeat
            } else {
                PopMode::Audio
            };
        }

        // Partial or empty buffer while Playing.
        let avail_floats = avail * AUDIO_CHANNELS;
        if avail > 0 {
            self.drain_into(&mut out_interleaved[..avail_floats]);
        }
        let tail = &mut out_interleaved[avail_floats..used_floats];

        if self.in_silent_mode {
            if !tail.is_empty() {
                if self.fade_out_remaining == 0
                    && (self.last_output[0] != 0.0 || self.last_output[1] != 0.0)
                {
                    self.fade_out_start = self.last_output;
                    self.fade_out_remaining = AUDIO_FADE_SAMPLES_PER_CH;
                }
                self.pending_silence_fade = false;
            }
            self.write_fade_out_or_silence(tail);
            return PopMode::SilentHeartbeat;
        }

        // Real underrun: apply 5 ms soft linear fade-out to silence and bump target fill.
        self.underrun_count += 1;
        self.target_fill_samples = (self.target_fill_samples + AUDIO_FRAME_SAMPLES_PER_CH)
            .min(JITTER_MAX_TARGET_SAMPLES_PER_CH);
        self.steady_frames = 0;
        self.fade_out_start = self.last_output;
        self.fade_out_remaining = AUDIO_FADE_SAMPLES_PER_CH;
        self.write_fade_out_or_silence(tail);
        self.phase = PlaybackPhase::Underrun;
        PopMode::Underrun
    }

    fn admit_epoch_and_seq(&mut self, epoch: u64, seq: u64) -> bool {
        if epoch < self.current_epoch {
            self.dropped_stale_seq_count += 1;
            return false;
        }
        if epoch > self.current_epoch {
            self.begin_epoch(epoch);
            return true;
        }
        if let Some(last_seq) = self.last_admitted_seq
            && !is_seq_newer(seq, last_seq)
        {
            self.dropped_stale_seq_count += 1;
            return false;
        }
        true
    }

    fn tail_sample(&self) -> [f32; AUDIO_CHANNELS] {
        if self.samples.len() >= AUDIO_CHANNELS {
            let n = self.samples.len();
            [self.samples[n - 2], self.samples[n - 1]]
        } else {
            self.last_output
        }
    }

    fn update_jitter_estimate(&mut self, seq: u64, frame_samples_per_ch: usize, arrival_us: u64) {
        if let (Some(prev_us), Some(prev_seq)) =
            (self.last_audio_arrival_us, self.last_admitted_seq)
        {
            if seq == prev_seq.wrapping_add(1) {
                let expected_us =
                    (frame_samples_per_ch as u64 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
                let actual_us = arrival_us.saturating_sub(prev_us);
                let transit_delta_us = actual_us
                    .abs_diff(expected_us)
                    .min(JITTER_MAX_TRANSIT_DELTA_US) as f64;
                let alpha = if transit_delta_us > self.jitter_us {
                    JITTER_ATTACK_ALPHA
                } else {
                    JITTER_DECAY_ALPHA
                };
                self.jitter_us += alpha * (transit_delta_us - self.jitter_us);

                let desired_target = self.desired_target_from_jitter();
                if desired_target > self.target_fill_samples {
                    self.target_fill_samples = desired_target;
                    self.steady_frames = 0;
                } else if desired_target < self.target_fill_samples {
                    self.steady_frames += 1;
                    if self.steady_frames >= JITTER_STEADY_FRAMES_PER_RECOVERY_STEP {
                        self.target_fill_samples = self
                            .target_fill_samples
                            .saturating_sub(AUDIO_FRAME_SAMPLES_PER_CH)
                            .max(desired_target)
                            .max(JITTER_INITIAL_TARGET_SAMPLES_PER_CH);
                        self.steady_frames = 0;
                    }
                } else {
                    self.steady_frames = 0;
                }
            } else {
                self.steady_frames = 0;
            }
        }
        self.last_audio_arrival_us = Some(arrival_us);
    }

    fn desired_target_from_jitter(&self) -> usize {
        let effective_us = (self.jitter_us - JITTER_NOISE_FLOOR_US).max(0.0);
        if effective_us <= 0.0 {
            return JITTER_INITIAL_TARGET_SAMPLES_PER_CH;
        }
        let margin_samples =
            ((effective_us * 2.5) * (f64::from(AUDIO_SAMPLE_RATE) / 1_000_000.0)).ceil() as usize;
        let raw_target = JITTER_INITIAL_TARGET_SAMPLES_PER_CH + margin_samples;
        // Round upward to whole 20 ms Opus frames within [40 ms, 100 ms].
        let frames = raw_target.div_ceil(AUDIO_FRAME_SAMPLES_PER_CH);
        (frames * AUDIO_FRAME_SAMPLES_PER_CH).clamp(
            JITTER_INITIAL_TARGET_SAMPLES_PER_CH,
            JITTER_MAX_TARGET_SAMPLES_PER_CH,
        )
    }

    /// Enforces the 160 ms hard cap BEFORE appending into `self.samples` so
    /// deque capacity never spikes beyond `JITTER_HARD_MAX_SAMPLES_PER_CH`,
    /// sanitizes non-finite samples, and preserves a 5 ms cross-fade when
    /// trimming active playback.
    fn append_bounded_sanitized_pcm(
        &mut self,
        interleaved_pcm: &[f32],
        usable_per_ch: usize,
    ) -> usize {
        let buffered = self.buffered_samples_per_ch();
        let total = buffered.saturating_add(usable_per_ch);
        if total <= JITTER_HARD_MAX_SAMPLES_PER_CH {
            let usable_floats = usable_per_ch * AUDIO_CHANNELS;
            self.samples.extend(
                interleaved_pcm[..usable_floats]
                    .iter()
                    .map(|&s| sanitize_pcm_sample(s)),
            );
            return 0;
        }

        let excess = total - JITTER_HARD_MAX_SAMPLES_PER_CH;
        let old_head: Option<Vec<f32>> = if self.phase == PlaybackPhase::Playing {
            let fade_len = AUDIO_FADE_SAMPLES_PER_CH.min(JITTER_HARD_MAX_SAMPLES_PER_CH);
            let mut head = Vec::with_capacity(fade_len * AUDIO_CHANNELS);
            if buffered > 0 {
                let from_queue = fade_len.min(buffered);
                for i in 0..(from_queue * AUDIO_CHANNELS) {
                    head.push(self.samples[i]);
                }
                if from_queue < fade_len {
                    let hold = [
                        self.samples[(from_queue - 1) * AUDIO_CHANNELS],
                        self.samples[(from_queue - 1) * AUDIO_CHANNELS + 1],
                    ];
                    for _ in from_queue..fade_len {
                        head.push(hold[0]);
                        head.push(hold[1]);
                    }
                }
            } else {
                for _ in 0..fade_len {
                    head.push(self.last_output[0]);
                    head.push(self.last_output[1]);
                }
            }
            Some(head)
        } else {
            None
        };

        let drop_from_queue = excess.min(buffered);
        if drop_from_queue > 0 {
            self.samples.drain(..(drop_from_queue * AUDIO_CHANNELS));
        }
        let skip_from_incoming = excess.saturating_sub(buffered);
        let start_float = skip_from_incoming * AUDIO_CHANNELS;
        let end_float = usable_per_ch * AUDIO_CHANNELS;
        self.samples.extend(
            interleaved_pcm[start_float..end_float]
                .iter()
                .map(|&s| sanitize_pcm_sample(s)),
        );

        if let Some(old_head) = old_head {
            let blend_len = (old_head.len() / AUDIO_CHANNELS).min(self.buffered_samples_per_ch());
            for frame_idx in 0..blend_len {
                let base = frame_idx * AUDIO_CHANNELS;
                if frame_idx == 0 {
                    self.samples[base] = old_head[base];
                    self.samples[base + 1] = old_head[base + 1];
                } else {
                    let w = frame_idx as f32 / blend_len as f32;
                    let inv_w = 1.0 - w;
                    for ch in 0..AUDIO_CHANNELS {
                        let new_sample = self.samples[base + ch];
                        self.samples[base + ch] = old_head[base + ch] * inv_w + new_sample * w;
                    }
                }
            }
        }

        self.overrun_trim_count += 1;
        self.trimmed_samples_per_ch += excess as u64;
        excess
    }

    fn pop_silent_mode(&mut self, dest: &mut [f32]) -> PopMode {
        let requested_per_ch = dest.len() / AUDIO_CHANNELS;
        let avail = self.buffered_samples_per_ch().min(requested_per_ch);
        let avail_floats = avail * AUDIO_CHANNELS;
        if avail > 0 {
            self.drain_into(&mut dest[..avail_floats]);
        }
        let tail = &mut dest[avail_floats..];
        if !tail.is_empty() {
            if self.fade_out_remaining == 0
                && (self.last_output[0] != 0.0 || self.last_output[1] != 0.0)
            {
                self.fade_out_start = self.last_output;
                self.fade_out_remaining = AUDIO_FADE_SAMPLES_PER_CH;
            }
            self.pending_silence_fade = false;
        }
        self.write_fade_out_or_silence(tail);
        PopMode::SilentHeartbeat
    }

    fn drain_into(&mut self, dest: &mut [f32]) {
        for frame in dest.chunks_exact_mut(AUDIO_CHANNELS) {
            let mut l = self.samples.pop_front().unwrap_or(0.0);
            let mut r = self.samples.pop_front().unwrap_or(0.0);
            if self.fade_in_pos < self.fade_in_total {
                if self.fade_in_pos == 0 {
                    l = self.fade_in_start[0];
                    r = self.fade_in_start[1];
                } else {
                    let w = self.fade_in_pos as f32 / self.fade_in_total as f32;
                    let inv_w = 1.0 - w;
                    l = self.fade_in_start[0] * inv_w + l * w;
                    r = self.fade_in_start[1] * inv_w + r * w;
                }
                self.fade_in_pos += 1;
            }
            frame[0] = l;
            frame[1] = r;
            self.last_output = [l, r];
        }
    }

    fn write_fade_out_or_silence(&mut self, dest: &mut [f32]) {
        for frame in dest.chunks_exact_mut(AUDIO_CHANNELS) {
            if self.fade_out_remaining > 0 {
                self.fade_out_remaining -= 1;
                if self.fade_out_remaining == 0 {
                    frame[0] = 0.0;
                    frame[1] = 0.0;
                    self.last_output = [0.0; AUDIO_CHANNELS];
                } else {
                    let gain = self.fade_out_remaining as f32 / AUDIO_FADE_SAMPLES_PER_CH as f32;
                    let l = self.fade_out_start[0] * gain;
                    let r = self.fade_out_start[1] * gain;
                    frame[0] = l;
                    frame[1] = r;
                    self.last_output = [l, r];
                }
            } else {
                frame[0] = 0.0;
                frame[1] = 0.0;
                self.last_output = [0.0; AUDIO_CHANNELS];
            }
        }
    }
}

/// Parameters passed directly to `swr_set_compensation(swr, sample_delta, compensation_distance)`.
///
/// Sign convention matches `libswresample`:
/// - `sample_delta < 0`: produce fewer output samples per input sample (consume
///   jitter buffer faster when buffer is over-filled).
/// - `sample_delta > 0`: produce more output samples per input sample (consume
///   jitter buffer slower when buffer is under-filled).
/// - `(0, 0)`: inside deadband, 1:1 passthrough.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DriftCompensation {
    pub sample_delta: i32,
    pub compensation_distance: i32,
}

impl DriftCompensation {
    pub const NONE: Self = Self {
        sample_delta: 0,
        compensation_distance: 0,
    };

    pub const fn as_tuple(self) -> (i32, i32) {
        (self.sample_delta, self.compensation_distance)
    }

    pub const fn is_active(self) -> bool {
        self.sample_delta != 0 && self.compensation_distance > 0
    }
}

/// EWMA clock-drift controller producing subtle inaudible resampling adjustments
/// (`±0.1%..±0.3%`, scaled across `compensation_distance = interval_ms * 48`)
/// every 1–2 seconds.
#[derive(Clone, Debug)]
pub struct ClockDriftController {
    sample_interval_us: u64,
    deadband_samples: f64,
    alpha: f64,
    ewma_error_samples: f64,
    initialized: bool,
    last_eval_us: Option<u64>,
    accum_error: f64,
    accum_count: u64,
    current: DriftCompensation,
}

impl Default for ClockDriftController {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockDriftController {
    pub fn new() -> Self {
        Self::with_interval_us(DRIFT_DEFAULT_SAMPLE_INTERVAL_US)
    }

    /// Creates a drift controller with an evaluation period clamped to `[1 s, 2 s]`.
    pub fn with_interval_us(sample_interval_us: u64) -> Self {
        Self {
            sample_interval_us: sample_interval_us.clamp(
                DRIFT_DEFAULT_SAMPLE_INTERVAL_US,
                DRIFT_MAX_SAMPLE_INTERVAL_US,
            ),
            deadband_samples: DRIFT_DEADBAND_SAMPLES,
            alpha: DRIFT_EWMA_ALPHA,
            ewma_error_samples: 0.0,
            initialized: false,
            last_eval_us: None,
            accum_error: 0.0,
            accum_count: 0,
            current: DriftCompensation::NONE,
        }
    }

    pub fn reset(&mut self) {
        self.ewma_error_samples = 0.0;
        self.initialized = false;
        self.last_eval_us = None;
        self.accum_error = 0.0;
        self.accum_count = 0;
        self.current = DriftCompensation::NONE;
    }

    pub fn current(&self) -> DriftCompensation {
        self.current
    }

    pub fn ewma_error_samples(&self) -> f64 {
        self.ewma_error_samples
    }

    pub fn sample_interval_us(&self) -> u64 {
        self.sample_interval_us
    }

    /// Compensation window in samples (`interval_ms * 48`) matching the
    /// configured evaluation interval so `swr_set_compensation` stays active
    /// for the entire interval.
    pub fn compensation_distance(&self) -> i32 {
        let interval_ms = self.sample_interval_us / 1_000;
        (interval_ms * u64::from(AUDIO_SAMPLE_RATE / 1_000)) as i32
    }

    /// Feed a buffer fill observation at timestamp `now_us`.
    ///
    /// Returns `Some(DriftCompensation)` whenever a 1–2 s evaluation window
    /// completes (and the caller should apply it via `swr_set_compensation`),
    /// or `None` between evaluation ticks.
    pub fn observe(
        &mut self,
        now_us: u64,
        buffered_samples_per_ch: usize,
        target_fill_samples_per_ch: usize,
    ) -> Option<DriftCompensation> {
        let error = buffered_samples_per_ch as f64 - target_fill_samples_per_ch as f64;
        if error.is_finite() {
            self.accum_error += error;
            self.accum_count += 1;
        }

        let Some(last_eval) = self.last_eval_us else {
            self.last_eval_us = Some(now_us);
            return None;
        };

        if now_us.saturating_sub(last_eval) < self.sample_interval_us {
            return None;
        }

        let mean_error = if self.accum_count > 0 {
            self.accum_error / self.accum_count as f64
        } else {
            f64::NAN
        };
        self.accum_error = 0.0;
        self.accum_count = 0;
        self.last_eval_us = Some(now_us);

        Some(self.evaluate_window(mean_error))
    }

    /// Directly evaluate one periodic 1–2 s fill error sample (in samples/ch).
    /// Non-finite inputs (`NaN`/`Inf`) are ignored without mutating EWMA state.
    pub fn evaluate_window(&mut self, fill_error_samples: f64) -> DriftCompensation {
        if !fill_error_samples.is_finite() {
            return self.current;
        }

        if self.initialized {
            self.ewma_error_samples =
                self.alpha * fill_error_samples + (1.0 - self.alpha) * self.ewma_error_samples;
        } else {
            self.ewma_error_samples = fill_error_samples;
            self.initialized = true;
        }

        let abs_err = self.ewma_error_samples.abs();
        if abs_err <= self.deadband_samples {
            self.current = DriftCompensation::NONE;
            return self.current;
        }

        let distance = self.compensation_distance();
        let min_delta = (f64::from(distance) * 0.001).round() as i32;
        let max_delta = (f64::from(distance) * 0.003).floor() as i32;

        let excess = abs_err - self.deadband_samples;
        let ratio = (excess / DRIFT_FULL_SCALE_EXCESS_SAMPLES).clamp(0.0, 1.0);
        let span = f64::from(max_delta - min_delta);
        let magnitude = (f64::from(min_delta) + ratio * span)
            .round()
            .clamp(f64::from(min_delta), f64::from(max_delta)) as i32;

        // Over-filled buffer (ewma > 0) -> negative delta (fewer output samples -> drain faster).
        // Under-filled buffer (ewma < 0) -> positive delta (more output samples -> refill).
        let sample_delta = if self.ewma_error_samples > 0.0 {
            -magnitude
        } else {
            magnitude
        };
        self.current = DriftCompensation {
            sample_delta,
            compensation_distance: distance,
        };
        self.current
    }
}

/// Discrete viewer playback volume levels.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PlaybackVolume {
    Muted,
    Percent25,
    Percent50,
    Percent75,
    #[default]
    Percent100,
}

impl PlaybackVolume {
    /// Linear slider level in `[0.0, 1.0]`.
    pub const fn level(self) -> f32 {
        match self {
            Self::Muted => 0.0,
            Self::Percent25 => 0.25,
            Self::Percent50 => 0.50,
            Self::Percent75 => 0.75,
            Self::Percent100 => 1.0,
        }
    }

    /// Perceptual amplitude gain (`level^2`): `0.0`, `0.0625`, `0.25`, `0.5625`, `1.0`.
    pub const fn perceptual_gain(self) -> f32 {
        let l = self.level();
        l * l
    }

    /// Percentage label (`0`, `25`, `50`, `75`, `100`).
    pub const fn percent(self) -> u8 {
        match self {
            Self::Muted => 0,
            Self::Percent25 => 25,
            Self::Percent50 => 50,
            Self::Percent75 => 75,
            Self::Percent100 => 100,
        }
    }

    /// Snap an integer percentage to the nearest supported discrete viewer level.
    pub const fn from_percent(percent: u8) -> Self {
        match percent {
            0 => Self::Muted,
            1..=37 => Self::Percent25,
            38..=62 => Self::Percent50,
            63..=87 => Self::Percent75,
            _ => Self::Percent100,
        }
    }
}

/// Smooth software PCM gain processor with 5 ms (240 samples/ch) linear ramp
/// preventing zipper noise when viewer volume or mute changes.
#[derive(Clone, Debug)]
pub struct VolumeRamp {
    volume: PlaybackVolume,
    current_gain: f32,
    target_gain: f32,
    step_per_sample: f32,
    remaining_ramp_samples: usize,
    ramp_samples_per_ch: usize,
}

impl Default for VolumeRamp {
    fn default() -> Self {
        Self::new(PlaybackVolume::Percent100)
    }
}

impl VolumeRamp {
    pub fn new(initial: PlaybackVolume) -> Self {
        let gain = initial.perceptual_gain();
        Self {
            volume: initial,
            current_gain: gain,
            target_gain: gain,
            step_per_sample: 0.0,
            remaining_ramp_samples: 0,
            ramp_samples_per_ch: AUDIO_VOLUME_RAMP_SAMPLES_PER_CH,
        }
    }

    pub fn volume(&self) -> PlaybackVolume {
        self.volume
    }

    pub fn current_gain(&self) -> f32 {
        self.current_gain
    }

    pub fn target_gain(&self) -> f32 {
        self.target_gain
    }

    pub fn is_ramping(&self) -> bool {
        self.remaining_ramp_samples > 0
    }

    /// Change the target discrete viewer level; ramps linearly from the current
    /// gain to `volume.perceptual_gain()` over 240 samples/ch (5 ms @ 48 kHz).
    pub fn set_volume(&mut self, volume: PlaybackVolume) {
        self.volume = volume;
        let target = volume.perceptual_gain();
        if (target - self.current_gain).abs() <= f32::EPSILON {
            self.current_gain = target;
            self.target_gain = target;
            self.step_per_sample = 0.0;
            self.remaining_ramp_samples = 0;
            return;
        }
        self.target_gain = target;
        self.remaining_ramp_samples = self.ramp_samples_per_ch;
        self.step_per_sample = (target - self.current_gain) / self.ramp_samples_per_ch as f32;
    }

    /// Convenience helper for separate UI level selector + mute toggle.
    pub fn set_level_and_muted(&mut self, level: PlaybackVolume, muted: bool) {
        if muted {
            self.set_volume(PlaybackVolume::Muted);
        } else {
            self.set_volume(level);
        }
    }

    /// Apply smooth perceptual gain in-place to interleaved stereo `f32` PCM.
    /// Non-finite samples are sanitized and literal `0.0` is written whenever
    /// gain is `0.0` (never `sample * 0.0`).
    pub fn apply_interleaved(&mut self, interleaved_pcm: &mut [f32]) {
        if self.remaining_ramp_samples == 0 {
            if self.current_gain == 0.0 {
                interleaved_pcm.fill(0.0);
                return;
            }
            if (self.current_gain - 1.0).abs() <= f32::EPSILON {
                for sample in interleaved_pcm.iter_mut() {
                    *sample = sanitize_pcm_sample(*sample);
                }
                return;
            }
            let gain = self.current_gain;
            for sample in interleaved_pcm.iter_mut() {
                *sample = sanitize_pcm_sample(*sample) * gain;
            }
            return;
        }

        for frame in interleaved_pcm.chunks_exact_mut(AUDIO_CHANNELS) {
            if self.remaining_ramp_samples > 0 {
                self.remaining_ramp_samples -= 1;
                if self.remaining_ramp_samples == 0 {
                    self.current_gain = self.target_gain;
                } else {
                    self.current_gain += self.step_per_sample;
                }
            }
            let gain = self.current_gain;
            if gain == 0.0 {
                frame[0] = 0.0;
                frame[1] = 0.0;
            } else {
                frame[0] = sanitize_pcm_sample(frame[0]) * gain;
                frame[1] = sanitize_pcm_sample(frame[1]) * gain;
            }
        }
        if interleaved_pcm.len() % AUDIO_CHANNELS != 0
            && let Some(last) = interleaved_pcm.last_mut()
        {
            *last = 0.0;
        }
    }
}

fn samples_to_ms(samples_per_ch: usize) -> f64 {
    (samples_per_ch as f64 * 1_000.0) / f64::from(AUDIO_SAMPLE_RATE)
}

/// Continuous silence threshold (ms) before entering silence-suppression mode.
pub const AUDIO_SILENCE_ENTER_MS: u64 = 500;
/// Interval (ms) between zero-payload silence heartbeats while suppressed.
pub const AUDIO_SILENCE_HEARTBEAT_MS: u64 = 250;
/// Peak absolute amplitude (~ -80 dBFS) below which a frame counts as silent.
pub const AUDIO_SILENCE_PEAK_EPSILON: f32 = 1e-4;

/// Action emitted by [`SilenceTracker::observe_frame`] for one 20 ms host frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SilenceDecision {
    /// Encode and transmit this 20 ms PCM frame via Opus.
    Encode,
    /// Transmit a zero-payload `AUDIO_FLAG_SILENCE_HEARTBEAT` frame.
    Heartbeat,
    /// Suppress transmission while remaining in silence mode.
    Suppress,
}

/// Tracks continuous host audio silence using monotonic elapsed time so
/// prolonged silence (`>= 500 ms`, including zero-packet WASAPI idle timeouts)
/// stops burning Opus bandwidth and emits lightweight `SILENCE_HEARTBEAT`
/// packets every `250 ms` without 20 ms rounding drift.
#[derive(Clone, Debug)]
pub struct SilenceTracker {
    enter_duration: Duration,
    heartbeat_duration: Duration,
    consecutive_silent: Duration,
    since_last_heartbeat: Duration,
    in_silence: bool,
}

impl Default for SilenceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SilenceTracker {
    pub fn new() -> Self {
        Self::with_thresholds(AUDIO_SILENCE_ENTER_MS, AUDIO_SILENCE_HEARTBEAT_MS)
    }

    pub fn with_thresholds(enter_ms: u64, heartbeat_ms: u64) -> Self {
        Self {
            enter_duration: Duration::from_millis(enter_ms.max(1)),
            heartbeat_duration: Duration::from_millis(heartbeat_ms.max(1)),
            consecutive_silent: Duration::ZERO,
            since_last_heartbeat: Duration::ZERO,
            in_silence: false,
        }
    }

    pub fn reset(&mut self) {
        self.consecutive_silent = Duration::ZERO;
        self.since_last_heartbeat = Duration::ZERO;
        self.in_silence = false;
    }

    pub fn is_in_silence(&self) -> bool {
        self.in_silence
    }

    /// Returns `true` if the frame carries no audible signal (either marked
    /// silent by WASAPI or every finite sample is below `-80 dBFS`).
    pub fn is_frame_silent(interleaved_pcm: &[f32], wasapi_silent: bool) -> bool {
        if wasapi_silent {
            return true;
        }
        interleaved_pcm
            .iter()
            .all(|&sample| !sample.is_finite() || sample.abs() <= AUDIO_SILENCE_PEAK_EPSILON)
    }

    /// Evaluates one captured frame spanning `elapsed` (typically `20 ms`).
    pub fn observe_frame(
        &mut self,
        interleaved_pcm: &[f32],
        wasapi_silent: bool,
        elapsed: Duration,
    ) -> SilenceDecision {
        if !Self::is_frame_silent(interleaved_pcm, wasapi_silent) {
            self.reset();
            return SilenceDecision::Encode;
        }
        self.advance_silence(elapsed, true)
    }

    /// Advances the silence clock across a zero-packet WASAPI idle wait
    /// (`elapsed`), emitting `Heartbeat` once silence reaches `>= 500 ms` and
    /// every `250 ms` thereafter without requiring captured PCM packets.
    pub fn observe_idle(&mut self, elapsed: Duration) -> SilenceDecision {
        self.advance_silence(elapsed, false)
    }

    fn advance_silence(&mut self, elapsed: Duration, has_frame_to_encode: bool) -> SilenceDecision {
        if !self.in_silence {
            self.consecutive_silent = self.consecutive_silent.saturating_add(elapsed);
            if self.consecutive_silent >= self.enter_duration {
                let overshoot = self.consecutive_silent.saturating_sub(self.enter_duration);
                self.in_silence = true;
                self.since_last_heartbeat = Duration::from_nanos(
                    (overshoot.as_nanos() % self.heartbeat_duration.as_nanos()) as u64,
                );
                return SilenceDecision::Heartbeat;
            }
            return if has_frame_to_encode {
                SilenceDecision::Encode
            } else {
                SilenceDecision::Suppress
            };
        }
        self.since_last_heartbeat = self.since_last_heartbeat.saturating_add(elapsed);
        if self.since_last_heartbeat >= self.heartbeat_duration {
            while self.since_last_heartbeat >= self.heartbeat_duration {
                self.since_last_heartbeat = self
                    .since_last_heartbeat
                    .saturating_sub(self.heartbeat_duration);
            }
            SilenceDecision::Heartbeat
        } else {
            SilenceDecision::Suppress
        }
    }
}

/// One clock and one partial frame per open capture. The slice passed to
/// the encoder never spans a published idle heartbeat.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct CaptureFramer {
    samples: Vec<f32>,
    audible_packet: bool,
    last_us: Option<u64>,
    silence: SilenceTracker,
}

#[cfg(any(windows, test))]
impl CaptureFramer {
    pub(super) fn reset(&mut self) {
        self.samples.clear();
        self.audible_packet = false;
        self.last_us = None;
        self.silence.reset();
    }

    pub(super) fn idle(&mut self, now_us: u64) -> bool {
        let last = self.last_us.replace(now_us).unwrap_or(now_us);
        let elapsed = Duration::from_micros(now_us.saturating_sub(last));
        if self.silence.observe_idle(elapsed) != SilenceDecision::Heartbeat {
            return false;
        }
        self.samples.clear();
        self.audible_packet = false;
        true
    }

    pub(super) fn packet(
        &mut self,
        now_us: u64,
        mut pcm: &[f32],
        silent: bool,
        mut emit: impl FnMut(SilenceDecision, &[f32]) -> bool,
    ) {
        self.last_us = Some(now_us);
        while !pcm.is_empty() {
            let count = pcm
                .len()
                .min(AUDIO_FRAME_INTERLEAVED_SAMPLES - self.samples.len());
            self.samples.extend_from_slice(&pcm[..count]);
            self.audible_packet |= !silent;
            pcm = &pcm[count..];
            if self.samples.len() == AUDIO_FRAME_INTERLEAVED_SAMPLES {
                let action = self.silence.observe_frame(
                    &self.samples,
                    !self.audible_packet,
                    Duration::from_millis(AUDIO_FRAME_MS as u64),
                );
                let more = emit(action, &self.samples);
                self.samples.clear();
                self.audible_packet = false;
                if !more {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_heartbeat_cuts_partial_pcm_but_continuous_packets_join() {
        for cut in [false, true] {
            let mut framer = CaptureFramer::default();
            let a = [0.1; 960];
            let b = [0.0; 960];
            framer.packet(0, &a, false, |_, _| unreachable!());
            if cut {
                let beats: Vec<_> = (1..=40).filter(|tick| framer.idle(tick * 25_000)).collect();
                assert_eq!(beats, [20, 30, 40]);
            }
            let mut output = Vec::new();
            framer.packet(if cut { 1_010_000 } else { 10_000 }, &b, true, |_, pcm| {
                output.extend_from_slice(pcm);
                true
            });
            if cut {
                assert!(output.is_empty());
                framer.packet(1_020_000, &a, false, |action, pcm| {
                    assert_eq!(action, SilenceDecision::Encode);
                    output.extend_from_slice(pcm);
                    true
                });
                assert_eq!(output, [b, a].concat());
            } else {
                assert_eq!(output, [a, b].concat());
            }
            framer.packet(2_000_000, &a, false, |_, _| unreachable!());
            framer.reset();
            framer.packet(0, &b, true, |_, _| unreachable!());
        }
    }

    fn constant_frame(left: f32, right: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(AUDIO_FRAME_INTERLEAVED_SAMPLES);
        for _ in 0..AUDIO_FRAME_SAMPLES_PER_CH {
            out.push(left);
            out.push(right);
        }
        out
    }

    #[test]
    fn constants_match_48khz_stereo_20ms_128kbps_contract() {
        assert_eq!(AUDIO_SAMPLE_RATE, 48_000);
        assert_eq!(AUDIO_CHANNELS, 2);
        assert_eq!(AUDIO_FRAME_SAMPLES_PER_CH, 960);
        assert_eq!(AUDIO_FRAME_INTERLEAVED_SAMPLES, 1_920);
        assert_eq!(AUDIO_DEFAULT_BITRATE_BPS, 128_000);
        assert_eq!(AUDIO_FADE_SAMPLES_PER_CH, 240);
        assert_eq!(AUDIO_VOLUME_RAMP_SAMPLES_PER_CH, 240);
        assert_eq!(JITTER_INITIAL_TARGET_SAMPLES_PER_CH, 1_920);
        assert_eq!(JITTER_MAX_TARGET_SAMPLES_PER_CH, 4_800);
        assert_eq!(JITTER_HARD_MAX_SAMPLES_PER_CH, 7_680);
    }

    #[test]
    fn jitter_buffer_primes_to_40ms_and_plays_cleanly() {
        let mut jb = AdaptiveJitterBuffer::new();
        assert_eq!(jb.target_fill_samples_per_ch(), 1_920);
        assert!(jb.is_priming());

        let f1 = constant_frame(0.5, -0.5);
        assert!(jb.push_audio(1, &f1, 20_000).admitted);

        // Only 1 frame (20 ms) buffered -> still priming (outputs silence, no underrun).
        let mut out = vec![9.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Priming);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(jb.stats().underrun_count, 0);

        // Push second frame -> reaches 40 ms target fill -> playback begins cleanly.
        assert!(jb.push_audio(2, &f1, 40_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert!(!jb.is_priming());
        assert_eq!(out[0], 0.5);
        assert_eq!(out[1], -0.5);
        assert_eq!(jb.buffered_samples_per_ch(), 960);
    }

    #[test]
    fn jitter_buffer_adapts_up_to_60_100ms_under_jitter_and_recovers_slowly() {
        let mut jb = AdaptiveJitterBuffer::new();
        let frame = constant_frame(0.25, 0.25);

        // Inject bursty alternating inter-arrival jitter (~40 ms swings).
        let mut t = 0u64;
        for seq in 1..=30u64 {
            let delta = if seq % 2 == 0 { 60_000 } else { 2_000 };
            t += delta;
            jb.push_audio(seq, &frame, t);
            let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
            let _ = jb.pop(&mut out);
        }
        let adapted = jb.target_fill_samples_per_ch();
        assert!(
            (2_880..=4_800).contains(&adapted),
            "expected adaptive target in 60–100 ms (2880..=4800), got {adapted}"
        );

        // Now feed steady 20 ms arrivals and confirm slow recovery back toward 40 ms.
        for seq in 31..=350u64 {
            t += 20_000;
            jb.push_audio(seq, &frame, t);
            let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
            let _ = jb.pop(&mut out);
        }
        assert_eq!(
            jb.target_fill_samples_per_ch(),
            JITTER_INITIAL_TARGET_SAMPLES_PER_CH
        );
    }

    #[test]
    fn jitter_buffer_trims_oldest_frames_above_160ms_with_5ms_crossfade_without_capacity_spike() {
        let mut jb = AdaptiveJitterBuffer::new();
        let initial_cap = jb.samples.capacity();
        // Prime and enter Playing state with frame value 1.0.
        let high = constant_frame(1.0, 1.0);
        let low = constant_frame(-1.0, -1.0);
        jb.push_audio(1, &high, 20_000);
        jb.push_audio(2, &high, 40_000);
        let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[AUDIO_FRAME_INTERLEAVED_SAMPLES - 2], 1.0);

        // Push 10 more frames (1 remaining + 10 = 11 frames = 220 ms > 160 ms cap).
        // First 3 frames in buffer are +1.0 (1 remaining + 2 pushed); remaining 8 are -1.0.
        // Trimming 3 oldest frames jumps directly from +1.0 head to -1.0 head.
        let mut total_trimmed = 0usize;
        for i in 0..10u64 {
            let src = if i < 2 { &high } else { &low };
            let outcome = jb.push_audio(3 + i, src, 60_000 + i * 20_000);
            total_trimmed += outcome.trimmed_samples_per_ch;
            assert!(
                outcome.buffered_samples_per_ch <= JITTER_HARD_MAX_SAMPLES_PER_CH,
                "buffer must never exceed 160 ms cap"
            );
            assert_eq!(
                jb.samples.capacity(),
                initial_cap,
                "deque capacity must not spike past preallocated 160 ms bound"
            );
        }
        assert_eq!(total_trimmed, 3 * AUDIO_FRAME_SAMPLES_PER_CH);
        assert!(jb.stats().overrun_trim_count >= 1);

        // Pop the post-jump frame and verify smooth 5 ms (240-sample) cross-fade
        // from old front (+1.0) to new front (-1.0) without a hard step discontinuity.
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert!(
            (out[0] - 1.0).abs() < 1e-4,
            "start of crossfade should match old head"
        );
        assert!(
            out[240 * AUDIO_CHANNELS] <= -0.99,
            "after 240 samples/ch crossfade should reach new head"
        );
        for i in 1..240 {
            let prev = out[(i - 1) * AUDIO_CHANNELS];
            let curr = out[i * AUDIO_CHANNELS];
            assert!(
                (curr - prev).abs() <= 0.02,
                "unexpected step discontinuity during crossfade at sample {i}: {prev} -> {curr}"
            );
        }

        // Giant single incoming slice (500 ms) must also stay strictly bounded at 160 ms.
        let huge = vec![0.5f32; 24_000 * AUDIO_CHANNELS];
        let outcome = jb.push_audio(100, &huge, 500_000);
        assert_eq!(
            outcome.buffered_samples_per_ch,
            JITTER_HARD_MAX_SAMPLES_PER_CH
        );
        assert_eq!(jb.samples.capacity(), initial_cap);
    }

    #[test]
    fn jitter_buffer_applies_5ms_soft_fade_out_on_underrun_and_5ms_fade_in_on_recovery() {
        let mut jb = AdaptiveJitterBuffer::new();
        let dc = constant_frame(1.0, -1.0);
        jb.push_audio(1, &dc, 20_000);
        jb.push_audio(2, &dc, 40_000);

        // Play both buffered frames cleanly.
        let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);

        // Buffer is now empty -> next pop triggers underrun with 240-sample linear fade-out!
        assert_eq!(jb.pop(&mut out), PopMode::Underrun);
        assert_eq!(jb.stats().underrun_count, 1);
        assert_eq!(
            jb.target_fill_samples_per_ch(),
            3 * AUDIO_FRAME_SAMPLES_PER_CH
        );

        assert!((out[0] - 239.0 / 240.0).abs() < 1e-5);
        assert!((out[1] + 239.0 / 240.0).abs() < 1e-5);
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);
        assert_eq!(out[239 * AUDIO_CHANNELS + 1], 0.0);
        assert!(out[240 * AUDIO_CHANNELS..].iter().all(|&s| s == 0.0));

        // Refill to new 3-frame target fill (60 ms) to trigger recovery with 5 ms fade-in.
        jb.push_audio(3, &dc, 100_000);
        jb.push_audio(4, &dc, 120_000);
        jb.push_audio(5, &dc, 140_000);

        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert!((out[120 * AUDIO_CHANNELS] - 0.5).abs() < 1e-5);
        assert!((out[120 * AUDIO_CHANNELS + 1] + 0.5).abs() < 1e-5);
        assert_eq!(out[240 * AUDIO_CHANNELS], 1.0);
        assert_eq!(out[240 * AUDIO_CHANNELS + 1], -1.0);
    }

    #[test]
    fn jitter_buffer_handles_silent_heartbeats_with_5ms_fades_and_no_underrun() {
        let mut jb = AdaptiveJitterBuffer::new();
        let tone = constant_frame(0.8, -0.8);
        jb.push_audio(1, &tone, 20_000);
        jb.push_audio(2, &tone, 40_000);
        let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);

        // Host enters silence and sends sparse silent heartbeat (samples_per_ch = 0).
        assert!(jb.push_silent_heartbeat(3, 0, 60_000).admitted);
        assert!(jb.is_in_silent_mode());
        assert_eq!(jb.pop(&mut out), PopMode::SilentHeartbeat);
        // First silent pop smoothly fades [0.8, -0.8] -> 0.0 over 240 samples/ch!
        assert!((out[0] - 0.8 * (239.0 / 240.0)).abs() < 1e-5);
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);
        assert!(out[240 * AUDIO_CHANNELS..].iter().all(|&s| s == 0.0));

        for _ in 0..9 {
            assert_eq!(jb.pop(&mut out), PopMode::SilentHeartbeat);
            assert!(out.iter().all(|&s| s == 0.0));
        }
        assert_eq!(jb.stats().underrun_count, 0);
        assert_eq!(
            jb.target_fill_samples_per_ch(),
            JITTER_INITIAL_TARGET_SAMPLES_PER_CH
        );
        assert_eq!(jb.stats().silent_heartbeat_count, 1);

        // Audio resumes 500 ms later -> must NOT treat gap as jitter, and applies 5 ms fade-in!
        jb.push_audio(4, &tone, 560_000);
        jb.push_audio(5, &tone, 580_000);
        assert!(!jb.is_in_silent_mode());
        assert_eq!(
            jb.target_fill_samples_per_ch(),
            JITTER_INITIAL_TARGET_SAMPLES_PER_CH
        );
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[0], 0.0);
        assert!((out[120 * AUDIO_CHANNELS] - 0.4).abs() < 1e-5);
        assert!((out[240 * AUDIO_CHANNELS] - 0.8).abs() < 1e-5);
        assert_eq!(jb.stats().underrun_count, 0);

        // Also test silent heartbeat with non-zero sample count (960) right after active audio.
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert!(jb.push_silent_heartbeat(6, 960, 600_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::SilentHeartbeat);
        assert!((out[0] - 0.8 * (239.0 / 240.0)).abs() < 1e-5);
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);
        assert!(out[240 * AUDIO_CHANNELS..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn jitter_buffer_applies_5ms_fade_across_epoch_jumps() {
        let mut jb = AdaptiveJitterBuffer::new();
        let old_tone = constant_frame(0.8, -0.8);
        let new_tone = constant_frame(-0.6, 0.6);

        jb.push_audio_in_epoch(1, 1, &old_tone, 20_000);
        jb.push_audio_in_epoch(1, 2, &old_tone, 40_000);
        let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[AUDIO_FRAME_INTERLEAVED_SAMPLES - 2], 0.8);

        // Epoch jump from 1 -> 2 clears old queue, primes new epoch, and smoothly fades out.
        assert!(jb.push_audio_in_epoch(2, 1, &new_tone, 60_000).admitted);
        assert_eq!(jb.current_epoch(), 2);
        assert_eq!(jb.pop(&mut out), PopMode::Priming);
        assert!((out[0] - 0.8 * (239.0 / 240.0)).abs() < 1e-5);
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);
        assert!(out[240 * AUDIO_CHANNELS..].iter().all(|&s| s == 0.0));

        // Second frame finishes priming -> new epoch fades in smoothly over 240 samples/ch!
        assert!(jb.push_audio_in_epoch(2, 2, &new_tone, 80_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[0], 0.0);
        assert!((out[120 * AUDIO_CHANNELS] + 0.3).abs() < 1e-5);
        assert!((out[240 * AUDIO_CHANNELS] + 0.6).abs() < 1e-5);
    }

    #[test]
    fn jitter_buffer_rejects_stale_and_duplicate_seq_with_wraparound_and_epoch_scope() {
        let mut jb = AdaptiveJitterBuffer::new();
        let tone = constant_frame(0.5, 0.5);

        // Admit seq u64::MAX - 1 and u64::MAX, then wrap to 0 and 1.
        assert!(
            jb.push_audio_in_epoch(1, u64::MAX - 1, &tone, 20_000)
                .admitted
        );
        assert!(jb.push_audio_in_epoch(1, u64::MAX, &tone, 40_000).admitted);
        assert!(jb.push_audio_in_epoch(1, 0, &tone, 60_000).admitted);
        assert!(jb.push_audio_in_epoch(1, 1, &tone, 80_000).admitted);

        let before = jb.buffered_samples_per_ch();
        // Duplicate seq=1 and stale pre-wrap seq=u64::MAX must be dropped at PCM entry.
        assert!(!jb.push_audio_in_epoch(1, 1, &tone, 100_000).admitted);
        assert!(!jb.push_audio_in_epoch(1, u64::MAX, &tone, 100_000).admitted);
        assert_eq!(jb.buffered_samples_per_ch(), before);

        // Stale heartbeat (seq=0 or seq=1 or epoch=0) must NOT flip active playback into silence!
        assert!(
            !jb.push_silent_heartbeat_in_epoch(1, 0, 960, 100_000)
                .admitted
        );
        assert!(
            !jb.push_silent_heartbeat_in_epoch(1, 1, 960, 100_000)
                .admitted
        );
        assert!(
            !jb.push_silent_heartbeat_in_epoch(0, 999, 960, 100_000)
                .admitted
        );
        assert!(!jb.is_in_silent_mode());
        assert_eq!(jb.stats().dropped_stale_seq_count, 5);

        // Newer heartbeat (seq=2) IS admitted.
        assert!(jb.push_silent_heartbeat_in_epoch(1, 2, 0, 120_000).admitted);
        assert!(jb.is_in_silent_mode());
    }

    #[test]
    fn jitter_buffer_sanitizes_non_finite_and_out_of_range_pcm_at_ingestion() {
        let mut jb = AdaptiveJitterBuffer::new();
        let mut dirty = constant_frame(0.5, -0.5);
        dirty[0] = f32::NAN;
        dirty[1] = f32::INFINITY;
        dirty[2] = f32::NEG_INFINITY;
        dirty[3] = 2.5;
        dirty[4] = -3.0;

        jb.push_audio(1, &dirty, 20_000);
        jb.push_audio(2, &constant_frame(0.25, -0.25), 40_000);

        let mut out = vec![0.0; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert!(
            out.iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
        );
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 1.0);
        assert_eq!(out[4], -1.0);
    }

    #[test]
    fn clock_drift_controller_respects_deadband_sign_interval_scaling_and_non_finite_guard() {
        let mut ctrl = ClockDriftController::new();
        assert_eq!(ctrl.current(), DriftCompensation::NONE);
        assert_eq!(ctrl.compensation_distance(), 48_000);

        // Within ±5 ms (±240 samples/ch) deadband -> returns (0, 0).
        assert_eq!(ctrl.observe(0, 2_000, 1_920), None);
        assert_eq!(ctrl.observe(500_000, 2_100, 1_920), None);
        let comp = ctrl.observe(1_000_000, 2_050, 1_920).unwrap();
        assert_eq!(comp.as_tuple(), (0, 0));
        assert!(!comp.is_active());

        // Over-filled (+600 samples = +12.5 ms) at 1 s -> negative delta in [-144, -48], distance 48_000.
        let mut over = ClockDriftController::new();
        let comp_over = over.evaluate_window(600.0);
        assert_eq!(comp_over.compensation_distance, 48_000);
        assert!(
            (-144..=-48).contains(&comp_over.sample_delta),
            "got {:?}",
            comp_over
        );

        // Non-finite observations must NOT poison EWMA state or current compensation.
        let saved_ewma = over.ewma_error_samples();
        assert_eq!(over.evaluate_window(f64::NAN), comp_over);
        assert_eq!(over.evaluate_window(f64::INFINITY), comp_over);
        assert_eq!(over.evaluate_window(f64::NEG_INFINITY), comp_over);
        assert_eq!(over.ewma_error_samples(), saved_ewma);

        // Extreme over-fill (+10_000 samples) at 1 s -> clamped at -144 (-0.3%).
        assert_eq!(over.evaluate_window(10_000.0).as_tuple(), (-144, 48_000));

        // 2-second interval scales distance to 96_000 and max delta to ±288 (±0.3% of 96_000).
        let mut two_sec = ClockDriftController::with_interval_us(2_000_000);
        assert_eq!(two_sec.compensation_distance(), 96_000);
        let two_sec_min = two_sec.evaluate_window(250.0);
        assert_eq!(two_sec_min.compensation_distance, 96_000);
        assert!((-288..=-96).contains(&two_sec_min.sample_delta));
        assert_eq!(two_sec.evaluate_window(10_000.0).as_tuple(), (-288, 96_000));
        two_sec.reset();
        assert_eq!(two_sec.evaluate_window(-10_000.0).as_tuple(), (288, 96_000));

        // Returning into deadband resets compensation to (0, 0).
        let mut settle = ClockDriftController::new();
        assert!(settle.evaluate_window(500.0).is_active());
        for _ in 0..8 {
            settle.evaluate_window(0.0);
        }
        assert_eq!(settle.current().as_tuple(), (0, 0));
    }

    #[test]
    fn clock_drift_controller_clamps_interval_to_1_to_2_seconds() {
        assert_eq!(
            ClockDriftController::with_interval_us(200_000).sample_interval_us(),
            1_000_000
        );
        assert_eq!(
            ClockDriftController::with_interval_us(1_500_000).sample_interval_us(),
            1_500_000
        );
        assert_eq!(
            ClockDriftController::with_interval_us(1_500_000).compensation_distance(),
            72_000
        );
        assert_eq!(
            ClockDriftController::with_interval_us(5_000_000).sample_interval_us(),
            2_000_000
        );
    }

    #[test]
    fn volume_ramp_uses_perceptual_square_curve_10ms_ramp_and_literal_zero_at_mute() {
        assert_eq!(PlaybackVolume::Muted.perceptual_gain(), 0.0);
        assert_eq!(PlaybackVolume::Percent25.perceptual_gain(), 0.0625);
        assert_eq!(PlaybackVolume::Percent50.perceptual_gain(), 0.25);
        assert_eq!(PlaybackVolume::Percent75.perceptual_gain(), 0.5625);
        assert_eq!(PlaybackVolume::Percent100.perceptual_gain(), 1.0);

        assert_eq!(PlaybackVolume::from_percent(0), PlaybackVolume::Muted);
        assert_eq!(PlaybackVolume::from_percent(25), PlaybackVolume::Percent25);
        assert_eq!(PlaybackVolume::from_percent(50), PlaybackVolume::Percent50);
        assert_eq!(PlaybackVolume::from_percent(75), PlaybackVolume::Percent75);
        assert_eq!(
            PlaybackVolume::from_percent(100),
            PlaybackVolume::Percent100
        );

        let mut ramp = VolumeRamp::new(PlaybackVolume::Percent100);
        ramp.set_volume(PlaybackVolume::Percent50);
        assert!(ramp.is_ramping());

        let mut pcm = constant_frame(1.0, -1.0);
        ramp.apply_interleaved(&mut pcm);
        assert!(!ramp.is_ramping());
        assert_eq!(ramp.current_gain(), 0.25);

        // Verify linear ramp across the first 240 samples/ch (5 ms @ 48 kHz).
        let max_expected_step = (1.0 - 0.25) / 240.0 + 1e-5;
        let mut prev = 1.0f32;
        for i in 0..240 {
            let l = pcm[i * AUDIO_CHANNELS];
            let r = pcm[i * AUDIO_CHANNELS + 1];
            assert!((l + r).abs() < 1e-6, "L and R must receive identical gain");
            assert!(
                (prev - l) <= max_expected_step && l <= prev,
                "non-monotonic or step jump at sample {i}: {prev} -> {l}"
            );
            prev = l;
        }
        // Sample 239 (240th sample) reaches exact target 0.25 and holds steady thereafter.
        assert_eq!(pcm[239 * AUDIO_CHANNELS], 0.25);
        assert_eq!(pcm[959 * AUDIO_CHANNELS], 0.25);
        assert_eq!(pcm[959 * AUDIO_CHANNELS + 1], -0.25);

        // Mid-ramp retargeting (50% -> Muted, interrupted halfway at 120 samples -> 100%).
        ramp.set_volume(PlaybackVolume::Muted);
        let mut half = vec![1.0f32; 120 * AUDIO_CHANNELS];
        ramp.apply_interleaved(&mut half);
        assert!(ramp.is_ramping());
        let mid_gain = ramp.current_gain();
        assert!((mid_gain - 0.125).abs() < 1e-4);

        ramp.set_volume(PlaybackVolume::Percent100);
        let mut full = constant_frame(1.0, 1.0);
        ramp.apply_interleaved(&mut full);
        assert!(!ramp.is_ramping());
        assert_eq!(ramp.current_gain(), 1.0);
        assert!((full[0] - mid_gain).abs() < 0.01);
        assert_eq!(full[239 * AUDIO_CHANNELS], 1.0);

        // Reaching gain == 0.0 writes literal 0.0 even when input contains NaN/Inf.
        ramp.set_volume(PlaybackVolume::Muted);
        let mut poisoned = vec![f32::NAN; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        poisoned[239 * AUDIO_CHANNELS] = f32::INFINITY;
        poisoned[239 * AUDIO_CHANNELS + 1] = f32::NEG_INFINITY;
        ramp.apply_interleaved(&mut poisoned);
        assert_eq!(ramp.current_gain(), 0.0);
        assert!(poisoned.iter().all(|&s| s == 0.0));
        // Steady muted state also writes literal 0.0 on NaN/Inf input.
        let mut steady_poisoned = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0];
        ramp.apply_interleaved(&mut steady_poisoned);
        assert_eq!(steady_poisoned, vec![0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn redundant_begin_epoch_is_noop_and_heartbeat_fades_once_even_from_full_queue() {
        // 1. Redundant / older begin_epoch(epoch) must NOT reopen sequence admission.
        let mut jb = AdaptiveJitterBuffer::new();
        jb.begin_epoch(7);
        assert!(
            jb.push_audio_in_epoch(7, 10, &constant_frame(0.5, 0.5), 0)
                .admitted
        );
        assert!(
            jb.push_audio_in_epoch(7, 11, &constant_frame(0.5, 0.5), 20_000)
                .admitted
        );
        jb.begin_epoch(7);
        jb.begin_epoch(6);
        assert!(
            !jb.push_audio_in_epoch(7, 10, &constant_frame(0.5, 0.5), 40_000)
                .admitted
        );
        assert!(
            !jb.push_silent_heartbeat_in_epoch(7, 11, AUDIO_FRAME_SAMPLES_PER_CH, 40_000)
                .admitted
        );

        // 2. First heartbeat arriving while queue is at target fill still queues a
        //    5 ms fade-out on the next heartbeat once room opens (no hard jump to 0).
        let mut jb_full = AdaptiveJitterBuffer::new();
        jb_full.push_audio_in_epoch(1, 0, &constant_frame(0.8, 0.8), 0);
        jb_full.push_audio_in_epoch(1, 1, &constant_frame(0.8, 0.8), 20_000);
        let mut out = vec![0.0f32; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(jb_full.pop(&mut out), PopMode::Audio);
        // Push one more frame so buffer is back at target_fill (1920 samples/ch).
        jb_full.push_audio_in_epoch(1, 2, &constant_frame(0.8, 0.8), 40_000);
        assert_eq!(
            jb_full.buffered_samples_per_ch(),
            jb_full.target_fill_samples_per_ch()
        );
        // Heartbeat 1 arrives while queue is full (room == 0).
        assert!(
            jb_full
                .push_silent_heartbeat_in_epoch(1, 3, AUDIO_FRAME_SAMPLES_PER_CH, 60_000)
                .admitted
        );
        // Drain 1 frame -> room == 960; Heartbeat 2 must enqueue the 240-sample fade-out.
        assert_eq!(jb_full.pop(&mut out), PopMode::SilentHeartbeat);
        assert!(
            jb_full
                .push_silent_heartbeat_in_epoch(1, 4, AUDIO_FRAME_SAMPLES_PER_CH, 80_000)
                .admitted
        );
        // Next pop drains the remaining audio frame, and the following pop must start
        // with a smooth ramp from 0.8 down to 0.0 (NOT a hard jump to 0.0).
        assert_eq!(jb_full.pop(&mut out), PopMode::SilentHeartbeat);
        assert_eq!(out[out.len() - 2], 0.8);
        assert_eq!(jb_full.pop(&mut out), PopMode::SilentHeartbeat);
        assert!(
            out[0] > 0.7 && out[0] < 0.8,
            "expected smooth fade start after full-queue heartbeat, got {}",
            out[0]
        );
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);

        // 3. New-epoch heartbeat fades out ONCE and NEVER replays fade on the next pop.
        let mut jb_epoch = AdaptiveJitterBuffer::new();
        jb_epoch.push_audio_in_epoch(1, 0, &constant_frame(0.9, 0.9), 0);
        jb_epoch.push_audio_in_epoch(1, 1, &constant_frame(0.9, 0.9), 20_000);
        assert_eq!(jb_epoch.pop(&mut out), PopMode::Audio);
        assert!(
            jb_epoch
                .push_silent_heartbeat_in_epoch(2, 0, AUDIO_FRAME_SAMPLES_PER_CH, 40_000)
                .admitted
        );
        assert_eq!(jb_epoch.pop(&mut out), PopMode::SilentHeartbeat);
        assert!(out[0] > 0.8 && out[0] < 0.9);
        assert_eq!(out[239 * AUDIO_CHANNELS], 0.0);
        assert_eq!(out[out.len() - 2], 0.0);
        // Next pop must stay strictly 0.0 (no replayed fade-out!).
        assert_eq!(jb_epoch.pop(&mut out), PopMode::SilentHeartbeat);
        assert!(
            out.iter().all(|&s| s == 0.0),
            "new-epoch heartbeat replayed fade-out on subsequent pop: first={}",
            out[0]
        );
    }

    #[test]
    fn silence_tracker_enters_at_500ms_heartbeats_every_250ms_and_handles_idle_timeouts() {
        let mut tracker = SilenceTracker::new();
        let silence = vec![0.0_f32; AUDIO_FRAME_INTERLEAVED_SAMPLES];
        let tone = constant_frame(0.1, -0.1);
        let frame_dur = Duration::from_millis(20);

        // 1. First 24 silent 20 ms frames (480 ms) still encode.
        for _ in 0..24 {
            assert_eq!(
                tracker.observe_frame(&silence, true, frame_dur),
                SilenceDecision::Encode
            );
            assert!(!tracker.is_in_silence());
        }
        // 25th silent frame hits exact 500 ms -> enters silence mode and emits heartbeat.
        assert_eq!(
            tracker.observe_frame(&silence, false, frame_dur),
            SilenceDecision::Heartbeat
        );
        assert!(tracker.is_in_silence());

        // 2. Remainder carryover keeps 20 ms packet heartbeat cadence exact (no 260 ms drift):
        //    next heartbeat at +260 ms (remainder 10 ms), then +240 ms (total 500 ms = 2*250 ms!).
        let mut heartbeat_times_ms = Vec::new();
        for step in 1..=25u64 {
            if tracker.observe_frame(&silence, false, frame_dur) == SilenceDecision::Heartbeat {
                heartbeat_times_ms.push(step * 20);
            }
        }
        assert_eq!(heartbeat_times_ms, vec![260, 500]);

        // 3. Audible frame exits silence immediately and restarts clock.
        assert_eq!(
            tracker.observe_frame(&tone, false, frame_dur),
            SilenceDecision::Encode
        );
        assert!(!tracker.is_in_silence());

        // 4. Zero-packet WASAPI idle timeouts advance silence and emit exact 500 ms + 250 ms
        //    heartbeats without any captured PCM frames arriving.
        let mut idle_heartbeats_ms = Vec::new();
        let tick = Duration::from_millis(25);
        for step in 1..=40u64 {
            match tracker.observe_idle(tick) {
                SilenceDecision::Heartbeat => idle_heartbeats_ms.push(step * 25),
                SilenceDecision::Suppress => {}
                SilenceDecision::Encode => panic!("idle timeout must never emit Encode"),
            }
        }
        assert_eq!(idle_heartbeats_ms, vec![500, 750, 1000]);
    }

    #[test]
    fn underrun_silence_heartbeat_drains_and_resumes_with_smooth_fade_in() {
        let mut jb = AdaptiveJitterBuffer::new();
        let tone = constant_frame(0.8, -0.8);
        let mut out = vec![0.0f32; AUDIO_FRAME_INTERLEAVED_SAMPLES];

        // 1. Prime and play two frames, then trigger a real underrun.
        assert!(jb.push_audio_in_epoch(1, 1, &tone, 20_000).admitted);
        assert!(jb.push_audio_in_epoch(1, 2, &tone, 40_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(jb.pop(&mut out), PopMode::Underrun);
        assert_eq!(jb.buffered_samples_per_ch(), 0);
        // Target fill bumped to 60 ms (2880 samples/ch) after underrun.
        assert_eq!(jb.target_fill_samples_per_ch(), 2_880);

        // 2. Host sends multiple silent heartbeats while in Underrun (both with and
        //    without intervening pop calls). Stale zero padding must not build up.
        assert!(
            jb.push_silent_heartbeat_in_epoch(1, 3, AUDIO_FRAME_SAMPLES_PER_CH, 300_000)
                .admitted
        );
        assert!(
            jb.push_silent_heartbeat_in_epoch(1, 4, AUDIO_FRAME_SAMPLES_PER_CH, 550_000)
                .admitted
        );
        assert!(
            jb.push_silent_heartbeat_in_epoch(1, 5, AUDIO_FRAME_SAMPLES_PER_CH, 800_000)
                .admitted
        );
        assert_eq!(jb.buffered_samples_per_ch(), 0);
        assert_eq!(jb.pop(&mut out), PopMode::SilentHeartbeat);
        assert!(out.iter().all(|&s| s == 0.0));

        // 3. Audible audio resumes: must wait for real target fill (3 frames = 60 ms)
        //    rather than immediately playing queued zeros, and fade in smoothly on the
        //    first audible frame (0.0 -> 0.8 over 240 samples/ch).
        assert!(jb.push_audio_in_epoch(1, 6, &tone, 820_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Underrun);
        assert!(jb.push_audio_in_epoch(1, 7, &tone, 840_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Underrun);
        assert!(jb.push_audio_in_epoch(1, 8, &tone, 860_000).admitted);
        assert_eq!(jb.pop(&mut out), PopMode::Audio);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert!((out[120 * AUDIO_CHANNELS] - 0.4).abs() < 1e-4);
        assert!((out[120 * AUDIO_CHANNELS + 1] + 0.4).abs() < 1e-4);
        assert!((out[240 * AUDIO_CHANNELS] - 0.8).abs() < 1e-4);
        assert!((out[240 * AUDIO_CHANNELS + 1] + 0.8).abs() < 1e-4);

        // 4. Priming with queued silence followed immediately by audible PCM (no
        //    intervening pop) must STILL cross-fade the silence->PCM boundary cleanly.
        let mut jb_priming = AdaptiveJitterBuffer::new();
        assert!(
            jb_priming
                .push_silent_heartbeat_in_epoch(1, 1, AUDIO_FRAME_SAMPLES_PER_CH, 20_000)
                .admitted
        );
        assert!(jb_priming.push_audio_in_epoch(1, 2, &tone, 40_000).admitted);
        // First pop drains the 960 leading zeros; second pop enters audible PCM
        // and must ramp smoothly from 0.0 to 0.8 over 240 samples/ch (no step click).
        assert_eq!(jb_priming.pop(&mut out), PopMode::Audio);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(jb_priming.pop(&mut out), PopMode::Audio);
        assert_eq!(out[0], 0.0);
        assert!((out[120 * AUDIO_CHANNELS] - 0.4).abs() < 1e-4);
        assert!((out[240 * AUDIO_CHANNELS] - 0.8).abs() < 1e-4);
    }
}

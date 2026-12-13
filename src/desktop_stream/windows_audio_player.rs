//! Windows viewer live Opus audio decode, adaptive jitter buffer, closed-loop
//! WASAPI-demand drift compensation (`swr_set_compensation`), smooth 5 ms
//! perceptual volume ramp, and WASAPI event-driven render with automatic
//! default-device rebind.
//!
//! Runs on a dedicated OS/MTA thread completely decoupled from video decoding
//! and input forwarding: local audio device/decoder/resampler errors are
//! tracked separately in `PlaybackStatus::audio_playback_error`, attempt
//! bounded recovery, and never alter remote `audio_state` or interrupt video/input.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use miocube_windows_media::{AudioResampler, HwBackend, OpusDecoder, WasapiAudioPlayer};
use tokio_util::sync::CancellationToken;

use super::{
    AudioStreamReceiver, AudioTelemetryBridge, PlaybackStatus, ViewerAudioEvent, ViewerPrefs,
    audio_engine::{
        AUDIO_CHANNELS, AUDIO_FRAME_INTERLEAVED_SAMPLES, AUDIO_FRAME_SAMPLES_PER_CH,
        AUDIO_SAMPLE_RATE, AdaptiveJitterBuffer, ClockDriftController, PlaybackVolume, PopMode,
        SilenceTracker, VolumeRamp,
    },
    audio_session::AudioRenderHandoff,
    clamp_audio_volume_percent,
};
use crate::windows_service::user_bridge::ProxyAudioReceiver;

/// Audio stream receiver abstraction supporting both standalone QUIC sessions
/// and Session 0 User Pipe viewer proxy sessions.
pub(super) enum ViewerAudioSource {
    Direct(AudioStreamReceiver),
    Proxy(ProxyAudioReceiver),
}

impl From<AudioStreamReceiver> for ViewerAudioSource {
    fn from(rx: AudioStreamReceiver) -> Self {
        Self::Direct(rx)
    }
}

impl From<ProxyAudioReceiver> for ViewerAudioSource {
    fn from(rx: ProxyAudioReceiver) -> Self {
        Self::Proxy(rx)
    }
}

impl ViewerAudioSource {
    fn active_epoch(&self) -> u64 {
        match self {
            Self::Direct(rx) => rx.active_epoch(),
            Self::Proxy(rx) => rx.active_epoch(),
        }
    }

    fn host_state(&self) -> crate::desktop_stream_wire::AudioHostState {
        match self {
            Self::Direct(rx) => rx.host_state(),
            Self::Proxy(rx) => rx.host_state(),
        }
    }

    fn host_muted(&self) -> bool {
        match self {
            Self::Direct(rx) => rx.host_muted(),
            Self::Proxy(rx) => rx.host_muted(),
        }
    }

    async fn next_event(&mut self) -> std::io::Result<ViewerAudioEvent> {
        match self {
            Self::Direct(rx) => rx.next_event().await,
            Self::Proxy(rx) => rx.next_event().await,
        }
    }
}

const OUTPUT_FIFO_MAX_SAMPLES: usize = 4 * AUDIO_FRAME_INTERLEAVED_SAMPLES;
const WASAPI_WAIT_TIMEOUT: Duration = Duration::from_millis(10);
const MUTED_IDLE_WAIT: Duration = Duration::from_secs(1);
const RETRY_OPEN_INTERVAL: Duration = Duration::from_secs(2);
const METRICS_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const RENDER_STALL_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 5;

/// Live viewer audio controls shared between the viewer window/prefs
/// loop and the dedicated WASAPI render thread.
#[derive(Clone)]
pub(super) struct ViewerAudioControls {
    enabled: Arc<AtomicBool>,
    volume_percent: Arc<AtomicU8>,
    queue: Arc<Mutex<std::sync::Weak<AudioEventQueue>>>,
}

impl ViewerAudioControls {
    pub(super) fn from_prefs(prefs: ViewerPrefs) -> Self {
        Self {
            queue: Arc::default(),
            enabled: Arc::new(AtomicBool::new(prefs.audio_enabled)),
            volume_percent: Arc::new(AtomicU8::new(clamp_audio_volume_percent(
                prefs.audio_volume_percent,
            ))),
        }
    }

    pub(super) fn apply_prefs(&self, prefs: ViewerPrefs) {
        self.enabled.store(prefs.audio_enabled, Ordering::Release);
        self.volume_percent.store(
            clamp_audio_volume_percent(prefs.audio_volume_percent),
            Ordering::Release,
        );
        if let Some(queue) = self.queue.lock().unwrap().upgrade() {
            queue.wake();
        }
    }

    fn snapshot(&self) -> (bool, u8) {
        (
            self.enabled.load(Ordering::Acquire),
            self.volume_percent.load(Ordering::Acquire),
        )
    }
}

struct AudioEventQueue {
    events: Mutex<AudioRenderHandoff>,
    notify: Condvar,
    control_pending: AtomicBool,
}

impl AudioEventQueue {
    fn new(initial_epoch: u64) -> Self {
        Self {
            events: Mutex::new(AudioRenderHandoff::new(initial_epoch)),
            notify: Condvar::new(),
            control_pending: AtomicBool::new(false),
        }
    }

    fn push(&self, event: ViewerAudioEvent, arrived_at: Instant) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event, arrived_at);
        self.notify.notify_one();
    }

    fn drain_into(&self, out: &mut Vec<(ViewerAudioEvent, Instant)>) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain_into(out);
    }

    fn wait_timeout(&self, timeout: Duration, cancel: &CancellationToken) {
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty()
            && !cancel.is_cancelled()
            && !self.control_pending.swap(false, Ordering::AcqRel)
        {
            let _ = self.notify.wait_timeout(guard, timeout);
        }
    }

    fn wake(&self) {
        // Pair with the cancellation check under the lock before waiting.
        let _guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        self.control_pending.store(true, Ordering::Release);
        self.notify.notify_all();
    }
}

/// Running viewer audio feeder + WASAPI render thread bound to one viewing attempt.
pub(super) struct ViewerAudioWorker {
    cancel: CancellationToken,
    queue: Arc<AudioEventQueue>,
    feeder: Option<tokio::task::JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
}

impl ViewerAudioWorker {
    /// Signals audio teardown immediately without blocking so viewer input can
    /// be released before joining the OS audio render thread.
    pub(super) fn cancel_now(&self) {
        self.cancel.cancel();
        self.queue.wake();
    }

    /// Stops the feeder and joins the WASAPI render thread off the Tokio async
    /// executor so COM/WASAPI cleanup never stalls runtime workers.
    pub(super) async fn stop_async(mut self) {
        self.cancel.cancel();
        self.queue.wake();
        if let Some(feeder) = self.feeder.take() {
            feeder.abort();
        }
        if let Some(handle) = self.render_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for ViewerAudioWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.queue.wake();
        if let Some(feeder) = self.feeder.take() {
            feeder.abort();
        }
        if let Some(handle) = self.render_thread.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

/// Spawns the decoupled viewer audio receiver task and dedicated MTA WASAPI
/// render thread for one desktop stream viewing attempt.
pub(super) fn spawn_viewer_audio(
    backend: Arc<HwBackend>,
    audio_rx: impl Into<ViewerAudioSource>,
    controls: ViewerAudioControls,
    status: PlaybackStatus,
    session_cancel: CancellationToken,
) -> ViewerAudioWorker {
    let mut audio_rx = audio_rx.into();
    let audio_cancel = session_cancel.child_token();
    let initial_epoch = audio_rx.active_epoch();
    let initial_state = audio_rx.host_state();
    let initial_host_muted = audio_rx.host_muted();
    let (enabled, volume_pct) = controls.snapshot();
    status.set_audio_prefs(enabled, volume_pct);
    status.set_audio_state(initial_state, initial_host_muted);
    status.set_audio_playback_error(None);

    let queue = Arc::new(AudioEventQueue::new(initial_epoch));
    *controls.queue.lock().unwrap() = Arc::downgrade(&queue);
    let feeder_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let started_at = Instant::now();

    let thread_queue = queue.clone();
    let thread_cancel = audio_cancel.clone();
    let thread_status = status.clone();
    let thread_feeder_error = feeder_error.clone();
    let render_thread = match thread::Builder::new()
        .name("miocube-audio-viewer".to_owned())
        .spawn(move || {
            run_viewer_audio_thread(
                backend,
                thread_queue,
                controls,
                thread_status,
                thread_feeder_error,
                thread_cancel,
                started_at,
                initial_epoch,
                initial_state.active(),
            );
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            status.set_audio_playback_error(Some(format!("本地音频线程启动失败: {err}")));
            return ViewerAudioWorker {
                cancel: audio_cancel,
                queue,
                feeder: None,
                render_thread: None,
            };
        }
    };

    let feeder_queue = queue.clone();
    let feeder_cancel = audio_cancel.clone();
    let feeder_status = status.clone();
    let feeder = tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                biased;
                _ = feeder_cancel.cancelled() => break,
                res = audio_rx.next_event() => match res {
                    Ok(ev) => ev,
                    Err(err) => {
                        if !feeder_cancel.is_cancelled() {
                            let msg = format!("音频通道中断: {err}");
                            *feeder_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(msg.clone());
                            feeder_status.set_audio_playback_error(Some(msg));
                        }
                        break;
                    }
                },
            };
            feeder_queue.push(event, Instant::now());
        }
        feeder_queue.wake();
    });

    ViewerAudioWorker {
        cancel: audio_cancel,
        queue,
        feeder: Some(feeder),
        render_thread,
    }
}

#[derive(Default)]
struct RenderPipeline {
    decoder: Option<OpusDecoder>,
    resampler: Option<AudioResampler>,
    player: Option<WasapiAudioPlayer>,
    last_error: Option<String>,
}

impl RenderPipeline {
    fn is_ready(&self) -> bool {
        self.decoder.is_some() && self.resampler.is_some() && self.player.is_some()
    }

    fn drop_player(&mut self, reason: String) {
        self.player = None;
        self.last_error = Some(reason);
    }

    fn drop_resampler(&mut self, reason: String) {
        self.resampler = None;
        self.last_error = Some(reason);
    }

    fn drop_decoder(&mut self, reason: String) {
        self.decoder = None;
        self.last_error = Some(reason);
    }

    fn ensure_open(&mut self, backend: &HwBackend) -> bool {
        if self.decoder.is_none() {
            match backend.open_opus_decoder() {
                Ok(decoder) => self.decoder = Some(decoder),
                Err(err) => {
                    self.last_error = Some(format!("Opus 解码器初始化失败: {err}"));
                }
            }
        }
        if self.resampler.is_none() {
            match backend.open_audio_resampler() {
                Ok(resampler) => self.resampler = Some(resampler),
                Err(err) => {
                    self.last_error = Some(format!("重采样器初始化失败: {err}"));
                }
            }
        }
        if self.decoder.is_some() && self.player.is_none() {
            match WasapiAudioPlayer::open() {
                Ok(player) => self.player = Some(player),
                Err(err) => {
                    self.last_error = Some(format!("本地音频输出不可用: {err}"));
                }
            }
        }
        if self.is_ready() {
            self.last_error = None;
            true
        } else {
            false
        }
    }
}

fn buffer_fill_ms(jitter: &AdaptiveJitterBuffer) -> u16 {
    let ms = (jitter.buffered_samples_per_ch() as u64 * 1000) / u64::from(AUDIO_SAMPLE_RATE);
    ms.min(u64::from(u16::MAX)) as u16
}

fn publish_audio_metrics(
    telemetry: &mut AudioTelemetryBridge,
    jitter: &AdaptiveJitterBuffer,
    status: &PlaybackStatus,
    now: Instant,
    non_silent_frames: u64,
) {
    let stats = jitter.stats();
    let kbps = telemetry.bitrate_kbps(now);
    status.update_audio_metrics(
        kbps,
        stats.jitter_ms.round().max(0.0) as u32,
        stats.underrun_count,
    );
    status.update_audio_render_metrics(buffer_fill_ms(jitter), non_silent_frames);
}

fn publish_effective_playback_error(
    status: &PlaybackStatus,
    feeder_error: &Mutex<Option<String>>,
    local_error: Option<&str>,
) {
    let effective = feeder_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .or_else(|| local_error.map(str::to_owned));
    status.set_audio_playback_error(effective);
}

fn run_viewer_audio_thread(
    backend: Arc<HwBackend>,
    queue: Arc<AudioEventQueue>,
    controls: ViewerAudioControls,
    status: PlaybackStatus,
    feeder_error: Arc<Mutex<Option<String>>>,
    cancel: CancellationToken,
    started_at: Instant,
    initial_epoch: u64,
    mut host_active: bool,
) {
    let mut pipeline = RenderPipeline::default();
    publish_effective_playback_error(&status, &feeder_error, pipeline.last_error.as_deref());

    let mut jitter = AdaptiveJitterBuffer::new();
    jitter.begin_epoch(initial_epoch);
    let mut drift = ClockDriftController::new();
    let mut telemetry = AudioTelemetryBridge::new();

    let (init_enabled, init_vol) = controls.snapshot();
    let init_level = PlaybackVolume::from_percent(init_vol);
    let mut volume_ramp = VolumeRamp::new(if init_enabled {
        init_level
    } else {
        PlaybackVolume::Muted
    });
    let mut last_enabled = init_enabled;
    let mut last_vol = init_vol;

    let mut pending = Vec::with_capacity(16);
    let mut pcm_frame = vec![0.0_f32; AUDIO_FRAME_INTERLEAVED_SAMPLES];
    let mut output_fifo: VecDeque<f32> = VecDeque::with_capacity(OUTPUT_FIFO_MAX_SAMPLES);
    let mut write_scratch: Vec<f32> = Vec::with_capacity(AUDIO_FRAME_INTERLEAVED_SAMPLES);
    let mut non_silent_frames: u64 = 0;
    let mut consecutive_decode_errors: u32 = 0;
    let mut decoded = Vec::new();
    let mut rendered = Vec::new();
    let mut last_retry = Instant::now() - RETRY_OPEN_INTERVAL;
    let mut demand = false;
    let mut last_metrics = Instant::now();
    let mut last_render_progress = Instant::now();

    while !cancel.is_cancelled() {
        // 1. Drain incoming network audio events (control + frames).
        pending.clear();
        queue.drain_into(&mut pending);
        let (enabled, vol_pct) = controls.snapshot();
        for (event, arrived_at) in pending.drain(..) {
            if let ViewerAudioEvent::StateChanged { state, .. } = &event {
                if state.viewer_effect(enabled)
                    == crate::desktop_stream_wire::ViewerAudioEffect::Ignore
                {
                    continue;
                }
                host_active = state.active();
            }
            if enabled && host_active && !demand {
                last_retry = Instant::now();
                pipeline.ensure_open(&backend);
                publish_effective_playback_error(
                    &status,
                    &feeder_error,
                    pipeline.last_error.as_deref(),
                );
                demand = true;
                last_render_progress = Instant::now();
            }
            if let ViewerAudioEvent::Frame { audio_epoch, frame } = &event
                && frame.is_discontinuity()
            {
                jitter = AdaptiveJitterBuffer::new();
                jitter.begin_epoch(*audio_epoch);
                if let Some(decoder) = pipeline.decoder.as_mut() {
                    decoder.reset();
                }
                drift.reset();
                output_fifo.clear();
            }
            let arrival_us = arrived_at.duration_since(started_at).as_micros() as u64;
            if matches!(event, ViewerAudioEvent::EpochReset { .. }) {
                if let Some(decoder) = pipeline.decoder.as_mut() {
                    decoder.reset();
                }
                drift.reset();
                output_fifo.clear();
            }
            let mut decode_err: Option<String> = None;
            // Always pass `&status` so remote `audio_state`, `host_muted`, and
            // network bitrate/jitter telemetry remain truthful even when local
            // viewer audio playback is degraded.
            telemetry.ingest_pcm(&event, &mut jitter, arrival_us, Some(&status), |payload| {
                if !enabled || !host_active {
                    return None;
                }
                let dec = pipeline.decoder.as_mut()?;
                match dec.decode_into(payload, &mut decoded) {
                    Ok(()) => {
                        consecutive_decode_errors = 0;
                        Some(decoded.as_slice())
                    }
                    Err(err) => {
                        consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                        if consecutive_decode_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                            decode_err = Some(format!("Opus 解码异常: {err}"));
                        }
                        None
                    }
                }
            });
            if let Some(err_msg) = decode_err {
                pipeline.drop_decoder(err_msg);
                publish_effective_playback_error(
                    &status,
                    &feeder_error,
                    pipeline.last_error.as_deref(),
                );
                consecutive_decode_errors = 0;
                last_retry = Instant::now();
            }
        }

        // 2. Apply live viewer mute/volume controls via smooth 5 ms gain ramp.
        let enabled = enabled && host_active;
        if enabled != last_enabled || vol_pct != last_vol {
            last_enabled = enabled;
            last_vol = vol_pct;
            volume_ramp.set_level_and_muted(PlaybackVolume::from_percent(vol_pct), !enabled);
            if !enabled {
                drift.reset();
            }
        }

        if !enabled && (!pipeline.is_ready() || !volume_ramp.is_ramping()) {
            if demand {
                pipeline = RenderPipeline::default();
                demand = false;
                last_retry = Instant::now() - RETRY_OPEN_INTERVAL;
                drift.reset();
                output_fifo.clear();
                jitter = AdaptiveJitterBuffer::new();
            }
            queue.wait_timeout(MUTED_IDLE_WAIT, &cancel);
            continue;
        }
        // 3. If any local playback component is degraded, retry periodically
        //    without mutating remote `audio_state` or clearing a terminal feeder error.
        if !pipeline.is_ready() {
            if last_retry.elapsed() >= RETRY_OPEN_INTERVAL {
                last_retry = Instant::now();
                demand = true;
                if pipeline.ensure_open(&backend) {
                    output_fifo.clear();
                    drift.reset();
                    last_render_progress = Instant::now();
                }
                publish_effective_playback_error(
                    &status,
                    &feeder_error,
                    pipeline.last_error.as_deref(),
                );
            }
            if last_metrics.elapsed() >= METRICS_REFRESH_INTERVAL {
                last_metrics = Instant::now();
                publish_audio_metrics(
                    &mut telemetry,
                    &jitter,
                    &status,
                    last_metrics,
                    non_silent_frames,
                );
            }
            if !pipeline.is_ready() {
                queue.wait_timeout(
                    RETRY_OPEN_INTERVAL.saturating_sub(last_retry.elapsed()),
                    &cancel,
                );
                continue;
            }
        }

        // 5. Closed-loop WASAPI-demand rendering: wait for actual WASAPI render
        //    buffer space rather than sleeping on a fixed 20 ms timer.
        let available_frames = {
            let player = pipeline.player.as_mut().expect("pipeline ready");
            match player.wait_available_frames(WASAPI_WAIT_TIMEOUT) {
                Ok(frames) => frames,
                Err(err) => {
                    let msg = format!("本地音频输出中断: {err}");
                    pipeline.drop_player(msg);
                    output_fifo.clear();
                    drift.reset();
                    last_retry = Instant::now();
                    publish_effective_playback_error(
                        &status,
                        &feeder_error,
                        pipeline.last_error.as_deref(),
                    );
                    continue;
                }
            }
        };

        if available_frames == 0 {
            if last_render_progress.elapsed() >= RENDER_STALL_TIMEOUT {
                pipeline.drop_player("本地音频输出卡滞，正在重连".to_owned());
                output_fifo.clear();
                drift.reset();
                last_retry = Instant::now();
                last_render_progress = Instant::now();
                publish_effective_playback_error(
                    &status,
                    &feeder_error,
                    pipeline.last_error.as_deref(),
                );
                continue;
            }
            if last_metrics.elapsed() >= METRICS_REFRESH_INTERVAL {
                last_metrics = Instant::now();
                publish_audio_metrics(
                    &mut telemetry,
                    &jitter,
                    &status,
                    last_metrics,
                    non_silent_frames,
                );
            }
            continue;
        }

        let target_frames = available_frames.min(AUDIO_FRAME_SAMPLES_PER_CH);
        let need_samples = target_frames * AUDIO_CHANNELS;
        let mut hit_underrun = false;
        let mut resampler_failed: Option<String> = None;

        while output_fifo.len() < need_samples {
            let pop_mode = jitter.pop(&mut pcm_frame);
            if pop_mode == PopMode::Underrun {
                hit_underrun = true;
            }

            let now_us = started_at.elapsed().as_micros() as u64;
            if let (Some(comp), Some(resampler)) = (
                drift.observe(
                    now_us,
                    jitter.buffered_samples_per_ch(),
                    jitter.target_fill_samples_per_ch(),
                ),
                pipeline.resampler.as_mut(),
            ) && let Err(err) =
                resampler.set_compensation(comp.sample_delta, comp.compensation_distance)
            {
                resampler_failed = Some(format!("时钟漂移补偿失败: {err}"));
                break;
            }

            match pipeline.resampler.as_mut() {
                Some(resampler) => match resampler.process_into(&pcm_frame, &mut rendered) {
                    Ok(()) => {}
                    Err(err) => {
                        resampler_failed = Some(format!("音频重采样失败: {err}"));
                        break;
                    }
                },
                None => {
                    resampler_failed = Some("音频重采样器未就绪".to_owned());
                    break;
                }
            };

            if rendered.is_empty() {
                // Defensive guard against infinite loop if a resampler ever buffers
                // an initial priming chunk without producing output.
                break;
            }

            volume_ramp.apply_interleaved(&mut rendered);
            output_fifo.extend(rendered.iter().copied());

            while output_fifo.len() > OUTPUT_FIFO_MAX_SAMPLES {
                let overflow = output_fifo.len() - OUTPUT_FIFO_MAX_SAMPLES;
                let drop_samples = overflow - (overflow % AUDIO_CHANNELS);
                if drop_samples == 0 {
                    break;
                }
                output_fifo.drain(..drop_samples);
            }
        }

        if let Some(msg) = resampler_failed {
            pipeline.drop_resampler(msg);
            output_fifo.clear();
            drift.reset();
            last_retry = Instant::now();
            publish_effective_playback_error(
                &status,
                &feeder_error,
                pipeline.last_error.as_deref(),
            );
            continue;
        }

        let writable = need_samples.min(output_fifo.len());
        let writable = writable - (writable % AUDIO_CHANNELS);
        if writable > 0 {
            write_scratch.clear();
            write_scratch.extend(output_fifo.drain(..writable));
            if let Some(player) = pipeline.player.as_mut() {
                match player.write_pcm(&write_scratch) {
                    Ok(()) => {
                        last_render_progress = Instant::now();
                        if !SilenceTracker::is_frame_silent(&write_scratch, false) {
                            non_silent_frames = non_silent_frames.saturating_add(1);
                        }
                    }
                    Err(err) => {
                        let msg = format!("本地音频写入失败: {err}");
                        pipeline.drop_player(msg);
                        output_fifo.clear();
                        drift.reset();
                        last_retry = Instant::now();
                        publish_effective_playback_error(
                            &status,
                            &feeder_error,
                            pipeline.last_error.as_deref(),
                        );
                        continue;
                    }
                }
            }
        }

        if hit_underrun || last_metrics.elapsed() >= METRICS_REFRESH_INTERVAL {
            last_metrics = Instant::now();
            publish_audio_metrics(
                &mut telemetry,
                &jitter,
                &status,
                last_metrics,
                non_silent_frames,
            );
        }
    }
}

//! Windows host live system-audio capture, Opus encoding, silence suppression,
//! auto-mute management, default-device hot-switch, and crash startup recovery.
//!
//! Runs on a dedicated OS thread so COM MTA (`ComMtaGuard`) is guaranteed even
//! when callers (such as NSH Win32 UI) run on an STA thread. Startup is
//! completely non-blocking for video/input: audio initializes asynchronously
//! and publishes [`AudioHostState`] as soon as WASAPI + Opus are ready. Any
//! audio failure or missing output device degrades audio cleanly to
//! [`AudioHostState::Unavailable`] and never blocks or tears down video/input.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use miocube_windows_media::{
    AudioCaptureMode, AudioMuteRestoreStore, HostAudioMuteController, HwBackend, OpusEncoder,
    WasapiLoopbackCapture, Win32MuteEndpoint, audio_mute_store::SpeakerSession,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{
    AudioFrame, AudioHostState, AudioResetReason, AudioStreamSender,
    audio_engine::{
        AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_INTERLEAVED_SAMPLES, AUDIO_FRAME_MS,
        AUDIO_FRAME_SAMPLES_PER_CH, SilenceDecision, SilenceTracker,
    },
    viewer_prefs::ViewerPrefsStore,
};

/// Host Opus target bitrate (48 kHz stereo, 20 ms low-delay frames, 128 kbps per spec).
pub const HOST_AUDIO_OPUS_BITRATE_BPS: u32 = AUDIO_DEFAULT_BITRATE_BPS;
pub(super) const CAPTURE_KIND: super::AudioCaptureKind = super::AudioCaptureKind::WindowsLoopback;

const CAPTURE_WAIT_TIMEOUT: Duration = Duration::from_millis(25);
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(200);
const RETRY_OPEN_INTERVAL: Duration = Duration::from_secs(2);
const DEGRADED_SLEEP: Duration = Duration::from_millis(50);
const MAX_CONSECUTIVE_ENCODE_ERRORS: u32 = 8;

/// Startup recovery: unmutes any default render endpoint left muted by a prior
/// crashed MioCube host session, then clears the persisted restore record.
///
/// Always executes COM/CoreAudio calls on a dedicated MTA thread so callers on
/// a Win32 STA UI thread never hit `RPC_E_CHANGED_MODE`.
pub fn recover_host_audio_mute(directory: &Path) -> io::Result<bool> {
    let dir = directory.to_path_buf();
    let handle = thread::Builder::new()
        .name("miocube-audio-mute-recover".to_owned())
        .spawn(move || {
            let mut controller =
                HostAudioMuteController::new(Win32MuteEndpoint, AudioMuteRestoreStore::in_dir(dir));
            controller
                .recover()
                .map(|restored| restored.is_some())
                .map_err(io::Error::other)
        })?;
    handle
        .join()
        .map_err(|_| io::Error::other("host audio mute recovery thread panicked"))?
}

/// Sink receiving captured Opus frames, host audio state changes, and epoch
/// resets from the dedicated MTA audio worker thread.
pub(crate) trait AudioHostSink: Send + 'static {
    fn is_enabled(&self) -> bool;
    fn enqueue_audio(&self, frame: AudioFrame);
    fn publish_host_state(
        &mut self,
        rt_handle: &tokio::runtime::Handle,
        state: AudioHostState,
        host_muted: bool,
    );
    fn publish_reset_epoch(&mut self, rt_handle: &tokio::runtime::Handle, reason: AudioResetReason);
}

impl AudioHostSink for AudioStreamSender {
    fn is_enabled(&self) -> bool {
        AudioStreamSender::is_enabled(self)
    }

    fn enqueue_audio(&self, frame: AudioFrame) {
        let _ = self.enqueue_realtime_at(frame, Instant::now());
    }

    fn publish_host_state(
        &mut self,
        rt_handle: &tokio::runtime::Handle,
        state: AudioHostState,
        host_muted: bool,
    ) {
        let _ = rt_handle.block_on(AudioStreamSender::update_host_state(
            self, state, host_muted,
        ));
    }

    fn publish_reset_epoch(
        &mut self,
        rt_handle: &tokio::runtime::Handle,
        reason: AudioResetReason,
    ) {
        let _ = rt_handle.block_on(AudioStreamSender::reset_epoch(self, reason));
    }
}

/// Running host audio worker bound to one desktop stream session.
pub(crate) struct HostAudioWorker {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl HostAudioWorker {
    /// Signals cancellation without blocking so callers can release host input
    /// immediately before joining the audio thread off the async executor.
    pub(crate) fn cancel_now(&self) {
        self.cancel.cancel();
    }

    /// Join off the async executor so speaker restoration cannot stall Tokio.
    pub(crate) async fn stop_async(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for HostAudioWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawns the dedicated MTA audio capture/encode/auto-mute worker for one host
/// session WITHOUT blocking video or input startup.
///
/// The session starts immediately with provisional `AudioHostState::Unavailable`,
/// and the MTA thread pushes `HostControl::AudioState` as soon as WASAPI + Opus
/// initialization finishes.
pub(super) fn start_host_audio(
    backend: Arc<HwBackend>,
    data_dir: PathBuf,
    host_mute_rx: Option<watch::Receiver<bool>>,
    exclude_pid_rx: Option<watch::Receiver<Option<u32>>>,
    audio_sender: AudioStreamSender,
    session_cancel: CancellationToken,
) -> HostAudioWorker {
    start_host_audio_with_sink(
        backend,
        data_dir,
        host_mute_rx,
        exclude_pid_rx,
        audio_sender,
        session_cancel,
    )
}

/// Spawns the dedicated MTA audio worker feeding any [`AudioHostSink`] (used
/// by both standalone `AudioStreamSender` and Session N Desktop Agent IPC).
pub(crate) fn start_host_audio_with_sink<S: AudioHostSink>(
    backend: Arc<HwBackend>,
    data_dir: PathBuf,
    host_mute_rx: Option<watch::Receiver<bool>>,
    exclude_pid_rx: Option<watch::Receiver<Option<u32>>>,
    audio_sink: S,
    session_cancel: CancellationToken,
) -> HostAudioWorker {
    let audio_cancel = session_cancel.child_token();
    let rt_handle = tokio::runtime::Handle::current();

    let thread_cancel = audio_cancel.clone();
    let handle = thread::Builder::new()
        .name("miocube-audio-host".to_owned())
        .spawn(move || {
            run_host_audio_thread(
                backend,
                data_dir,
                host_mute_rx,
                exclude_pid_rx,
                audio_sink,
                thread_cancel,
                rt_handle,
            );
        })
        .ok();

    HostAudioWorker {
        cancel: audio_cancel,
        handle,
    }
}

struct OpenedAudioPipeline {
    encoder: OpusEncoder,
    capture: WasapiLoopbackCapture,
}

#[derive(PartialEq)]
struct CaptureBinding {
    device_id: Option<String>,
    exclude_pid: Option<u32>,
}

fn read_host_mute_pref(rx: Option<&watch::Receiver<bool>>, data_dir: &Path) -> bool {
    if let Some(rx) = rx {
        return *rx.borrow();
    }
    ViewerPrefsStore::open(data_dir.to_path_buf())
        .current()
        .host_mute_enabled
}

fn open_capture_and_encoder(
    backend: &HwBackend,
    exclude_pid: Option<u32>,
) -> Option<OpenedAudioPipeline> {
    let capture = WasapiLoopbackCapture::open_excluding_pid(exclude_pid).ok()?;
    let encoder = backend
        .open_opus_encoder(HOST_AUDIO_OPUS_BITRATE_BPS)
        .ok()?;
    Some(OpenedAudioPipeline { encoder, capture })
}

fn run_host_audio_thread<S: AudioHostSink>(
    backend: Arc<HwBackend>,
    data_dir: PathBuf,
    host_mute_rx: Option<watch::Receiver<bool>>,
    exclude_pid_rx: Option<watch::Receiver<Option<u32>>>,
    mut audio_sender: S,
    cancel: CancellationToken,
    rt_handle: tokio::runtime::Handle,
) {
    let mut mute_ctrl =
        HostAudioMuteController::new(Win32MuteEndpoint, AudioMuteRestoreStore::in_dir(&data_dir));
    let mut pipeline = None;
    let mut binding: Option<CaptureBinding> = None;
    let mut device_invalidated = false;
    let mut last_published = (AudioHostState::Unavailable, false);

    let mut pcm_accum: Vec<f32> = Vec::with_capacity(AUDIO_FRAME_INTERLEAVED_SAMPLES * 4);
    let mut accum_all_silent = true;
    let mut silence_tracker = SilenceTracker::new();
    let mut seq: u32 = 0;
    let mut pts_samples: i64 = 0;
    let started_at = Instant::now();
    let mut last_idle_tick = Instant::now();
    let mut packet = miocube_windows_media::CapturedAudioPacket {
        pcm_f32: Vec::new(),
        silent: false,
        capture_us: 0,
    };
    let mut device_events = Win32MuteEndpoint::watch_default_render_device().ok();
    let mut next_pref_read = started_at;
    let mut mute_enabled = false;
    let mut next_device_probe = started_at;
    let mut default_device = None;
    let mut next_control_poll = started_at;
    let mut next_open = started_at;
    let mut was_viewer_enabled = audio_sender.is_enabled();
    let mut consecutive_encode_errors: u32 = 0;
    let frame_duration = Duration::from_millis(AUDIO_FRAME_MS as u64);

    while !cancel.is_cancelled() {
        let now = Instant::now();
        if let Some(wait) = device_events.as_mut() {
            match wait(Duration::ZERO) {
                Ok(true) => {
                    next_device_probe = now;
                    next_control_poll = now;
                }
                Ok(false) => {}
                Err(_) => {
                    device_events = None;
                    next_device_probe = now;
                }
            }
        }
        if now >= next_control_poll {
            if host_mute_rx.is_some() || now >= next_pref_read {
                mute_enabled = read_host_mute_pref(host_mute_rx.as_ref(), &data_dir);
                next_pref_read = now + Duration::from_secs(2);
            }
            let needed = audio_sender.is_enabled() || mute_enabled;
            if now >= next_device_probe || device_invalidated {
                default_device = Win32MuteEndpoint::default_render_device_id().ok().flatten();
                next_device_probe = now
                    + if device_events.is_some() {
                        Duration::from_secs(5)
                    } else {
                        CONTROL_POLL_INTERVAL
                    };
            }
            let observed = CaptureBinding {
                device_id: default_device.clone(),
                exclude_pid: exclude_pid_rx.as_ref().and_then(|rx| *rx.borrow()),
            };
            let changed =
                device_invalidated || binding.as_ref().is_some_and(|old| old != &observed);
            let device_id = if !needed {
                drop(pipeline.take());
                binding = None;
                next_open = now;
                observed.device_id
            } else if changed || (pipeline.is_none() && now >= next_open) {
                drop(pipeline.take());
                pcm_accum.clear();
                accum_all_silent = true;
                silence_tracker.reset();
                consecutive_encode_errors = 0;
                pipeline = open_capture_and_encoder(&backend, observed.exclude_pid);
                binding = Some(observed);
                device_invalidated = false;
                last_idle_tick = Instant::now();
                next_open = last_idle_tick + RETRY_OPEN_INTERVAL;
                // WASAPI activation can outlast a default-device change. Keep
                // the opening binding for hot-switch detection, but never mute
                // an endpoint based on the pre-open observation.
                default_device = Win32MuteEndpoint::default_render_device_id().ok().flatten();
                default_device.clone()
            } else {
                observed.device_id
            };

            // Reconcile after opening: the actual capture mode, not the previous
            // pipeline or the viewer's audio toggle, determines mute eligibility.
            let capture_mode = pipeline.as_ref().map(|p| p.capture.mode());
            if cancel.is_cancelled() {
                break;
            }
            let _ = mute_ctrl.reconcile(SpeakerSession::Viewing {
                device_id,
                capture_mode,
                mute_enabled,
            });
            next_control_poll = Instant::now() + CONTROL_POLL_INTERVAL;
            if let Some(retry) = mute_ctrl.acquisition_retry_at() {
                next_control_poll = next_control_poll.min(retry);
            }

            let state = match capture_mode {
                Some(AudioCaptureMode::ProcessLoopback) => AudioHostState::ProcessLoopback,
                Some(AudioCaptureMode::EndpointLoopback) => AudioHostState::EndpointLoopbackNoMute,
                None => AudioHostState::Unavailable,
            };
            if changed && pipeline.is_some() {
                audio_sender.publish_reset_epoch(&rt_handle, AudioResetReason::DeviceChanged);
            }
            let host_muted = mute_ctrl.is_muted_by_miocube();
            if (state, host_muted) != last_published {
                audio_sender.publish_host_state(&rt_handle, state, host_muted);
                last_published = (state, host_muted);
            }
        }

        let Some(OpenedAudioPipeline {
            capture: cap,
            encoder: enc,
        }) = pipeline.as_mut()
        else {
            let wait = next_control_poll.saturating_duration_since(Instant::now());
            if let Some(notify) = device_events.as_mut() {
                match notify(wait) {
                    Ok(true) => {
                        next_device_probe = Instant::now();
                        next_control_poll = next_device_probe;
                    }
                    Ok(false) => {}
                    Err(_) => device_events = None,
                }
            } else {
                thread::sleep(wait);
            }
            continue;
        };

        if !audio_sender.is_enabled() {
            was_viewer_enabled = false;
            if let Err(err) = cap.drain_pending() {
                device_invalidated = err.is_device_invalidated();
                pipeline = None;
                next_control_poll = Instant::now();
            }
            thread::sleep(DEGRADED_SLEEP);
            continue;
        }
        match cap.capture_next_into(CAPTURE_WAIT_TIMEOUT, &mut packet) {
            Ok(true) => {
                last_idle_tick = Instant::now();
                let viewer_enabled = audio_sender.is_enabled();
                if !viewer_enabled {
                    // Viewer paused audio: never touch host speaker mute, just drop
                    // captured samples and reset framing state cleanly.
                    if was_viewer_enabled {
                        pcm_accum.clear();
                        accum_all_silent = true;
                        silence_tracker.reset();
                        was_viewer_enabled = false;
                    }
                    continue;
                }
                if !was_viewer_enabled {
                    pcm_accum.clear();
                    accum_all_silent = true;
                    silence_tracker.reset();
                    was_viewer_enabled = true;
                }

                accum_all_silent &= packet.silent;
                pcm_accum.extend_from_slice(&packet.pcm_f32);

                let mut encode_degraded = false;
                let mut consumed = 0;
                while pcm_accum.len() - consumed >= AUDIO_FRAME_INTERLEAVED_SAMPLES {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let chunk = &pcm_accum[consumed..consumed + AUDIO_FRAME_INTERLEAVED_SAMPLES];
                    consumed += AUDIO_FRAME_INTERLEAVED_SAMPLES;
                    let chunk_silent = accum_all_silent;
                    if consumed == pcm_accum.len() {
                        accum_all_silent = true;
                    } else {
                        accum_all_silent = packet.silent;
                    }

                    let ts_us = started_at.elapsed().as_micros() as u64;
                    match silence_tracker.observe_frame(chunk, chunk_silent, frame_duration) {
                        SilenceDecision::Encode => match enc.encode(chunk, pts_samples) {
                            Ok(packets) => {
                                consecutive_encode_errors = 0;
                                for encoded in packets {
                                    if encoded.data.is_empty() {
                                        continue;
                                    }
                                    let frame = AudioFrame::opus(seq, ts_us, encoded.data);
                                    seq = seq.wrapping_add(1);
                                    audio_sender.enqueue_audio(frame);
                                }
                            }
                            Err(_) => {
                                consecutive_encode_errors =
                                    consecutive_encode_errors.saturating_add(1);
                                if consecutive_encode_errors >= MAX_CONSECUTIVE_ENCODE_ERRORS {
                                    encode_degraded = true;
                                    break;
                                }
                            }
                        },
                        SilenceDecision::Heartbeat => {
                            let frame = AudioFrame::silence_heartbeat(seq, ts_us);
                            seq = seq.wrapping_add(1);
                            audio_sender.enqueue_audio(frame);
                        }
                        SilenceDecision::Suppress => {}
                    }
                    pts_samples = pts_samples.saturating_add(AUDIO_FRAME_SAMPLES_PER_CH as i64);
                }
                pcm_accum.drain(..consumed);
                if !encode_degraded {
                    continue;
                }
            }
            Ok(false) => {
                // WASAPI loopback yields 0 packets while the endpoint is completely
                // idle/silent. Advance monotonic elapsed silence so the viewer
                // receives `AUDIO_FLAG_SILENCE_HEARTBEAT` every 250 ms without
                // treating idle silence as packet loss / underrun.
                let elapsed = last_idle_tick.elapsed();
                last_idle_tick = Instant::now();
                let viewer_enabled = audio_sender.is_enabled();
                if !viewer_enabled {
                    if was_viewer_enabled {
                        pcm_accum.clear();
                        accum_all_silent = true;
                        silence_tracker.reset();
                        was_viewer_enabled = false;
                    }
                    continue;
                }
                if !was_viewer_enabled {
                    pcm_accum.clear();
                    accum_all_silent = true;
                    silence_tracker.reset();
                    was_viewer_enabled = true;
                }
                if silence_tracker.observe_idle(elapsed) == SilenceDecision::Heartbeat {
                    let ts_us = started_at.elapsed().as_micros() as u64;
                    let frame = AudioFrame::silence_heartbeat(seq, ts_us);
                    seq = seq.wrapping_add(1);
                    audio_sender.enqueue_audio(frame);
                }
                continue;
            }
            Err(err) => device_invalidated = err.is_device_invalidated(),
        }

        // Reconcile immediately on capture/encoder failure. Invalidation
        // reopens on that same control pass; other failures use the backoff.
        drop(pipeline.take());
        next_control_poll = Instant::now();
        next_open = next_control_poll + RETRY_OPEN_INTERVAL;
    }

    drop(pipeline);
    let _ = mute_ctrl.reconcile(SpeakerSession::Disconnected);
}

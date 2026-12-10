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
    WasapiLoopbackCapture, Win32MuteEndpoint,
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
    fn publish_reset_epoch(
        &mut self,
        rt_handle: &tokio::runtime::Handle,
        reason: AudioResetReason,
    );
}

impl AudioHostSink for AudioStreamSender {
    fn is_enabled(&self) -> bool {
        AudioStreamSender::is_enabled(self)
    }

    fn enqueue_audio(&self, frame: AudioFrame) {
        let _ = AudioStreamSender::enqueue_frame(self, frame);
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

    /// Cancels and joins the audio OS thread on a blocking thread pool worker
    /// so `HostAudioMuteController::Drop` restores host speaker mute without
    /// ever stalling the Tokio async executor.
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
    capture: Option<WasapiLoopbackCapture>,
    encoder: Option<OpusEncoder>,
    state: AudioHostState,
    host_muted: bool,
    default_device_id: Option<String>,
    pending_restore: bool,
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
    mute_ctrl: &mut HostAudioMuteController<Win32MuteEndpoint>,
    host_mute_enabled: bool,
    exclude_pid: Option<u32>,
) -> OpenedAudioPipeline {
    let default_device_id = Win32MuteEndpoint::default_render_device_id()
        .ok()
        .flatten();

    let capture = match WasapiLoopbackCapture::open_excluding_pid(exclude_pid) {
        Ok(capture) => capture,
        Err(_) => {
            let pending_restore = mute_ctrl.restore().is_err();
            return OpenedAudioPipeline {
                capture: None,
                encoder: None,
                state: AudioHostState::Unavailable,
                host_muted: mute_ctrl.is_muted_by_miocube(),
                default_device_id,
                pending_restore,
            };
        }
    };

    let encoder = match backend.open_opus_encoder(HOST_AUDIO_OPUS_BITRATE_BPS) {
        Ok(encoder) => encoder,
        Err(_) => {
            drop(capture);
            let pending_restore = mute_ctrl.restore().is_err();
            return OpenedAudioPipeline {
                capture: None,
                encoder: None,
                state: AudioHostState::Unavailable,
                host_muted: mute_ctrl.is_muted_by_miocube(),
                default_device_id,
                pending_restore,
            };
        }
    };

    let mut pending_restore = false;
    let (state, host_muted) = match capture.mode() {
        AudioCaptureMode::ProcessLoopback => {
            if host_mute_enabled {
                if mute_ctrl.engage().is_err() {
                    // If `engage()` failed (for example while attempting to recover
                    // an unresolved crash record on disk), keep retrying recovery.
                    pending_restore = true;
                }
            } else if mute_ctrl.restore().is_err() {
                pending_restore = true;
            }
            (
                AudioHostState::ProcessLoopback,
                mute_ctrl.is_muted_by_miocube(),
            )
        }
        AudioCaptureMode::EndpointLoopback => {
            // Never mute host speakers in legacy EndpointLoopback mode because
            // master mute also silences endpoint loopback capture.
            if mute_ctrl.restore().is_err() {
                pending_restore = true;
            }
            (
                AudioHostState::EndpointLoopbackNoMute,
                mute_ctrl.is_muted_by_miocube(),
            )
        }
    };

    OpenedAudioPipeline {
        capture: Some(capture),
        encoder: Some(encoder),
        state,
        host_muted,
        default_device_id,
        pending_restore,
    }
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
    let mut host_mute_enabled = read_host_mute_pref(host_mute_rx.as_ref(), &data_dir);
    let mut active_exclude_pid = exclude_pid_rx.as_ref().and_then(|rx| *rx.borrow());

    let OpenedAudioPipeline {
        mut capture,
        mut encoder,
        mut state,
        mut host_muted,
        mut default_device_id,
        mut pending_restore,
    } = open_capture_and_encoder(
        &backend,
        &mut mute_ctrl,
        host_mute_enabled,
        active_exclude_pid,
    );

    // Session began with provisional `(Unavailable, false)`. Publish the real
    // state immediately (once `HostReady` has been sent, `update_host_state`
    // waits cleanly on `ready_rx` and emits `HostControl::AudioState`).
    let mut last_published = (AudioHostState::Unavailable, false);
    if !cancel.is_cancelled() && (state, host_muted) != last_published {
        audio_sender.publish_host_state(&rt_handle, state, host_muted);
        last_published = (state, host_muted);
    }

    let mut pcm_accum: Vec<f32> = Vec::with_capacity(AUDIO_FRAME_INTERLEAVED_SAMPLES * 4);
    let mut accum_all_silent = true;
    let mut silence_tracker = SilenceTracker::new();
    let mut seq: u32 = 0;
    let mut pts_samples: i64 = 0;
    let started_at = Instant::now();
    let mut last_idle_tick = Instant::now();
    let mut last_control_poll = Instant::now();
    let mut last_retry_at = Instant::now();
    let mut was_viewer_enabled = audio_sender.is_enabled();
    let mut consecutive_encode_errors: u32 = 0;
    let frame_duration = Duration::from_millis(AUDIO_FRAME_MS as u64);

    while !cancel.is_cancelled() {
        // Periodic live control checks: user manual unmute FIRST (before any
        // restore/retire can erase active ownership), pending restore retries,
        // host auto-mute toggle, and Windows default render device hot-switch.
        if last_control_poll.elapsed() >= CONTROL_POLL_INTERVAL {
            last_control_poll = Instant::now();

            // 0. Always observe manual user unmute BEFORE any toggle-off or
            //    device-change restore can clear `active_record`.
            if state == AudioHostState::ProcessLoopback && mute_ctrl.is_muted_by_miocube() {
                let _ = mute_ctrl.poll_user_override();
                host_muted = mute_ctrl.is_muted_by_miocube();
            }

            // 1. Retry any previously failed speaker-mute or disk-record restore.
            if pending_restore {
                if mute_ctrl.restore().is_ok() {
                    pending_restore = false;
                }
                host_muted = mute_ctrl.is_muted_by_miocube();
            }

            // 2. Live `host_mute_enabled` toggle update from host UI.
            //    CRITICAL: Never call `reset_session()` mid-session so a local
            //    user's manual unmute override remains latched for the entire
            //    viewer session even if the toggle is flipped off and back on.
            let latest_pref = read_host_mute_pref(host_mute_rx.as_ref(), &data_dir);
            if latest_pref != host_mute_enabled {
                host_mute_enabled = latest_pref;
                if state == AudioHostState::ProcessLoopback {
                    if host_mute_enabled {
                        if mute_ctrl.engage().is_err() {
                            pending_restore = true;
                        } else {
                            pending_restore = false;
                        }
                    } else if mute_ctrl.restore().is_err() {
                        pending_restore = true;
                    } else {
                        pending_restore = false;
                    }
                    host_muted = mute_ctrl.is_muted_by_miocube();
                }
            }

            // 3. Default render endpoint or excluded User companion PID change
            //    detection (reopens WASAPI loopback without restarting video).
            let observed_device = Win32MuteEndpoint::default_render_device_id()
                .ok()
                .flatten();
            let exclude_pid_changed = exclude_pid_rx.as_ref().is_some_and(|rx| {
                let next_pid = *rx.borrow();
                if next_pid != active_exclude_pid {
                    active_exclude_pid = next_pid;
                    true
                } else {
                    false
                }
            });
            if observed_device != default_device_id || exclude_pid_changed {
                if mute_ctrl.restore().is_err() {
                    pending_restore = true;
                } else {
                    pending_restore = false;
                }
                drop(encoder.take());
                drop(capture.take());
                pcm_accum.clear();
                accum_all_silent = true;
                silence_tracker.reset();
                consecutive_encode_errors = 0;
                last_idle_tick = Instant::now();

                let reopened = open_capture_and_encoder(
                    &backend,
                    &mut mute_ctrl,
                    host_mute_enabled,
                    active_exclude_pid,
                );
                capture = reopened.capture;
                encoder = reopened.encoder;
                state = reopened.state;
                host_muted = reopened.host_muted;
                default_device_id = reopened.default_device_id;
                pending_restore |= reopened.pending_restore;

                if state != AudioHostState::Unavailable {
                    audio_sender.publish_reset_epoch(&rt_handle, AudioResetReason::DeviceChanged);
                }
            }

            if (state, host_muted) != last_published {
                audio_sender.publish_host_state(&rt_handle, state, host_muted);
                last_published = (state, host_muted);
            }
        }

        // If audio is degraded/unavailable, periodically retry opening capture
        // without blocking video or burning CPU.
        let (Some(cap), Some(enc)) = (capture.as_mut(), encoder.as_mut()) else {
            if last_retry_at.elapsed() >= RETRY_OPEN_INTERVAL {
                last_retry_at = Instant::now();
                let reopened = open_capture_and_encoder(
                    &backend,
                    &mut mute_ctrl,
                    host_mute_enabled,
                    active_exclude_pid,
                );
                if reopened.capture.is_some() {
                    capture = reopened.capture;
                    encoder = reopened.encoder;
                    state = reopened.state;
                    host_muted = reopened.host_muted;
                    default_device_id = reopened.default_device_id;
                    pending_restore = reopened.pending_restore;
                    pcm_accum.clear();
                    accum_all_silent = true;
                    silence_tracker.reset();
                    last_idle_tick = Instant::now();
                    if (state, host_muted) != last_published {
                        audio_sender.publish_host_state(&rt_handle, state, host_muted);
                        last_published = (state, host_muted);
                    }
                    continue;
                }
                pending_restore |= reopened.pending_restore;
            }
            thread::sleep(DEGRADED_SLEEP);
            last_idle_tick = Instant::now();
            continue;
        };

        match cap.capture_next(CAPTURE_WAIT_TIMEOUT) {
            Ok(Some(packet)) => {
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
                while pcm_accum.len() >= AUDIO_FRAME_INTERLEAVED_SAMPLES {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let chunk: Vec<f32> = pcm_accum
                        .drain(..AUDIO_FRAME_INTERLEAVED_SAMPLES)
                        .collect();
                    let chunk_silent = accum_all_silent;
                    if pcm_accum.is_empty() {
                        accum_all_silent = true;
                    } else {
                        accum_all_silent = packet.silent;
                    }

                    let ts_us = started_at.elapsed().as_micros() as u64;
                    match silence_tracker.observe_frame(&chunk, chunk_silent, frame_duration) {
                        SilenceDecision::Encode => match enc.encode(&chunk, pts_samples) {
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
                if encode_degraded {
                    if mute_ctrl.restore().is_err() {
                        pending_restore = true;
                    }
                    drop(encoder.take());
                    drop(capture.take());
                    pcm_accum.clear();
                    accum_all_silent = true;
                    silence_tracker.reset();
                    consecutive_encode_errors = 0;
                    state = AudioHostState::Unavailable;
                    host_muted = mute_ctrl.is_muted_by_miocube();
                    last_retry_at = Instant::now();
                    if (state, host_muted) != last_published {
                        audio_sender.publish_host_state(&rt_handle, state, host_muted);
                        last_published = (state, host_muted);
                    }
                }
            }
            Ok(None) => {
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
            }
            Err(err) if err.is_device_invalidated() => {
                // Device invalidated mid-capture: restore old mute, reopen capture,
                // advance audio_epoch (`DeviceChanged`), and re-apply auto-mute if
                // still enabled + ProcessLoopback.
                if mute_ctrl.restore().is_err() {
                    pending_restore = true;
                } else {
                    pending_restore = false;
                }
                drop(encoder.take());
                drop(capture.take());
                pcm_accum.clear();
                accum_all_silent = true;
                silence_tracker.reset();
                last_idle_tick = Instant::now();

                let reopened = open_capture_and_encoder(
                    &backend,
                    &mut mute_ctrl,
                    host_mute_enabled,
                    active_exclude_pid,
                );
                capture = reopened.capture;
                encoder = reopened.encoder;
                state = reopened.state;
                host_muted = reopened.host_muted;
                default_device_id = reopened.default_device_id;
                pending_restore |= reopened.pending_restore;

                if state != AudioHostState::Unavailable {
                    audio_sender.publish_reset_epoch(&rt_handle, AudioResetReason::DeviceChanged);
                }
                if (state, host_muted) != last_published {
                    audio_sender.publish_host_state(&rt_handle, state, host_muted);
                    last_published = (state, host_muted);
                }
                last_retry_at = Instant::now();
            }
            Err(_) => {
                // Non-fatal audio degradation: restore host mute, mark Unavailable,
                // keep video/input completely unaffected.
                if mute_ctrl.restore().is_err() {
                    pending_restore = true;
                } else {
                    pending_restore = false;
                }
                drop(encoder.take());
                drop(capture.take());
                pcm_accum.clear();
                accum_all_silent = true;
                silence_tracker.reset();
                last_idle_tick = Instant::now();
                state = AudioHostState::Unavailable;
                host_muted = mute_ctrl.is_muted_by_miocube();
                if (state, host_muted) != last_published {
                    audio_sender.publish_host_state(&rt_handle, state, host_muted);
                    last_published = (state, host_muted);
                }
                last_retry_at = Instant::now();
            }
        }
    }

    // Explicit teardown before Drop: release WASAPI/Opus and restore host mute.
    drop(encoder);
    drop(capture);
    let _ = mute_ctrl.restore();
}

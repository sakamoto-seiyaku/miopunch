use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    ptr::null,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, EncoderConfig, EncoderParameters,
    HardwareSessionInfo, InitialFrameWaiter, map_encoded_video,
};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        TIMER_ALL_ACCESS, WaitForSingleObject,
    },
};

use crate::{
    desktop_input::{Input, Point},
    windows_desktop_input::inject_event,
};

use super::{
    Codec, DesktopStreamHost, Frame, HostSession, HostStreamItem, WindowsInputSession,
    rate_control::{CongestionRateController, RateAction, tight_vbv_buffer_bits},
    windows_control::STREAM_INPUT_MARKER,
    windows_evidence::{
        CapturePoint, QueuePoint, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    wire,
};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

const TIMERR_NOERROR: u32 = 0;
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
const MAX_IDLE_ACQUIRE_WAIT: Duration = Duration::from_millis(33);

/// High-resolution waitable timer pacer for sub-millisecond 30/60/120 FPS capture
/// cadence, falling back cleanly to a scoped RAII `timeBeginPeriod(1)` guard when
/// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` is unavailable.
struct FramePacer {
    timer: Option<HANDLE>,
    timer_period_active: bool,
}

impl FramePacer {
    fn new() -> Self {
        // SAFETY: Passing null security attributes and null name creates an
        // unnamed high-resolution waitable timer owned by this struct.
        let handle = unsafe {
            CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if !handle.is_null() {
            return Self {
                timer: Some(handle),
                timer_period_active: false,
            };
        }
        // SAFETY: `timeBeginPeriod(1)` is paired with `timeEndPeriod(1)` in `Drop`
        // only when it succeeds (`TIMERR_NOERROR`).
        let timer_period_active = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
        Self {
            timer: None,
            timer_period_active,
        }
    }

    fn wait(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if let Some(handle) = self.timer {
            let ticks_100ns = i64::try_from(duration.as_nanos() / 100)
                .unwrap_or(i64::MAX)
                .max(1);
            let due_time = -ticks_100ns;
            // SAFETY: `handle` is a valid waitable timer handle owned by `self`,
            // `due_time` is a valid stack pointer to a negative relative 100ns interval.
            let armed = unsafe { SetWaitableTimer(handle, &due_time, 0, None, null(), 0) };
            if armed != 0 {
                // SAFETY: `handle` is armed and owned by `self`; waiting blocks
                // until the relative timer fires.
                unsafe {
                    let _ = WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(duration);
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if let Some(handle) = self.timer.take() {
            // SAFETY: `handle` is owned exclusively by `self` and closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        if self.timer_period_active {
            // SAFETY: Paired 1:1 with the successful `timeBeginPeriod(1)` in `new`.
            unsafe {
                let _ = timeEndPeriod(1);
            }
            self.timer_period_active = false;
        }
    }
}

/// Nudge display power state and DWM's duplication pipeline once a newly opened
/// capture session has waited past `INITIAL_FRAME_NUDGE_DELAY` without any
/// desktop change. Uses a one-shot `ES_DISPLAY_REQUIRED` timer reset (without
/// `ES_CONTINUOUS`) and a zero-pixel relative `SendInput` mouse move so
/// unresponsive top-level windows cannot stall the capture thread and the local
/// cursor position never moves.
fn nudge_initial_desktop_frame() {
    use windows_sys::Win32::System::Power::{ES_DISPLAY_REQUIRED, SetThreadExecutionState};
    // SAFETY: `SetThreadExecutionState` with `ES_DISPLAY_REQUIRED` (without
    // `ES_CONTINUOUS`) is a thread-safe Win32 call taking a plain bitmask to
    // reset the system display idle timer once.
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED);
    }
    let _ = inject_event(STREAM_INPUT_MARKER, Input::Motion(Point::new(0, 0)));
}

pub trait WindowsVideoEncoder {
    fn hardware_session(&self) -> &HardwareSessionInfo;

    /// Encode but do not retain the borrowed duplication texture. Backends
    /// keeping a reference after return must first copy to their own surface.
    fn encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_random_access: bool,
    ) -> io::Result<Vec<BackendPacket>>;

    /// Attempt an in-place bitrate and VBV update. Returns `Ok(true)` when the
    /// encoder applied the update live (NVENC/QSV), or `Ok(false)` when the
    /// caller should perform a fast same-device reopen (AMD AMF).
    fn set_bitrate(&mut self, _bitrate_kbps: u32, _vbv_buffer_bits: u32) -> io::Result<bool> {
        Ok(false)
    }
}

struct PendingReconfigure {
    codec: Codec,
    implementation: String,
    width: u32,
    height: u32,
}

/// Bind RustDesk-derived capture/parameters/packet mapping to the MioCube
/// experiment. Every viewing attempt opens new hardware and codec state.
pub struct WindowsCaptureHost<F> {
    open_encoder: F,
    evidence: Option<(PathBuf, AtomicU64)>,
}

impl<F> WindowsCaptureHost<F> {
    pub fn new(open_encoder: F) -> Self {
        Self {
            open_encoder,
            evidence: None,
        }
    }

    /// Record capture, encode, and queue timings in a new directory. No
    /// desktop pixels or packets are saved on the sender.
    pub fn record_to(mut self, new_directory: &Path) -> io::Result<Self> {
        fs::create_dir(new_directory)?;
        self.evidence = Some((new_directory.to_owned(), AtomicU64::new(1)));
        Ok(self)
    }
}

impl<F, E> DesktopStreamHost for WindowsCaptureHost<F>
where
    F: Fn(&DesktopCapture, EncoderParameters) -> io::Result<E> + Clone + Send + Sync + 'static,
    E: WindowsVideoEncoder + 'static,
{
    fn serve(
        &self,
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let mut initial_settings = session.initial_settings();
            initial_settings.codec = codec;
            let open = self.open_encoder.clone();
            let evidence = self
                .evidence
                .as_ref()
                .map(|(root, next)| attempt_directory(root, next.fetch_add(1, Ordering::Relaxed)))
                .transpose()?;
            let cancel = session.cancellation().child_token();
            let _stop_on_drop = cancel.clone().drop_guard();
            let worker_cancel = cancel.clone();
            let keyframe = session.keyframe_request();
            let backlog = session.backlog_signal();
            let mut settings_rx = session.settings_updates();
            let mut telemetry = session.telemetry();
            let lease = session.lease.clone();
            let (opened, ready) = oneshot::channel();
            let (frames, source) = mpsc::channel::<io::Result<HostStreamItem>>(2);
            let worker = tokio::task::spawn_blocking(move || {
                // A dropped async task detaches this worker. Keep the display
                // occupied until the capture and encoder have been dropped.
                let _lease = lease;
                if worker_cancel.is_cancelled() {
                    return Ok(());
                }
                let pacer = FramePacer::new();
                let mut desktop = DesktopCapture::primary()?;
                let display = desktop.info().clone();
                // Encode at the primary display's native even resolution capped by
                // the viewer's EncodeResolutionCap (default Original, capped at 4K).
                // Pointer mapping always uses the physical display rectangle.
                let (mut active_width, mut active_height) = wire::encode_dimensions_for_cap(
                    display.width,
                    display.height,
                    initial_settings.resolution_cap,
                )?;
                let mut active_codec = initial_settings.codec;
                let mut media_codec: miocube_windows_media::Codec = active_codec.into();
                let clock = Instant::now();
                let mut rate_ctrl = CongestionRateController::new(
                    initial_settings,
                    active_width,
                    active_height,
                    telemetry.route(),
                    clock,
                );
                let open_validated =
                    |desktop: &DesktopCapture,
                     target_codec: Codec,
                     width: u32,
                     height: u32,
                     fps: u32,
                     bitrate_kbps: u32|
                     -> io::Result<(E, EncoderParameters, String, bool)> {
                        let params = EncoderConfig::desktop_stream(
                            target_codec.into(),
                            width,
                            height,
                            fps,
                            bitrate_kbps,
                        )
                        .parameters()?;
                        let encoder = open(desktop, params.clone()).map_err(|error| {
                            io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!("{} hardware encode: {error}", target_codec.label()),
                            )
                        })?;
                        let info = encoder.hardware_session();
                        if !matches!(
                            info.hardware_frame_format.as_str(),
                            "d3d11/nv12" | "qsv/nv12"
                        ) {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "desktop encoder has no hardware NV12 input",
                            ));
                        }
                        let implementation = info.implementation.clone();
                        let ready = wire::validate_hardware_encoder(
                            target_codec,
                            &implementation,
                            width,
                            height,
                        )?;
                        let in_place = matches!(
                            ready.backend,
                            wire::EncoderBackend::Nvenc | wire::EncoderBackend::Qsv
                        );
                        Ok((encoder, params, implementation, in_place))
                    };
                let initial_fps = rate_ctrl.effective_fps();
                let (initial_encoder, initial_params, initial_impl, mut supports_in_place_bitrate) =
                    open_validated(
                        &desktop,
                        active_codec,
                        active_width,
                        active_height,
                        initial_fps.as_u32(),
                        rate_ctrl.target_bitrate_kbps(),
                    )?;
                let mut encoder = Some(initial_encoder);
                let mut active_fps = initial_fps;
                let mut active_bitrate_kbps = initial_params.bitrate_kbps;
                let mut period = Duration::from_secs_f64(1.0 / f64::from(active_fps.as_u32()));
                rate_ctrl.mark_applied(clock, active_bitrate_kbps, active_fps);
                if let Some(directory) = &evidence {
                    let info = encoder
                        .as_ref()
                        .ok_or_else(|| io::Error::other("hardware encoder unavailable"))?
                        .hardware_session();
                    write_json(
                        &directory.join("capture-source.json"),
                        &json!({
                            "desktop_width": display.width,
                            "desktop_height": display.height,
                            "capture_adapter": {
                                "name": display.adapter.name.as_str(), "luid": display.adapter.luid.to_string(),
                                "vendor_id": display.adapter.vendor_id, "device_id": display.adapter.device_id
                            },
                            "output_width": active_width, "output_height": active_height,
                            "target_fps": initial_params.fps,
                            "target_bitrate_kbps": initial_params.bitrate_kbps,
                            "vbv_buffer_bits": initial_params.vbv_buffer_bits,
                            "min_qp": initial_params.min_qp,
                            "gop": initial_params.gop,
                            "codec": format!("{active_codec:?}"),
                            "encoder": hardware_session(info),
                        }),
                    )?;
                }
                if opened
                    .send((
                        display.origin,
                        display.width,
                        display.height,
                        active_width,
                        active_height,
                        initial_impl,
                    ))
                    .is_err()
                {
                    return Ok(());
                }
                let mut initial_frame = InitialFrameWaiter::new(clock);
                let mut sequence = 0u64;
                let mut next = clock;
                let mut last_telemetry = clock;
                let mut pending_reconfigure: Option<PendingReconfigure> = None;
                let mut captures = evidence.as_ref().map(|_| Timeline::new());
                let mut queue = evidence.as_ref().map(|_| Timeline::new());
                let run = (|| {
                    while !worker_cancel.is_cancelled() {
                        // 1. Apply live viewer UpdateSettings (codec / resolution / FPS / bitrate).
                        if settings_rx.has_changed().unwrap_or(false) {
                            let updated = *settings_rx.borrow_and_update();
                            let (next_w, next_h) = wire::encode_dimensions_for_cap(
                                display.width,
                                display.height,
                                updated.resolution_cap,
                            )?;
                            let structural_change = updated.codec != active_codec
                                || (next_w, next_h) != (active_width, active_height);
                            let now = Instant::now();
                            rate_ctrl.on_settings_changed(
                                now,
                                updated,
                                next_w,
                                next_h,
                                telemetry.route(),
                            );
                            let next_fps = rate_ctrl.effective_fps();
                            let next_kbps = rate_ctrl.target_bitrate_kbps();
                            let next_vbv = tight_vbv_buffer_bits(next_kbps, next_fps.as_u32());
                            let fps_changed = next_fps != active_fps;
                            if structural_change || fps_changed {
                                encoder.take();
                                let (reopened, new_params, new_impl, in_place) = open_validated(
                                    &desktop,
                                    updated.codec,
                                    next_w,
                                    next_h,
                                    next_fps.as_u32(),
                                    next_kbps,
                                )?;
                                encoder = Some(reopened);
                                active_codec = updated.codec;
                                media_codec = active_codec.into();
                                active_width = next_w;
                                active_height = next_h;
                                active_fps = next_fps;
                                active_bitrate_kbps = new_params.bitrate_kbps;
                                supports_in_place_bitrate = in_place;
                                period =
                                    Duration::from_secs_f64(1.0 / f64::from(active_fps.as_u32()));
                                rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                                pending_reconfigure = Some(PendingReconfigure {
                                    codec: active_codec,
                                    implementation: new_impl,
                                    width: active_width,
                                    height: active_height,
                                });
                                next = now;
                            } else if next_kbps != active_bitrate_kbps {
                                let applied_in_place = if supports_in_place_bitrate {
                                    encoder
                                        .as_mut()
                                        .ok_or_else(|| {
                                            io::Error::other("hardware encoder unavailable")
                                        })?
                                        .set_bitrate(next_kbps, next_vbv)?
                                } else {
                                    false
                                };
                                if applied_in_place {
                                    active_bitrate_kbps = next_kbps;
                                    rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                                } else {
                                    supports_in_place_bitrate = false;
                                    encoder.take();
                                    let (reopened, new_params, new_impl, _) = open_validated(
                                        &desktop,
                                        active_codec,
                                        active_width,
                                        active_height,
                                        active_fps.as_u32(),
                                        next_kbps,
                                    )?;
                                    encoder = Some(reopened);
                                    active_bitrate_kbps = new_params.bitrate_kbps;
                                    rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                                    pending_reconfigure = Some(PendingReconfigure {
                                        codec: active_codec,
                                        implementation: new_impl,
                                        width: active_width,
                                        height: active_height,
                                    });
                                    next = now;
                                }
                            }
                        }

                        // 2. Periodic transport telemetry sampling for congestion rate control.
                        let now = Instant::now();
                        if now.duration_since(last_telemetry) >= TELEMETRY_INTERVAL {
                            last_telemetry = now;
                            let sample = telemetry.sample();
                            rate_ctrl.on_transport_sample(now, sample);
                            match rate_ctrl.poll_action(now, supports_in_place_bitrate) {
                                RateAction::None => {}
                                RateAction::UpdateBitrateInPlace {
                                    bitrate_kbps,
                                    vbv_buffer_bits,
                                } => {
                                    if encoder
                                        .as_mut()
                                        .ok_or_else(|| {
                                            io::Error::other("hardware encoder unavailable")
                                        })?
                                        .set_bitrate(bitrate_kbps, vbv_buffer_bits)?
                                    {
                                        active_bitrate_kbps = bitrate_kbps;
                                        rate_ctrl.mark_applied(
                                            now,
                                            active_bitrate_kbps,
                                            active_fps,
                                        );
                                    } else {
                                        supports_in_place_bitrate = false;
                                    }
                                }
                                RateAction::ReopenEncoder {
                                    bitrate_kbps, fps, ..
                                } => {
                                    encoder.take();
                                    let (reopened, new_params, new_impl, in_place) =
                                        open_validated(
                                            &desktop,
                                            active_codec,
                                            active_width,
                                            active_height,
                                            fps.as_u32(),
                                            bitrate_kbps,
                                        )?;
                                    encoder = Some(reopened);
                                    active_fps = fps;
                                    active_bitrate_kbps = new_params.bitrate_kbps;
                                    supports_in_place_bitrate = in_place;
                                    period = Duration::from_secs_f64(
                                        1.0 / f64::from(active_fps.as_u32()),
                                    );
                                    rate_ctrl.mark_applied(now, active_bitrate_kbps, active_fps);
                                    pending_reconfigure = Some(PendingReconfigure {
                                        codec: active_codec,
                                        implementation: new_impl,
                                        width: active_width,
                                        height: active_height,
                                    });
                                    next = now;
                                }
                            }
                        }

                        // 3. High-resolution waitable pacing + event-driven DXGI capture.
                        let need_keyframe =
                            keyframe.load(Ordering::Acquire) || pending_reconfigure.is_some();
                        if !need_keyframe
                            && let Some(wait) = next.checked_duration_since(Instant::now())
                        {
                            pacer.wait(wait);
                        }
                        if worker_cancel.is_cancelled() {
                            break;
                        }
                        let acquire_started = Instant::now();
                        let acquire_budget = period.min(MAX_IDLE_ACQUIRE_WAIT);
                        let Some(captured) = desktop.next_frame_with_initial(
                            acquire_budget,
                            initial_frame.accept_unchanged() || need_keyframe,
                        )?
                        else {
                            if initial_frame.should_nudge(Instant::now()) {
                                nudge_initial_desktop_frame();
                            }
                            continue;
                        };
                        let acquire = acquire_started.elapsed();
                        if worker_cancel.is_cancelled() {
                            captured.finish()?;
                            break;
                        }
                        // Keep the 30/60/120 FPS cadence anchored on the capture clock;
                        // wake jitter must not accumulate across frames.
                        next += period;
                        if next + period < captured.captured_at {
                            next = captured.captured_at + period;
                        }
                        let pts_ms =
                            i64::try_from(captured.captured_at.duration_since(clock).as_millis())
                                .map_err(io::Error::other)?;
                        let encode_started = Instant::now();
                        let force_random_access = sequence == 0
                            || pending_reconfigure.is_some()
                            || keyframe.swap(false, Ordering::AcqRel);
                        if pending_reconfigure.is_some() {
                            keyframe.store(false, Ordering::Release);
                        }
                        let packets = encoder
                            .as_mut()
                            .ok_or_else(|| io::Error::other("hardware encoder unavailable"))?
                            .encode(&captured, pts_ms, force_random_access)?;
                        if let Some(captures) = &mut captures {
                            captures.record(CapturePoint {
                                sender_capture_us: (pts_ms as u64).saturating_mul(1000),
                                acquire_wait_us: micros(acquire),
                                encode_call_us: micros(encode_started.elapsed()),
                                output_packets: packets.len(),
                            });
                        }
                        captured.finish()?;
                        if packets.is_empty() {
                            continue;
                        }
                        for unit in map_encoded_video(media_codec, packets)?.frames {
                            let time = u64::try_from(unit.pts_ms).map_err(io::Error::other)?;
                            let frame = Frame {
                                sequence,
                                capture_us: time.saturating_mul(1000),
                                random_access: unit.random_access,
                                data: unit.data,
                            };
                            if worker_cancel.is_cancelled() {
                                return Ok(());
                            }
                            let queue_started = Instant::now();
                            let occupied_slots_before = frames.max_capacity() - frames.capacity();
                            let encoded_bytes = frame.data.len();
                            let sender_capture_us = frame.capture_us;
                            let (enqueued, closed) =
                                if let Some(reconf) = pending_reconfigure.take() {
                                    if !frame.random_access {
                                        pending_reconfigure = Some(reconf);
                                        continue;
                                    }
                                    let mut pending_item = Ok(HostStreamItem::Reconfigured {
                                        codec: reconf.codec,
                                        encoder_implementation: reconf.implementation,
                                        width: reconf.width,
                                        height: reconf.height,
                                        first_frame: frame,
                                    });
                                    let mut sent = false;
                                    let mut channel_closed = false;
                                    while !worker_cancel.is_cancelled() {
                                        match frames.try_send(pending_item) {
                                            Ok(()) => {
                                                sent = true;
                                                break;
                                            }
                                            Err(mpsc::error::TrySendError::Full(item)) => {
                                                pending_item = item;
                                                // Let the media loop drain without spamming repeated
                                                // backlog resets during reconfigure handoff.
                                                pacer.wait(Duration::from_millis(2));
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                channel_closed = true;
                                                break;
                                            }
                                        }
                                    }
                                    (sent, channel_closed)
                                } else {
                                    match frames.try_send(Ok(HostStreamItem::Frame(frame))) {
                                        Ok(()) => (true, false),
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            // Non-blocking handoff: never stall desktop capture.
                                            // Always re-arm keyframe so a dropped IDR (after
                                            // `keyframe.swap(false)`) cannot leave the media loop's
                                            // `awaiting_idr` gate permanently starved.
                                            keyframe.store(true, Ordering::Release);
                                            backlog.signal();
                                            rate_ctrl.on_backlog_reset(Instant::now());
                                            (false, false)
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => (false, true),
                                    }
                                };
                            if let Some(queue) = &mut queue {
                                queue.record(QueuePoint {
                                    video_sequence: sequence,
                                    sender_capture_us,
                                    encoded_bytes,
                                    occupied_slots_before,
                                    enqueue_wait_us: micros(queue_started.elapsed()),
                                    enqueued,
                                });
                            }
                            if closed {
                                return Ok(());
                            }
                            if enqueued {
                                initial_frame.mark_emitted();
                            }
                            sequence = sequence.checked_add(1).ok_or_else(|| {
                                io::Error::other("desktop frame sequence exhausted")
                            })?;
                        }
                    }
                    Ok::<_, io::Error>(())
                })();
                // Release the physical capture and encoder before evidence I/O.
                drop(encoder);
                drop(desktop);
                if let (Some(directory), Some(captures), Some(queue)) = (evidence, captures, queue)
                {
                    let capture_written = captures.write(&directory.join("captured.json"));
                    let queue_written = queue.write(&directory.join("queued.json"));
                    return run.and(capture_written).and(queue_written);
                }
                run
            });
            let Ok((
                origin,
                display_width,
                display_height,
                encode_width,
                encode_height,
                implementation,
            )) = ready.await
            else {
                return worker.await.map_err(io::Error::other)?;
            };
            let mut input = WindowsInputSession::new(origin, display_width, display_height)?;
            let result = session
                .serve_hardware_stream(
                    &implementation,
                    encode_width,
                    encode_height,
                    source,
                    |event| input.apply(event),
                )
                .await;
            cancel.cancel();
            let released = input.release();
            let worker = worker.await.map_err(io::Error::other)?;
            worker.and(result).and(released)
        })
    }
}

use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, EncoderConfig, EncoderParameters,
    HardwareSessionInfo, InitialFrameWaiter, map_encoded_video,
};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use crate::{
    desktop_input::{Input, Point},
    windows_desktop_input::inject_event,
};

use super::{
    Codec, DesktopStreamHost, Frame, HostSession, WindowsInputSession,
    windows_control::STREAM_INPUT_MARKER,
    windows_evidence::{
        CapturePoint, QueuePoint, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    wire,
};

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
            let media_codec = codec.into();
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
            let lease = session.lease.clone();
            let (opened, ready) = oneshot::channel();
            let (frames, source) = mpsc::channel(1);
            let worker = tokio::task::spawn_blocking(move || {
                // A dropped async task detaches this worker. Keep the display
                // occupied until the capture and encoder have been dropped.
                let _lease = lease;
                if worker_cancel.is_cancelled() {
                    return Ok(());
                }
                let mut desktop = DesktopCapture::primary()?;
                let display = desktop.info().clone();
                // Encode at the primary display's native even resolution (capped at 4K).
                // Pointer mapping always uses the physical display rectangle.
                let (width, height) = wire::encode_dimensions(display.width, display.height)?;
                let settings = EncoderConfig::desktop(media_codec, width, height).parameters()?;
                let period = Duration::from_secs_f64(1.0 / f64::from(settings.fps));
                let mut encoder = open(&desktop, settings.clone()).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("{} hardware encode: {error}", codec.label()),
                    )
                })?;
                let implementation = encoder.hardware_session().implementation.clone();
                if !matches!(
                    encoder.hardware_session().hardware_frame_format.as_str(),
                    "d3d11/nv12" | "qsv/nv12"
                ) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "desktop encoder has no hardware NV12 input",
                    ));
                }
                if let Some(directory) = &evidence {
                    write_json(
                        &directory.join("capture-source.json"),
                        &json!({
                            "desktop_width": display.width,
                            "desktop_height": display.height,
                            "capture_adapter": {
                                "name": display.adapter.name.as_str(), "luid": display.adapter.luid.to_string(),
                                "vendor_id": display.adapter.vendor_id, "device_id": display.adapter.device_id
                            },
                            "output_width": width, "output_height": height,
                            "target_fps": settings.fps, "target_bitrate_kbps": settings.bitrate_kbps,
                            "gop": settings.gop, "codec": format!("{codec:?}"),
                            "encoder": hardware_session(encoder.hardware_session()),
                        }),
                    )?;
                }
                if opened
                    .send((
                        display.origin,
                        display.width,
                        display.height,
                        width,
                        height,
                        implementation,
                    ))
                    .is_err()
                {
                    return Ok(());
                }
                let clock = Instant::now();
                let mut initial_frame = InitialFrameWaiter::new(clock);
                let mut sequence = 0u64;
                let mut next = clock;
                let mut captures = evidence.as_ref().map(|_| Timeline::new());
                let mut queue = evidence.as_ref().map(|_| Timeline::new());
                let run = (|| {
                    while !worker_cancel.is_cancelled() {
                        if let Some(wait) = next.checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                        let acquire_started = Instant::now();
                        let need_keyframe = keyframe.load(Ordering::Acquire);
                        let Some(captured) = desktop.next_frame_with_initial(
                            period,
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
                        // Keep the 60 FPS cadence anchored on the capture clock;
                        // sleep overshoot must not accumulate against every frame.
                        next += period;
                        if next + period < captured.captured_at {
                            next = captured.captured_at + period;
                        }
                        let pts_ms =
                            i64::try_from(captured.captured_at.duration_since(clock).as_millis())
                                .map_err(io::Error::other)?;
                        let encode_started = Instant::now();
                        let force_random_access =
                            sequence == 0 || keyframe.swap(false, Ordering::AcqRel);
                        let packets = encoder.encode(&captured, pts_ms, force_random_access)?;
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
                            let enqueued = frames.blocking_send(Ok(frame)).is_ok();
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
                            if !enqueued {
                                return Ok(());
                            }
                            initial_frame.mark_emitted();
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
            let Ok((origin, display_width, display_height, encode_width, encode_height, implementation)) =
                ready.await
            else {
                return worker.await.map_err(io::Error::other)?;
            };
            let mut input = WindowsInputSession::new(origin, display_width, display_height)?;
            let result = session
                .serve_hardware_frames(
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

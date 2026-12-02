use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use iroh::EndpointAddr;
use miocube_windows_media::{HardwareFrameEvidence, HardwareSessionInfo};
use serde_json::json;
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::native_client::{ClientError, NativeClient};

use super::{
    Codec, Frame, Viewer, ViewerEvent,
    windows_evidence::{
        DecodePoint, Sample, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    windows_view::{BgraFrame, ViewerWindow, WindowEvent},
};

const CONTROL_BUDGET: Duration = Duration::from_millis(600);

/// The hardware decoder and its native objects stay on the decode worker.
/// Only display pixels cross to Win32.
pub trait WindowsVideoDecoder {
    fn hardware_session(&self) -> &HardwareSessionInfo;
    fn decode(&mut self, frame: Frame) -> io::Result<Vec<DecodedPicture>>;
}

pub struct DecodedPicture {
    pub pixels: BgraFrame,
    pub hardware: HardwareFrameEvidence,
}

/// Watch until the user closes the window or access or hardware fails. A
/// stale stream is retired, never resumed: redial opens a new member stream
/// and decoder. Input is disabled until the new session paints its first frame.
///
/// Pass a new directory only for an authorized test desktop. Evidence includes
/// a short encoded sample of the actual remote display; ordinary views save none.
pub async fn play_windows_view<D: WindowsVideoDecoder + 'static>(
    client: &NativeClient,
    target: EndpointAddr,
    codec: Codec,
    title: &str,
    evidence_directory: Option<&Path>,
    open_decoder: impl Fn() -> io::Result<D> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    if let Some(directory) = evidence_directory {
        fs::create_dir(directory)?;
    }
    let watch_started = Instant::now();
    let (window, mut events) = ViewerWindow::spawn(title)?;
    let window = Arc::new(window);
    let closed = window.closed();
    let (mut generation, _) = window.next_generation()?;
    let open_decoder = Arc::new(open_decoder);
    let first_open_deadline = watch_started + crate::connection_budget::DEFAULT;
    let mut reconnecting = false;
    let mut retrying = false;
    let result = 'watch: loop {
        let dial_target = target.clone();
        let attempt = async move {
            if retrying {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            client
                .open_experimental_desktop_stream(dial_target, codec)
                .await
        };
        let open = async move {
            if reconnecting {
                attempt.await
            } else {
                tokio::time::timeout_at(first_open_deadline, attempt).await?
            }
        };
        tokio::pin!(open);
        let viewer = loop {
            let result = tokio::select! {
                biased;
                _ = closed.cancelled() => break 'watch Ok(()),
                event = events.recv() => {
                    if event.is_none() {
                        break 'watch Ok(());
                    }
                    continue;
                }
                result = &mut open => result,
            };
            match result {
                Ok(viewer) => break viewer,
                Err(error) => {
                    let can_retry = if reconnecting {
                        retry_open(&error)
                    } else {
                        // The sender can retire a stale stream before the
                        // first readiness reply reaches this viewer.
                        Instant::now() < first_open_deadline
                            && error
                                .downcast_ref::<io::Error>()
                                .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)
                    };
                    if !can_retry {
                        break 'watch Err(error);
                    }
                    retrying = true;
                    continue 'watch;
                }
            }
        };
        let evidence = evidence_directory
            .map(|directory| attempt_directory(directory, generation))
            .transpose()?
            .map(|directory| AttemptEvidence {
                directory,
                codec,
                watch_started,
            });
        if let Some(evidence) = &evidence {
            let path = viewer.transport.status();
            write_json(
                &evidence.directory.join("member-stream.json"),
                &json!({
                    "opened_us": micros(watch_started.elapsed()),
                    "connection": path["connection"],
                    "stream": path["stream"],
                    "initial_data_path": path["initial_data_path"],
                }),
            )?;
        }
        let session = play_attempt(
            viewer,
            codec,
            &window,
            &mut events,
            &mut generation,
            open_decoder.clone(),
            evidence,
        )
        .await;
        match session {
            Ok(()) => break Ok(()),
            Err(AttemptError::Stream(error)) if interrupted(&error) => {
                reconnecting = true;
                retrying = true;
            }
            Err(AttemptError::Stream(error) | AttemptError::Local(error)) => {
                break Err(error.into());
            }
        }
    };
    window.close();
    let finish = Arc::try_unwrap(window)
        .map_err(|_| io::Error::other("decoder retained viewer window"))?
        .join()
        .map_err(ClientError::from);
    result.and(finish)
}

fn retry_open(error: &ClientError) -> bool {
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(interrupted)
        || error
            .downcast_ref::<iroh::endpoint::WriteError>()
            .is_some_and(|error| matches!(error, iroh::endpoint::WriteError::ConnectionLost(_)))
}

fn interrupted(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
    )
}

enum AttemptError {
    Stream(io::Error),
    Local(io::Error),
}

#[derive(Clone)]
struct AttemptEvidence {
    directory: PathBuf,
    codec: Codec,
    watch_started: Instant,
}

struct ReceivedFrame {
    frame: Frame,
    received: Instant,
}

async fn play_attempt<D: WindowsVideoDecoder + 'static>(
    mut viewer: Viewer,
    codec: Codec,
    window: &Arc<ViewerWindow>,
    events: &mut mpsc::Receiver<WindowEvent>,
    generation: &mut u64,
    open_decoder: Arc<impl Fn() -> io::Result<D> + Send + Sync + 'static>,
    evidence: Option<AttemptEvidence>,
) -> Result<(), AttemptError> {
    let this_generation = *generation;
    if let Some(evidence) = &evidence {
        window.start_paint_trace(evidence.watch_started);
    }
    let (encoded, mut frames) = mpsc::channel(1);
    let presentation = window.clone();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let decode_evidence = evidence.clone();
    let mut decode = tokio::task::spawn_blocking(move || {
        let mut trace = decode_evidence
            .as_ref()
            .map(|_| (Sample::new(), Timeline::new()));
        let mut hardware = None;
        let result = (|| {
            let mut decoder = open_decoder()?;
            while let Some(ReceivedFrame { frame, received }) = frames.blocking_recv() {
                if worker_stop.is_cancelled() {
                    break;
                }
                let sequence = frame.sequence;
                let capture = frame.capture_us;
                let length = frame.data.len();
                if let Some((sample, _)) = &mut trace {
                    sample.record(&frame);
                }
                let started = Instant::now();
                let images = decoder.decode(frame)?;
                if let Some((_, timeline)) = &mut trace
                    && let Some(evidence) = &decode_evidence
                {
                    timeline.record(DecodePoint {
                        sequence,
                        sender_capture_us: capture,
                        viewer_received_us: micros(received.duration_since(evidence.watch_started)),
                        decode_us: micros(started.elapsed()),
                        encoded_bytes: length,
                        output_pictures: images.len(),
                    });
                }
                for DecodedPicture {
                    pixels,
                    hardware: surface,
                } in images
                {
                    if worker_stop.is_cancelled() {
                        return Ok(());
                    }
                    if trace.is_some() && hardware.is_none() {
                        hardware = Some(json!({
                            "decoder": hardware_session(decoder.hardware_session()),
                            "first_hardware_frame": {
                                "sequence": pixels.sequence,
                                "adapter_luid": surface.adapter_luid.to_string(),
                                "format": surface.format,
                                "texture_size": [surface.texture_width, surface.texture_height],
                                "visible_size": [surface.visible_width, surface.visible_height],
                            },
                        }));
                    }
                    if let Err(error) = presentation.present(this_generation, codec, pixels) {
                        if presentation.closed().is_cancelled() {
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
            }
            Ok::<(), io::Error>(())
        })();
        if let (Some((sample, timeline)), Some(evidence)) = (trace, decode_evidence) {
            let logged = timeline.write(&evidence.directory.join("decoded.json"));
            let sampled = sample.write(&evidence.directory, evidence.codec);
            let hardware = match hardware {
                Some(record) => write_json(&evidence.directory.join("decode-device.json"), &record),
                None => Ok(()),
            };
            return result.and(logged).and(sampled).and(hardware);
        }
        result
    });
    let closed = window.closed();
    let mut path_trace = evidence.as_ref().map(|_| Timeline::new());
    let path_evidence = evidence
        .as_ref()
        .map(|evidence| (viewer.transport.clone(), evidence.watch_started));
    let paths = &mut path_trace;
    let (video, controls) = viewer.parts();
    let receive = async move {
        let mut next_path_sample = Instant::now();
        loop {
            let frame = ReceivedFrame {
                frame: video.next().await?,
                received: Instant::now(),
            };
            if frame.received >= next_path_sample
                && let (Some((transport, started)), Some(paths)) = (&path_evidence, &mut *paths)
            {
                let status = transport.status();
                paths.record(json!({
                    "viewer_received_us": micros(frame.received.duration_since(*started)),
                    "sequence": frame.frame.sequence,
                    "paths": status["paths"],
                }));
                next_path_sample = frame.received + Duration::from_secs(1);
            }
            if encoded.send(frame).await.is_err() {
                // The worker is authoritative about why decode ended.
                return std::future::pending::<io::Result<()>>().await;
            }
        }
    };
    let send = async {
        let mut heartbeat = tokio::time::interval(Duration::from_millis(250));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let (event, created) = tokio::select! {
                _ = heartbeat.tick() => (ViewerEvent::KeepAlive, Instant::now()),
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    if event.generation != this_generation { continue }
                    (event.event, event.created)
                },
            };
            let deadline = created + CONTROL_BUDGET;
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "desktop input expired",
                ));
            }
            // A partial write cannot be reused. Ending the stream also
            // releases any input held by this viewer at the sender.
            tokio::time::timeout_at(deadline, controls.send(event)).await??;
        }
    };
    let (result, worker_ended) = tokio::select! {
        biased;
        _ = closed.cancelled() => (Ok(()), false),
        result = &mut decode => (result.map_err(io::Error::other).and_then(|result| result).map_err(AttemptError::Local), true),
        result = receive => (result.map_err(AttemptError::Stream), false),
        result = send => (result.map_err(AttemptError::Stream), false),
    };
    let next_generation = window.next_generation();
    // End the old QUIC stream promptly, before waiting for a native decode
    // call; the sender drops any held input while the viewer waits for live video.
    drop(viewer);
    stop.cancel();
    let (next_generation, paints) = match next_generation {
        Ok(next) => next,
        Err(error) => {
            if !worker_ended {
                let _ = decode.await;
            }
            return Err(AttemptError::Local(error));
        }
    };
    let evidence_write = evidence.map(|evidence| {
        tokio::task::spawn_blocking(move || {
            let paint_result = paints
                .map(|paints| paints.write(&evidence.directory.join("painted.json")))
                .transpose();
            let path_result = path_trace
                .map(|paths| paths.write(&evidence.directory.join("member-paths.json")))
                .transpose();
            paint_result.and(path_result).map(|_| ())
        })
    });
    let mut worker = Ok(());
    if !worker_ended {
        worker = decode
            .await
            .map_err(io::Error::other)
            .and_then(|result| result);
    }
    if let Some(write) = evidence_write {
        write
            .await
            .map_err(io::Error::other)
            .and_then(|result| result)
            .map_err(AttemptError::Local)?;
    }
    worker.map_err(AttemptError::Local)?;
    *generation = next_generation;
    result
}

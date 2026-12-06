use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::EndpointAddr;
use miocube_windows_media::{HardwareFrameEvidence, HardwareSessionInfo};
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::native_client::{ClientError, NativeClient};

use super::{
    Codec, Frame, KeyframeReason, PlaybackStatus, StreamIssue, Viewer, ViewerEvent,
    ViewerMediaEvent, ViewerPhase, interrupted, retry_open,
    viewer_input::{BarCodecChoice, HeldControls},
    windows_evidence::{
        DecodePoint, Sample, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    windows_view::{BarCodecControl, BgraFrame, ViewerWindow, WindowEvent},
};

const RECOVERY_BUDGET: Duration = Duration::from_secs(8);
const CONTROL_BUDGET: Duration = Duration::from_millis(600);
const MAX_DECODE_TIMINGS: usize = 64;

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
    let (_command, requested) = watch::channel(Some(codec));
    play(
        client,
        target,
        requested,
        PlaybackStatus::default(),
        title,
        evidence_directory,
        false,
        move |_| open_decoder(),
    )
    .await
}

pub(super) async fn play_product<D: WindowsVideoDecoder + 'static>(
    client: &NativeClient,
    target: EndpointAddr,
    requested: watch::Receiver<Option<Codec>>,
    status: PlaybackStatus,
    open_decoder: impl Fn(Codec) -> io::Result<D> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    let result = play(
        client,
        target,
        requested,
        status.clone(),
        "MioCube — 桌面串流",
        None,
        true,
        open_decoder,
    )
    .await;
    status.transition(
        ViewerPhase::Closed,
        None,
        result.as_ref().err().map(StreamIssue::from_error),
    );
    result
}

async fn play<D: WindowsVideoDecoder + 'static>(
    client: &NativeClient,
    target: EndpointAddr,
    mut requested: watch::Receiver<Option<Codec>>,
    status: PlaybackStatus,
    title: &str,
    evidence_directory: Option<&Path>,
    product: bool,
    open_decoder: impl Fn(Codec) -> io::Result<D> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    if let Some(directory) = evidence_directory {
        fs::create_dir(directory)?;
    }
    let Some(codec) = *requested.borrow_and_update() else {
        return Ok(());
    };
    let watch_started = Instant::now();
    let suspension = if product {
        let peer = p2panda_core::VerifyingKey::from_bytes(target.id.as_bytes())?;
        let runtime = client.runtime();
        let mut closing = requested.clone();
        tokio::select! {
            biased;
            _ = closing.wait_for(Option::is_none) => return Ok(()),
            suspension = runtime.desktop_input.suspend_for_stream(peer) => Some(suspension),
        }
    } else {
        None
    };
    let (bar, mut bar_choices) = watch::channel(None);
    let command = product.then(|| BarCodecControl {
        nsh: requested.clone(),
        bar,
    });
    let (window, mut events) = ViewerWindow::spawn(title, status.clone(), command, suspension)
        .map_err(|error| {
            eprintln!("Windows desktop viewer could not open: {error}");
            super::RemoteIssue(StreamIssue::Window, "could not open desktop viewer window")
        })?;
    let closed = window.closed();
    let (mut generation, _) = window.next_generation()?;
    let open_decoder = Arc::new(open_decoder);
    let mut deadline = watch_started + crate::connection_budget::DEFAULT;
    let mut phase = ViewerPhase::Connecting;
    let mut retrying = false;
    let mut issue = None;
    let resource = client.runtime();
    let classify = resource.resources.member_path_classifier();
    let mut settings = super::StreamSettings::with_codec(codec);
    let result = 'watch: loop {
        let codec = settings.codec;
        status.transition(phase, Some(codec), issue.take());
        let dial_target = &target;
        let dial_settings = settings;
        let attempt = async move {
            if retrying {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if product {
                client
                    .open_desktop_stream_with_settings(dial_target.id, dial_settings)
                    .await
            } else {
                client
                    .open_desktop_stream_with_settings_at(dial_target.clone(), dial_settings)
                    .await
            }
        };
        let open = async move {
            if product || phase == ViewerPhase::Connecting {
                tokio::time::timeout_at(deadline, attempt).await?
            } else {
                attempt.await
            }
        };
        tokio::pin!(open);
        let viewer = loop {
            let result = tokio::select! {
                biased;
                _ = closed.cancelled() => break 'watch Ok(()),
                next = viewer_command(&mut requested, &mut bar_choices, settings.codec, product) => {
                    let Some(next) = next else { break 'watch Ok(()) };
                    settings.codec = next;
                    phase = ViewerPhase::Switching;
                    issue = None;
                    retrying = false;
                    deadline = Instant::now() + RECOVERY_BUDGET;
                    continue 'watch;
                }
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
                    let switch_handoff_busy = phase == ViewerPhase::Switching
                        && StreamIssue::from_error(&error) == StreamIssue::Busy;
                    let can_retry = (retry_open(&error) || switch_handoff_busy)
                        && ((!product && phase != ViewerPhase::Connecting)
                            || Instant::now() < deadline);
                    if !can_retry {
                        break 'watch Err(error);
                    }
                    retrying = true;
                    continue 'watch;
                }
            }
        };
        if product {
            status.ready(codec, viewer.encoder_backend());
        }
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
        let mut presented = false;
        let session = play_attempt(
            viewer,
            &mut settings,
            &window,
            &mut events,
            &mut generation,
            open_decoder.clone(),
            evidence,
            &mut requested,
            &mut bar_choices,
            &status,
            product,
            &classify,
            &mut presented,
        )
        .await;
        match session {
            Ok(End::Closed) => break Ok(()),
            Err(AttemptError::Stream(error)) if interrupted(&error) => {
                phase = ViewerPhase::Reconnecting;
                issue = Some(StreamIssue::Interrupted);
                retrying = true;
                if presented {
                    deadline = Instant::now() + RECOVERY_BUDGET;
                }
            }
            Err(AttemptError::Stream(error) | AttemptError::Local(error)) => {
                break Err(error.into());
            }
        }
    };
    window.close();
    let finish = window.join().map_err(|error| {
        eprintln!("Windows desktop viewer closed: {error}");
        Box::new(super::RemoteIssue(
            StreamIssue::Window,
            "Windows desktop viewer failed",
        )) as ClientError
    });
    result.and(finish)
}

async fn viewer_command(
    requested: &mut watch::Receiver<Option<Codec>>,
    bar: &mut watch::Receiver<Option<BarCodecChoice>>,
    current: Codec,
    product: bool,
) -> Option<Codec> {
    loop {
        let next = tokio::select! {
            biased;
            changed = requested.changed() => {
                changed.ok()?;
                (*requested.borrow_and_update())?
            }
            changed = bar.changed(), if product => {
                changed.ok()?;
                let Some(codec) = bar.borrow_and_update().as_ref().and_then(BarCodecChoice::current)
                else { continue };
                codec
            }
        };
        if next != current {
            return Some(next);
        }
    }
}

enum End {
    Closed,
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

enum DecodeCommand {
    Frame {
        frame: Frame,
        received: Instant,
    },
    ResetEpoch {
        generation: u64,
        codec: Codec,
        expected_size: (u32, u32),
    },
}

async fn play_attempt<D: WindowsVideoDecoder + 'static>(
    viewer: Viewer,
    settings: &mut super::StreamSettings,
    window: &ViewerWindow,
    events: &mut mpsc::Receiver<WindowEvent>,
    generation: &mut u64,
    open_decoder: Arc<impl Fn(Codec) -> io::Result<D> + Send + Sync + 'static>,
    evidence: Option<AttemptEvidence>,
    requested: &mut watch::Receiver<Option<Codec>>,
    bar: &mut watch::Receiver<Option<BarCodecChoice>>,
    status: &PlaybackStatus,
    product: bool,
    classify: &(impl Fn(&iroh::TransportAddr) -> Option<crate::path_selection::MemberPathKind> + Sync),
    presented: &mut bool,
) -> Result<End, AttemptError> {
    let initial_codec = settings.codec;
    let active_generation = Arc::new(AtomicU64::new(*generation));
    let active_epoch = Arc::new(AtomicU64::new(viewer.media_epoch()));
    if let Some(evidence) = &evidence {
        window.start_paint_trace(evidence.watch_started);
    }
    let (encoded, mut commands) = mpsc::channel(2);
    let presentation = window.presentation();
    let stop = CancellationToken::new();
    let _stop_worker = stop.clone().drop_guard();
    let worker_stop = stop.clone();
    let decode_evidence = evidence.clone();
    let decode_status = status.clone();
    let initial_expected_size = viewer.frame_size();
    let initial_generation = *generation;
    let mut decode = tokio::task::spawn_blocking(move || {
        let mut trace = decode_evidence
            .as_ref()
            .map(|_| (Sample::new(), Timeline::new()));
        let mut hardware = None;
        let result = (|| {
            if worker_stop.is_cancelled() {
                return Ok(());
            }
            let open = |codec: Codec| {
                if product {
                    open_decoder(codec).map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("{} hardware decode: {error}", codec.label()),
                        )
                    })
                } else {
                    open_decoder(codec)
                }
            };
            let mut active_codec = initial_codec;
            let mut decoder = open(active_codec)?;
            if product {
                let info = decoder.hardware_session();
                super::wire::validate_decoder(
                    active_codec,
                    info.codec.into(),
                    &info.implementation,
                    &info.hardware_frame_format,
                )?;
                decode_status.decoder(active_codec, &worker_stop);
            }
            let mut current_generation = initial_generation;
            let mut expected_size = initial_expected_size;
            let mut decode_timings = BTreeMap::new();
            let mut first_input = None;
            let mut first_output = true;
            while let Some(command) = commands.blocking_recv() {
                if worker_stop.is_cancelled() {
                    break;
                }
                let (frame, received) = match command {
                    DecodeCommand::ResetEpoch {
                        generation,
                        codec: next_codec,
                        expected_size: next_size,
                    } => {
                        active_codec = next_codec;
                        decoder = open(active_codec)?;
                        if product {
                            let info = decoder.hardware_session();
                            super::wire::validate_decoder(
                                active_codec,
                                info.codec.into(),
                                &info.implementation,
                                &info.hardware_frame_format,
                            )?;
                            decode_status.decoder(active_codec, &worker_stop);
                        }
                        current_generation = generation;
                        expected_size = next_size;
                        decode_timings.clear();
                        first_input = None;
                        first_output = true;
                        continue;
                    }
                    DecodeCommand::Frame { frame, received } => (frame, received),
                };
                let sequence = frame.sequence;
                let capture = frame.capture_us;
                let length = frame.data.len();
                if let Some((sample, _)) = &mut trace {
                    sample.record(&frame);
                }
                let started = Instant::now();
                let presented_seq = presentation.presented_sequence(current_generation);
                while decode_timings.first_key_value().is_some_and(|(&seq, _)|
                    presented_seq.is_some_and(|presented| seq <= presented)
                ) {
                    decode_timings.pop_first();
                }
                if decode_timings.len() == MAX_DECODE_TIMINGS {
                    decode_timings.pop_first();
                }
                decode_timings.insert(sequence, started);
                first_input.get_or_insert(sequence);
                let images = decoder.decode(frame).map_err(|error| {
                    if product && error.kind() == io::ErrorKind::Other {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("{} hardware decode: {error}", active_codec.label()),
                        )
                    } else {
                        error
                    }
                })?;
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
                    if product {
                        let info = decoder.hardware_session();
                        super::wire::validate_decoder(
                            active_codec,
                            info.codec.into(),
                            &info.implementation,
                            &surface.format,
                        )?;
                        if surface.adapter_luid != info.adapter.luid
                            || (surface.visible_width, surface.visible_height)
                                != (pixels.width, pixels.height)
                            || surface.texture_width < pixels.width
                            || surface.texture_height < pixels.height
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid hardware decoder surface",
                            ));
                        }
                        if first_output && Some(pixels.sequence) != first_input {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "initial desktop keyframe did not decode first",
                            ));
                        }
                    }
                    first_output = false;
                    if presented_seq.is_some_and(|presented| pixels.sequence <= presented) {
                        continue;
                    }
                    let decode_started = decode_timings.remove(&pixels.sequence).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decoder returned an unknown desktop frame",
                        )
                    })?;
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
                    presentation.present(
                        current_generation,
                        active_codec,
                        expected_size,
                        pixels,
                        decode_started.into_std(),
                    )?;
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
    let transport = viewer.transport.clone();
    let connection = transport.member_connection();
    let monitor_path = async {
        let mut clock = tokio::time::interval(Duration::from_secs(1));
        loop {
            clock.tick().await;
            if let Some(connection) = &connection {
                let paths = connection.paths();
                let path = paths.iter().find(|path| path.is_selected());
                status.path(
                    path.as_ref().and_then(|path| classify(path.remote_addr())),
                    path.map(|path| path.rtt().as_millis() as u64),
                );
            }
        }
    };
    let (mut video, mut controls) = viewer.into_parts();
    let (keyframe_tx, mut keyframe_rx) = mpsc::channel::<(u64, KeyframeReason)>(4);
    let receive_generation = active_generation.clone();
    let receive_epoch = active_epoch.clone();
    let receive = async {
        let mut next_path_sample = Instant::now();
        let mut first = true;
        loop {
            let event = if first && product {
                tokio::time::timeout(Duration::from_secs(3), video.next_event()).await??
            } else {
                video.next_event().await?
            };
            match event {
                ViewerMediaEvent::EpochReset {
                    media_epoch,
                    codec: next_codec,
                    backend: next_backend,
                    width,
                    height,
                    ..
                } => {
                    let next_gen = window.restart_epoch()?;
                    receive_generation.store(next_gen, Ordering::Release);
                    receive_epoch.store(media_epoch, Ordering::Release);
                    if product {
                        status.epoch_ready(next_codec, Some(next_backend));
                    }
                    if encoded
                        .send(DecodeCommand::ResetEpoch {
                            generation: next_gen,
                            codec: next_codec,
                            expected_size: (width, height),
                        })
                        .await
                        .is_err()
                    {
                        return std::future::pending::<io::Result<()>>().await;
                    }
                }
                ViewerMediaEvent::SequenceGap { media_epoch, .. } => {
                    let _ = keyframe_tx.try_send((media_epoch, KeyframeReason::SequenceGap));
                }
                ViewerMediaEvent::Frame { frame, .. } => {
                    let received = Instant::now();
                    first = false;
                    status.received(frame.data.len());
                    if received >= next_path_sample
                        && let (Some((transport, started)), Some(paths)) =
                            (&path_evidence, &mut *paths)
                    {
                        let status = transport.status();
                        paths.record(json!({
                            "viewer_received_us": micros(received.duration_since(*started)),
                            "sequence": frame.sequence,
                            "paths": status["paths"],
                        }));
                        next_path_sample = received + Duration::from_secs(1);
                    }
                    if encoded
                        .send(DecodeCommand::Frame { frame, received })
                        .await
                        .is_err()
                    {
                        // The worker is authoritative about why decode ended.
                        return std::future::pending::<io::Result<()>>().await;
                    }
                }
            }
        }
    };
    let mut sent = HeldControls::default();
    let mut writing = false;
    let send_generation = active_generation.clone();
    let send_epoch = active_epoch.clone();
    let send = async {
        let mut heartbeat = tokio::time::interval(Duration::from_millis(250));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            enum Outgoing {
                Event(ViewerEvent, Instant),
                Keyframe(u64, KeyframeReason),
                SwitchCodec(Codec),
                Close,
            }
            let outgoing = tokio::select! {
                biased;
                next = viewer_command(requested, bar, settings.codec, product) => {
                    match next {
                        Some(next_codec) => Outgoing::SwitchCodec(next_codec),
                        None => Outgoing::Close,
                    }
                }
                _ = heartbeat.tick() => Outgoing::Event(ViewerEvent::KeepAlive, Instant::now()),
                request = keyframe_rx.recv() => {
                    let Some((media_epoch, reason)) = request else { continue };
                    Outgoing::Keyframe(media_epoch, reason)
                }
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    let is_release = matches!(
                        event.event,
                        ViewerEvent::ReleaseInput
                            | ViewerEvent::Key { down: false, .. }
                            | ViewerEvent::Button { down: false, .. }
                    );
                    if event.generation != send_generation.load(Ordering::Acquire) && !is_release {
                        continue;
                    }
                    let mapped = match event.event {
                        ViewerEvent::Presented { sequence, .. } => ViewerEvent::Presented {
                            media_epoch: send_epoch.load(Ordering::Acquire),
                            sequence,
                        },
                        other => other,
                    };
                    Outgoing::Event(mapped, event.created)
                },
            };
            match outgoing {
                Outgoing::Close => return Ok(()),
                Outgoing::SwitchCodec(next_codec) => {
                    settings.codec = next_codec;
                    if product {
                        status.switching_in_session(next_codec);
                    }
                    writing = true;
                    tokio::time::timeout(CONTROL_BUDGET, controls.update_settings(*settings))
                        .await??;
                    writing = false;
                }
                Outgoing::Keyframe(media_epoch, reason) => {
                    writing = true;
                    tokio::time::timeout(
                        CONTROL_BUDGET,
                        controls.request_keyframe(media_epoch, reason),
                    )
                    .await??;
                    writing = false;
                }
                Outgoing::Event(event, created) => {
                    let deadline = created + CONTROL_BUDGET;
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "desktop input expired",
                        ));
                    }
                    // A partial write cannot be reused. Ending the stream also
                    // releases any input held by this viewer at the sender.
                    writing = true;
                    tokio::time::timeout_at(deadline, controls.send(event)).await??;
                    writing = false;
                    sent.record(event);
                }
            }
        }
    };
    let (result, worker_ended) = tokio::select! {
        biased;
        _ = closed.cancelled() => (Ok(End::Closed), false),
        result = &mut decode => (result.map_err(io::Error::other).and_then(|result| result)
            .map(|()| End::Closed).map_err(AttemptError::Local), true),
        result = receive => (result.map(|()| End::Closed).map_err(AttemptError::Stream), false),
        result = send => (result.map(|()| End::Closed).map_err(AttemptError::Stream), false),
        never = monitor_path => never,
    };
    *presented = status.snapshot().phase == ViewerPhase::Live;
    let closes_window = matches!(result, Ok(End::Closed) | Err(AttemptError::Local(_)))
        || matches!(&result, Err(AttemptError::Stream(error)) if !interrupted(error));
    if closes_window {
        window.close();
    }
    let next_generation = window.next_generation();
    stop.cancel();
    drop(encoded);
    // Observe Close while retiring without consuming the next codec request.
    let mut closing = requested.clone();
    let close_requested = async {
        tokio::select! {
            _ = closed.cancelled() => {}
            _ = closing.wait_for(Option::is_none) => {}
        }
    };
    tokio::pin!(close_requested);
    // If the writer is at a record boundary, send explicit ups before FIN.
    // The host also releases everything it injected on STOP, EOF or revoke,
    // including when a partial write or network failure prevents this drain.
    if !writing {
        let drain = tokio::time::timeout(CONTROL_BUDGET, async {
            controls.release_and_finish(&sent).await?;
            // Let the host consume the ordered releases and retire the
            // capture before resetting both halves, bounded by the same budget.
            transport.peer_end().await;
            Ok::<_, io::Error>(())
        });
        tokio::select! {
            biased;
            _ = &mut close_requested, if product && !closes_window => {
                window.close();
                return Ok(End::Closed);
            }
            _ = drain => {}
        }
    }
    drop((video, controls));
    let (next_generation, paints) = match next_generation {
        Ok(next) => next,
        Err(error) => {
            if !product && !worker_ended {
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
    if !worker_ended {
        if product {
            // Hardware calls are not cancellable. Closing the window must not
            // wait for them; only a new decoder waits for the old one.
            if closes_window {
                return result;
            }
            tokio::select! {
                biased;
                _ = &mut close_requested => {
                    window.close();
                    return Ok(End::Closed);
                }
                _ = &mut decode => {}
            }
        } else {
            // The experiment's evidence writer also runs on this worker.
            decode
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
                .map_err(AttemptError::Local)?;
        }
    }
    if let Some(write) = evidence_write {
        write
            .await
            .map_err(io::Error::other)
            .and_then(|result| result)
            .map_err(AttemptError::Local)?;
    }
    *generation = next_generation;
    result
}

//! End-to-end dual-`NativeClient` QUIC integration tests for the independent
//! `priority = 1` resettable desktop audio stream (`MIOPUNCH-286`).

use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use miocube_native::{
    desktop_stream::{
        AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_SILENCE_HEARTBEAT, AudioFrame, AudioHostState,
        AudioResetReason, AudioSendOutcome, AudioStreamReceiver, AudioStreamSender,
        AudioTelemetryBridge, BacklogSignal, Codec, DEFAULT_AUDIO_BACKLOG_BUDGET,
        DesktopStreamHost, Frame, HostSession, HostStreamItem, MediaResetReason, PROTOCOL_VERSION,
        PlaybackStatus, StreamSettings, VerifiedCapture, ViewerAudioEvent, ViewerCapabilities,
        ViewerEvent, ViewerMediaEvent,
        audio_engine::{AUDIO_FRAME_INTERLEAVED_SAMPLES, AdaptiveJitterBuffer, PopMode},
    },
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    resources::ResourceConfig,
    service_policy::{Service, ServiceRule, now},
};
use p2panda_core::{Hash, VerifyingKey};
use tokio::sync::{mpsc, oneshot};

const BUDGET: Duration = Duration::from_secs(8);

fn valid_av1_keyframe() -> Vec<u8> {
    vec![0x0a, 1, 4, 0x32, 1, 0x10]
}

fn valid_av1_delta() -> Vec<u8> {
    vec![0x32, 1, 0x20]
}

fn local_config() -> ResourceConfig {
    serde_json::from_value(serde_json::json!({
        "defaults": {"revision": 2, "resources": []},
        "replacement": [],
        "disabled": [],
        "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
        "lan_discovery": "Disabled",
        "port_mapping": "Disabled"
    }))
    .unwrap()
}

struct AudioHostHandles {
    inputs: mpsc::UnboundedReceiver<ViewerEvent>,
    video_tx: mpsc::Sender<io::Result<HostStreamItem>>,
    video_backlog: BacklogSignal,
    audio_sender: AudioStreamSender,
    settings_rx: tokio::sync::watch::Receiver<StreamSettings>,
}

struct AudioTestHost {
    initial_audio_state: AudioHostState,
    initial_host_muted: bool,
    handles_tx: Arc<std::sync::Mutex<Option<oneshot::Sender<AudioHostHandles>>>>,
    closed_tx: mpsc::UnboundedSender<()>,
}

impl DesktopStreamHost for AudioTestHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let _guard = DropSignal(self.closed_tx.clone());
            session
                .set_input_capabilities(miocube_native::desktop_stream::InputCapabilities::WINDOWS);
            session.set_initial_audio_state(self.initial_audio_state, self.initial_host_muted);
            let audio_sender = session.audio_sender();
            let video_backlog = session.backlog_signal();
            let settings_rx = session.settings_updates();
            let (video_tx, video_rx) = mpsc::channel(16);
            let (input_tx, inputs) = mpsc::unbounded_channel();

            video_tx
                .send(Ok(HostStreamItem::Frame(Frame {
                    sequence: 1,
                    capture_us: 16_000,
                    random_access: true,
                    data: valid_av1_keyframe(),
                })))
                .await
                .map_err(io::Error::other)?;

            if let Some(tx) = self.handles_tx.lock().unwrap().take() {
                let _ = tx.send(AudioHostHandles {
                    inputs,
                    video_tx,
                    video_backlog,
                    audio_sender,
                    settings_rx,
                });
            }

            session
                .serve_capture(
                    VerifiedCapture::fixture(Codec::Av1, 1920, 1080, Some("custom-av1")),
                    video_rx,
                    None,
                    move |event| input_tx.send(event).map_err(io::Error::other),
                )
                .await
        })
    }
}

struct DropSignal(mpsc::UnboundedSender<()>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

pub(super) async fn setup_admitted_pair() -> (
    tempfile::TempDir,
    NativeClient,
    NativeClient,
    ServiceRule,
    Hash,
) {
    let root = tempfile::tempdir().unwrap();
    let config = local_config();
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    host.export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    let invite = host.issue_precode(now() + 300, Some(2)).await.unwrap();
    let viewer = NativeClient::join_with_resources(
        root.path().join("viewer"),
        &invite,
        Ipv4Addr::LOCALHOST,
        config,
    )
    .await
    .unwrap();
    assert_eq!(
        viewer.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );
    host.sync_services(viewer.address()).await.unwrap();

    let provider = VerifyingKey::from_bytes(host.address().id.as_bytes()).unwrap();
    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let mut rule = ServiceRule {
        members: false,
        guests: false,
        allowed: Default::default(),
        denied: Default::default(),
    };
    rule.allowed.insert(peer);
    let granted = host
        .set_service_rule(provider, Service::DesktopStream, None, rule.clone())
        .await
        .unwrap();
    (root, host, viewer, rule, granted)
}

/// Reads the next audio event directly (WITHOUT polling `ViewerVideo`), proving
/// the session-scoped control demultiplexer delivers `AudioReset` / `AudioState`
/// independently of video polling and fails fast on timeout or stream error.
async fn next_audio_only(audio: &mut AudioStreamReceiver) -> ViewerAudioEvent {
    let deadline = tokio::time::Instant::now() + BUDGET;
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => panic!("timed out waiting for audio event"),
        event = audio.next_event() => event.expect("unexpected audio stream error"),
    }
}

#[tokio::test]
async fn audio_stream_decoupled_from_video_resets_toggles_and_revocation() {
    assert_eq!(PROTOCOL_VERSION, 3);
    assert_eq!(DEFAULT_AUDIO_BACKLOG_BUDGET, Duration::from_millis(150));
    let (_root, host, viewer, mut rule, granted) = setup_admitted_pair().await;
    let provider = VerifyingKey::from_bytes(host.address().id.as_bytes()).unwrap();

    let (handles_tx, handles_rx) = oneshot::channel();
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();
    let test_host = Arc::new(AudioTestHost {
        initial_audio_state: AudioHostState::ProcessLoopback,
        initial_host_muted: true,
        handles_tx: Arc::new(std::sync::Mutex::new(Some(handles_tx))),
        closed_tx,
    });
    host.set_desktop_stream_host_enabled(true, Some(test_host))
        .await
        .unwrap();

    let view = viewer
        .open_desktop_stream_with_settings_at(host.address(), StreamSettings::default())
        .await
        .unwrap();
    assert_eq!(
        view.ready().audio_capture,
        miocube_native::desktop_stream::AudioCaptureKind::WindowsLoopback
    );
    assert_eq!(view.audio_state(), AudioHostState::ProcessLoopback);
    assert!(view.host_muted());
    assert_eq!(view.encoder_name(), Some("custom-av1"));
    assert_eq!(view.initial_audio_epoch(), 1);
    assert_eq!(view.media_epoch(), 1);

    let (mut video, mut input, mut audio) = view.into_parts_with_audio();
    let mut handles = tokio::time::timeout(BUDGET, handles_rx)
        .await
        .unwrap()
        .unwrap();

    // 1. Initial video frame (priority 0) & sequenced audio frames + silence heartbeat (priority 1).
    let first_video = tokio::time::timeout(BUDGET, video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        first_video,
        ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame {
                sequence: 1,
                random_access: true,
                ..
            }
        }
    ));
    input
        .send(ViewerEvent::Presented {
            media_epoch: 1,
            sequence: 1,
        })
        .await
        .unwrap();

    let mut jitter = AdaptiveJitterBuffer::new();
    jitter.begin_epoch(1);
    let status = PlaybackStatus::default();
    status.set_audio_state(AudioHostState::ProcessLoopback, true);
    let mut telemetry = AudioTelemetryBridge::new();

    for seq in 1..=3u32 {
        let frame = AudioFrame::opus(seq, u64::from(seq) * 20_000, vec![0xA0 | (seq as u8); 160]);
        let outcome = handles
            .audio_sender
            .send_frame(frame.clone())
            .await
            .unwrap();
        assert_eq!(outcome, AudioSendOutcome::Sent { audio_epoch: 1 });

        let received = next_audio_only(&mut audio).await;
        assert_eq!(
            received,
            ViewerAudioEvent::Frame {
                audio_epoch: 1,
                frame,
            }
        );
        telemetry.ingest_event(
            &received,
            &mut jitter,
            u64::from(seq) * 20_000,
            Some(&status),
            |_| Some(vec![0.25f32; AUDIO_FRAME_INTERLEAVED_SAMPLES]),
        );
    }
    let mut pcm_out = vec![0.0f32; AUDIO_FRAME_INTERLEAVED_SAMPLES];
    assert_eq!(jitter.pop(&mut pcm_out), PopMode::Audio);

    let heartbeat = AudioFrame::silence_heartbeat(4, 80_000);
    assert_eq!(
        handles
            .audio_sender
            .send_frame(heartbeat.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 1 }
    );
    let received_hb = next_audio_only(&mut audio).await;
    assert_eq!(
        received_hb,
        ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: heartbeat,
        }
    );
    assert_eq!(
        match &received_hb {
            ViewerAudioEvent::Frame { frame, .. } => frame.flags,
            _ => 0,
        },
        AUDIO_FLAG_SILENCE_HEARTBEAT
    );
    telemetry.ingest_event(&received_hb, &mut jitter, 80_000, Some(&status), |_| {
        unreachable!("silence heartbeat must not invoke opus decoder")
    });
    let snap = status.snapshot();
    assert_eq!(snap.audio_state, AudioHostState::ProcessLoopback);
    assert!(snap.host_muted);
    assert!(snap.audio_bitrate_kbps > 0);
    assert_eq!(snap.audio_underruns, 0);
    assert_eq!(snap.audio_resets, 0);
    assert_eq!(jitter.pop(&mut pcm_out), PopMode::SilentHeartbeat);

    // 2. Video MediaReset (media_epoch 1 -> 2) MUST NOT reset or disturb the active audio stream.
    handles.video_backlog.signal();
    let video_reset = tokio::time::timeout(BUDGET, video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        video_reset,
        ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            reason: Some(MediaResetReason::SendBacklog),
            ..
        }
    ));
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 2,
            capture_us: 32_000,
            random_access: true,
            data: valid_av1_keyframe(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame { sequence: 2, .. }
        }
    ));

    // Audio epoch is STILL 1 and frames keep arriving without any AudioReset.
    assert_eq!(handles.audio_sender.audio_epoch(), 1);
    assert_eq!(handles.audio_sender.resets(), 0);
    let post_video_reset_audio = AudioFrame::opus(5, 100_000, vec![0x55; 120]);
    assert_eq!(
        handles
            .audio_sender
            .send_frame(post_video_reset_audio.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 1 }
    );
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: post_video_reset_audio,
        }
    );
    assert_eq!(audio.active_epoch(), 1);
    assert_eq!(audio.resets(), 0);

    // 3. AudioReset (audio_epoch 1 -> 2) MUST be delivered directly to AudioStreamReceiver
    //    even while `video` is NOT polled at all, and MUST NOT reset video media_epoch (stays 2)!
    let new_epoch = handles
        .audio_sender
        .reset_epoch(AudioResetReason::SendBacklog)
        .await
        .unwrap();
    assert_eq!(new_epoch, 2);
    assert_eq!(handles.audio_sender.audio_epoch(), 2);

    // Intentionally DO NOT poll `video`: session-scoped control demux delivers AudioReset directly!
    let audio_reset_ev = next_audio_only(&mut audio).await;
    assert_eq!(
        audio_reset_ev,
        ViewerAudioEvent::EpochReset {
            audio_epoch: 2,
            reason: Some(AudioResetReason::SendBacklog),
        }
    );
    telemetry.ingest_event(&audio_reset_ev, &mut jitter, 120_000, Some(&status), |_| {
        None
    });
    assert_eq!(status.snapshot().audio_resets, 1);

    let recovered_audio = AudioFrame::opus(7, 140_000, vec![0x77; 140]);
    assert_eq!(
        handles
            .audio_sender
            .send_frame(recovered_audio.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 2 }
    );
    let received_recovered = next_audio_only(&mut audio).await;
    let mut expected_recovered = recovered_audio;
    expected_recovered.flags |= AUDIO_FLAG_DISCONTINUITY;
    assert_eq!(
        received_recovered,
        ViewerAudioEvent::Frame {
            audio_epoch: 2,
            frame: expected_recovered,
        }
    );

    // Host mid-session audio state update reaches viewer directly WITHOUT polling `video`!
    handles
        .audio_sender
        .update_host_state(AudioHostState::EndpointLoopbackNoMute, false)
        .await
        .unwrap();
    let state_ev = next_audio_only(&mut audio).await;
    assert_eq!(
        state_ev,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::EndpointLoopbackNoMute,
            host_muted: false,
        }
    );
    assert_eq!(audio.host_state(), AudioHostState::EndpointLoopbackNoMute);
    assert!(!audio.host_muted());

    // Restore host_muted = true before viewer pause to verify honest host_muted reporting while paused!
    handles
        .audio_sender
        .update_host_state(AudioHostState::ProcessLoopback, true)
        .await
        .unwrap();
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }
    );
    assert!(audio.host_muted());

    // Video media_epoch is STILL 2 and delta frame arrives uninterrupted!
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 3,
            capture_us: 48_000,
            random_access: false,
            data: valid_av1_delta(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame {
                sequence: 3,
                random_access: false,
                ..
            }
        }
    ));

    // 4. Mid-session audio_enabled = false -> true stops & resumes audio while video stays on media_epoch 2.
    //    `host_muted` stays honestly `true` while viewer has audio disabled!
    input.set_audio_enabled(false).await.unwrap();
    tokio::time::timeout(BUDGET, handles.settings_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(!handles.settings_rx.borrow().audio_enabled);

    // Delivered directly without polling `video`, with honest `host_muted: true`.
    let disabled_ev = next_audio_only(&mut audio).await;
    assert_eq!(
        disabled_ev,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::DisabledByViewer,
            host_muted: true,
        }
    );
    assert!(audio.is_paused());
    assert!(
        audio.min_accept_epoch() >= 3,
        "pausing epoch 2 must fence min_accept_epoch >= 3, got {}",
        audio.min_accept_epoch()
    );
    assert_eq!(
        handles
            .audio_sender
            .send_frame(AudioFrame::opus(8, 160_000, vec![0x88; 100]))
            .await
            .unwrap(),
        AudioSendOutcome::Paused
    );

    exercise_disabled_devices(&mut handles.audio_sender, &mut audio, 2).await;

    // Video keeps flowing on media_epoch 2 while audio is paused.
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 4,
            capture_us: 64_000,
            random_access: false,
            data: valid_av1_delta(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame { sequence: 4, .. }
        }
    ));

    // Re-enable audio: opens fresh audio_epoch (3) and resumes frames WITHOUT polling `video`.
    input.set_audio_enabled(true).await.unwrap();
    tokio::time::timeout(BUDGET, handles.settings_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(handles.settings_rx.borrow().audio_enabled);

    // Worker reacts automatically to settings_rx and emits EpochReset(3) + StateChanged(ProcessLoopback, true).
    let ev1 = next_audio_only(&mut audio).await;
    let ev2 = next_audio_only(&mut audio).await;
    assert_eq!(
        ev1,
        ViewerAudioEvent::EpochReset {
            audio_epoch: 3,
            reason: Some(AudioResetReason::ViewerResumed),
        }
    );
    assert_eq!(
        ev2,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }
    );
    assert!(!audio.is_paused());
    // A racing device notification is folded into this unused activation.
    assert_eq!(
        handles
            .audio_sender
            .reset_epoch(AudioResetReason::DeviceChanged)
            .await
            .unwrap(),
        3
    );
    assert_eq!(handles.audio_sender.resets(), 2);

    let resumed_frame = AudioFrame::opus(9, 180_000, vec![0x99; 100]);
    assert_eq!(
        handles
            .audio_sender
            .send_frame(resumed_frame.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 3 }
    );
    let mut expected_resumed = resumed_frame;
    expected_resumed.flags |= AUDIO_FLAG_DISCONTINUITY;
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::Frame {
            audio_epoch: 3,
            frame: expected_resumed,
        }
    );

    // Video STILL uninterrupted on media_epoch 2!
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 5,
            capture_us: 80_000,
            random_access: false,
            data: valid_av1_delta(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame { sequence: 5, .. }
        }
    ));

    // 5. Revoking Service::DesktopStream IMMEDIATELY terminates active audio + video streams
    //    even while host `AudioStreamSender` is completely IDLE (NO `send_frame` call after revoke!).
    rule.allowed.clear();
    host.set_service_rule(provider, Service::DesktopStream, Some(granted), rule)
        .await
        .unwrap();

    // Host session exits promptly.
    tokio::time::timeout(BUDGET, closed_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Viewer AudioStreamReceiver terminates IMMEDIATELY while host AudioStreamSender is IDLE!
    let audio_err = tokio::time::timeout(BUDGET, audio.next_event())
        .await
        .unwrap()
        .expect_err("idle audio receiver must terminate immediately on revocation");
    assert!(
        matches!(
            audio_err.kind(),
            io::ErrorKind::PermissionDenied
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
        ),
        "unexpected audio revocation error: {audio_err:?}"
    );
    let video_err = tokio::time::timeout(BUDGET, video.next_event())
        .await
        .unwrap()
        .expect_err("video receiver must terminate on revocation");
    assert_eq!(video_err.kind(), io::ErrorKind::PermissionDenied);

    // Subsequent host `send_frame` reports Cancelled immediately.
    assert_eq!(
        handles
            .audio_sender
            .send_frame(AudioFrame::opus(10, 200_000, vec![0xAA; 64]))
            .await
            .unwrap(),
        AudioSendOutcome::Cancelled
    );

    // Member connection ping still succeeds.
    host.ping(viewer.address()).await.unwrap();
}

#[tokio::test]
async fn audio_stream_default_150ms_backlog_and_queued_age_reset_only_audio() {
    let (_root, host, viewer, _rule, _granted) = setup_admitted_pair().await;

    let (handles_tx, handles_rx) = oneshot::channel();
    let (closed_tx, _closed_rx) = mpsc::unbounded_channel();
    let test_host = Arc::new(AudioTestHost {
        initial_audio_state: AudioHostState::ProcessLoopback,
        initial_host_muted: false,
        handles_tx: Arc::new(std::sync::Mutex::new(Some(handles_tx))),
        closed_tx,
    });
    host.set_desktop_stream_host_enabled(true, Some(test_host))
        .await
        .unwrap();

    let view = viewer
        .open_desktop_stream_with_settings_at(host.address(), StreamSettings::default())
        .await
        .unwrap();
    let (mut video, _input, mut audio) = view.into_parts_with_audio();
    let mut handles = tokio::time::timeout(BUDGET, handles_rx)
        .await
        .unwrap()
        .unwrap();

    // Consume initial video keyframe so session is live on media_epoch 1.
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame { media_epoch: 1, .. }
    ));

    // Part A: Use the DEFAULT 150 ms backlog budget (NO override!) and DO NOT read from `audio`
    // while pushing max-size (4096 B) Opus frames until QUIC stream flow control fills and
    // triggers the 150 ms send backlog reset (epoch 1 -> 2).
    let mut seq = 1u32;
    let mut saw_backlog_reset = None;
    let payload = vec![0x42u8; 4096];
    let stall_started = Instant::now();
    for _ in 0..1024 {
        let outcome = handles
            .audio_sender
            .send_frame(AudioFrame::opus(
                seq,
                u64::from(seq) * 20_000,
                payload.clone(),
            ))
            .await
            .unwrap();
        seq += 1;
        if let AudioSendOutcome::ResetBacklog { new_epoch } = outcome {
            saw_backlog_reset = Some(new_epoch);
            break;
        }
    }
    let new_epoch = saw_backlog_reset
        .expect("expected QUIC flow-control stall to trigger default 150ms audio backlog reset");
    assert_eq!(new_epoch, 2);
    assert!(
        stall_started.elapsed() >= Duration::from_millis(140),
        "default 150ms backlog budget should wait ~150ms before resetting, elapsed={:?}",
        stall_started.elapsed()
    );

    // Send a fresh frame on recovered epoch 2 and verify viewer jumps cleanly to epoch 2
    // WITHOUT polling `video`, checking deadline first and failing fast on errors.
    let recovery_frame = AudioFrame::opus(seq, u64::from(seq) * 20_000, vec![0x7Au8; 96]);
    seq += 1;
    assert_eq!(
        handles
            .audio_sender
            .send_frame(recovery_frame.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 2 }
    );

    let deadline = tokio::time::Instant::now() + BUDGET;
    let mut saw_epoch2_reset = false;
    let mut saw_epoch2_frame = false;
    while !saw_epoch2_frame {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for epoch 2 audio recovery (saw_reset={saw_epoch2_reset})"
        );
        let ev = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                panic!("timed out waiting for epoch 2 audio recovery (saw_reset={saw_epoch2_reset})");
            }
            ev = audio.next_event() => ev.expect("unexpected audio error during epoch 2 recovery"),
        };
        match ev {
            ViewerAudioEvent::EpochReset { audio_epoch: 2, .. } => {
                saw_epoch2_reset = true;
            }
            ViewerAudioEvent::Frame {
                audio_epoch: 2,
                frame,
            } => {
                assert_eq!(frame.seq, recovery_frame.seq);
                assert_eq!(frame.payload, recovery_frame.payload);
                assert_ne!(frame.flags & AUDIO_FLAG_DISCONTINUITY, 0);
                saw_epoch2_frame = true;
            }
            ViewerAudioEvent::Frame { audio_epoch: 1, .. } => {}
            other => panic!("unexpected audio event: {other:?}"),
        }
    }
    assert!(saw_epoch2_reset, "expected EpochReset for audio_epoch 2");

    // Part B: Queued frame age > 150 ms MUST reset audio (epoch 2 -> 3) AND discard
    // queued stale frames behind it so they are NEVER delivered on epoch 3.
    let stale_head_seq = seq;
    let stale_queued_1 = seq + 1;
    let stale_queued_2 = seq + 2;
    let fresh_epoch3_seq = seq + 3;
    let aged_at = Instant::now() - Duration::from_millis(160);
    let rx_aged = handles
        .audio_sender
        .enqueue_frame_at(
            AudioFrame::opus(
                stale_head_seq,
                u64::from(stale_head_seq) * 20_000,
                vec![0xE1; 64],
            ),
            aged_at,
        )
        .unwrap();
    let rx_stale_1 = handles
        .audio_sender
        .enqueue_frame(AudioFrame::opus(
            stale_queued_1,
            u64::from(stale_queued_1) * 20_000,
            vec![0xE2; 64],
        ))
        .unwrap();
    let rx_stale_2 = handles
        .audio_sender
        .enqueue_frame(AudioFrame::opus(
            stale_queued_2,
            u64::from(stale_queued_2) * 20_000,
            vec![0xE3; 64],
        ))
        .unwrap();

    assert_eq!(
        tokio::time::timeout(BUDGET, rx_aged)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        AudioSendOutcome::ResetBacklog { new_epoch: 3 }
    );
    // Queued stale frames behind the aged frame must be discarded (ResetBacklog, NOT Sent).
    let out_stale_1 = tokio::time::timeout(BUDGET, rx_stale_1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let out_stale_2 = tokio::time::timeout(BUDGET, rx_stale_2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(out_stale_1, AudioSendOutcome::ResetBacklog { new_epoch: 3 })
            || handles.audio_sender.dropped_stale_frames() >= 1,
        "queued stale frame 1 should be discarded on reset, got {out_stale_1:?}"
    );
    assert!(
        matches!(out_stale_2, AudioSendOutcome::ResetBacklog { new_epoch: 3 })
            || handles.audio_sender.dropped_stale_frames() >= 1,
        "queued stale frame 2 should be discarded on reset, got {out_stale_2:?}"
    );

    let fresh_epoch3 = AudioFrame::opus(
        fresh_epoch3_seq,
        u64::from(fresh_epoch3_seq) * 20_000,
        vec![0x33u8; 80],
    );
    assert_eq!(
        handles
            .audio_sender
            .send_frame(fresh_epoch3.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 3 }
    );

    let mut saw_epoch3_reset = false;
    let mut saw_epoch3_frame = false;
    let deadline3 = tokio::time::Instant::now() + BUDGET;
    while !saw_epoch3_frame {
        let ev = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline3) => {
                panic!("timed out waiting for epoch 3 recovery");
            }
            ev = audio.next_event() => ev.expect("unexpected audio error during epoch 3 recovery"),
        };
        match ev {
            ViewerAudioEvent::EpochReset { audio_epoch: 3, .. } => saw_epoch3_reset = true,
            ViewerAudioEvent::Frame {
                audio_epoch: 3,
                frame,
            } => {
                assert_ne!(
                    frame.seq, stale_head_seq,
                    "aged frame must not be sent on epoch 3"
                );
                if frame.seq == fresh_epoch3.seq {
                    assert_eq!(frame.payload, fresh_epoch3.payload);
                    assert_ne!(frame.flags & AUDIO_FLAG_DISCONTINUITY, 0);
                    saw_epoch3_frame = true;
                }
            }
            other => panic!("unexpected epoch 3 event: {other:?}"),
        }
    }
    assert!(saw_epoch3_reset);

    // Video stream remained completely uninterrupted on media_epoch 1!
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 2,
            capture_us: 32_000,
            random_access: false,
            data: valid_av1_delta(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame { sequence: 2, .. }
        }
    ));
}

#[tokio::test]
async fn audio_initial_disabled_reports_honest_host_muted_and_resumes_cleanly() {
    let (_root, host, viewer, _rule, _granted) = setup_admitted_pair().await;

    let (handles_tx, handles_rx) = oneshot::channel();
    let (closed_tx, _closed_rx) = mpsc::unbounded_channel();
    let test_host = Arc::new(AudioTestHost {
        initial_audio_state: AudioHostState::ProcessLoopback,
        initial_host_muted: true,
        handles_tx: Arc::new(std::sync::Mutex::new(Some(handles_tx))),
        closed_tx,
    });
    host.set_desktop_stream_host_enabled(true, Some(test_host))
        .await
        .unwrap();

    let mut initial_settings = StreamSettings::default();
    initial_settings.audio_enabled = false;
    let view = viewer
        .open_desktop_stream_with_settings_at(host.address(), initial_settings)
        .await
        .unwrap();
    assert_eq!(view.audio_state(), AudioHostState::DisabledByViewer);
    // Honest host_muted reporting even when viewer opens with audio disabled!
    assert!(view.host_muted());
    assert_eq!(view.initial_audio_epoch(), 0);

    let (mut video, mut input, mut audio) = view.into_parts_with_audio();
    assert!(audio.is_paused());
    let mut handles = tokio::time::timeout(BUDGET, handles_rx)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        handles
            .audio_sender
            .send_frame(AudioFrame::opus(1, 20_000, vec![0x11; 64]))
            .await
            .unwrap(),
        AudioSendOutcome::Paused
    );

    exercise_disabled_devices(&mut handles.audio_sender, &mut audio, 0).await;

    // Enable audio mid-session without touching or polling `video`.
    input.set_audio_enabled(true).await.unwrap();
    tokio::time::timeout(BUDGET, handles.settings_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(handles.settings_rx.borrow().audio_enabled);

    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::EpochReset {
            audio_epoch: 1,
            reason: Some(AudioResetReason::ViewerResumed),
        }
    );
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }
    );
    assert!(!audio.is_paused());

    let frame = AudioFrame::opus(2, 40_000, vec![0x22; 64]);
    assert_eq!(
        handles
            .audio_sender
            .send_frame(frame.clone())
            .await
            .unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 1 }
    );
    let mut expected = frame;
    expected.flags |= AUDIO_FLAG_DISCONTINUITY;
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::Frame {
            audio_epoch: 1,
            frame: expected,
        }
    );

    // The capture worker announces DeviceChanged before it reports a healthy
    // device. No replacement is usable until that second notification.
    let sender = &mut handles.audio_sender;
    sender
        .update_host_state(AudioHostState::Unavailable, false)
        .await
        .unwrap();
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::Unavailable,
            host_muted: false,
        }
    );
    for reason in [
        AudioResetReason::SendBacklog,
        AudioResetReason::DeviceChanged,
    ] {
        assert_eq!(sender.reset_epoch(reason).await.unwrap(), 1);
    }
    sender
        .update_host_state(AudioHostState::ProcessLoopback, true)
        .await
        .unwrap();
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::EpochReset {
            audio_epoch: 2,
            reason: Some(AudioResetReason::DeviceChanged),
        }
    );
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::StateChanged {
            state: AudioHostState::ProcessLoopback,
            host_muted: true,
        }
    );
    assert_eq!(sender.resets(), 2);
    let mut recovered = AudioFrame::opus(3, 60_000, vec![0x33; 64]);
    assert_eq!(
        sender.send_frame(recovered.clone()).await.unwrap(),
        AudioSendOutcome::Sent { audio_epoch: 2 }
    );
    recovered.flags |= AUDIO_FLAG_DISCONTINUITY;
    assert_eq!(
        next_audio_only(&mut audio).await,
        ViewerAudioEvent::Frame {
            audio_epoch: 2,
            frame: recovered
        }
    );

    // Video remained cleanly on media_epoch 1 the whole time.
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame { sequence: 1, .. }
        }
    ));
}

async fn exercise_disabled_devices(
    sender: &mut AudioStreamSender,
    audio: &mut AudioStreamReceiver,
    epoch: u64,
) {
    let resets = sender.resets();
    for (state, muted) in [
        (AudioHostState::Unavailable, false),
        (AudioHostState::ProcessLoopback, true),
    ] {
        assert_eq!(
            sender
                .reset_epoch(AudioResetReason::DeviceChanged)
                .await
                .unwrap(),
            epoch
        );
        sender.update_host_state(state, muted).await.unwrap();
        assert_eq!(
            next_audio_only(audio).await,
            ViewerAudioEvent::StateChanged {
                state: AudioHostState::DisabledByViewer,
                host_muted: muted,
            }
        );
        assert_eq!(sender.audio_epoch(), epoch);
        assert_eq!(sender.resets(), resets);
        assert_eq!(
            sender
                .send_frame(AudioFrame::opus(20, 400_000, vec![1; 64]))
                .await
                .unwrap(),
            AudioSendOutcome::Paused
        );
    }
}

#[tokio::test]
async fn video_only_offer_survives_device_loss_and_recovery_with_input() {
    let (_root, host, viewer, _, _) = setup_admitted_pair().await;
    let (handles_tx, handles_rx) = oneshot::channel();
    let (closed_tx, _) = mpsc::unbounded_channel();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(AudioTestHost {
            initial_audio_state: AudioHostState::ProcessLoopback,
            initial_host_muted: true,
            handles_tx: Arc::new(std::sync::Mutex::new(Some(handles_tx))),
            closed_tx,
        })),
    )
    .await
    .unwrap();
    let mut settings = StreamSettings::with_codec(Codec::Av1);
    settings.audio_enabled = false;
    let mut caps = ViewerCapabilities::desktop(Codec::Av1);
    caps.opus_48k_stereo = false;
    let view = viewer
        .open_desktop_stream_with_capabilities_at(host.address(), settings, caps)
        .await
        .unwrap();
    assert_eq!(view.initial_audio_epoch(), 0);
    let (mut video, mut input, mut audio) = view.into_parts_with_audio();
    let mut handles = handles_rx.await.unwrap();
    assert_eq!(video.next().await.unwrap().sequence, 1);
    input
        .send(ViewerEvent::Presented {
            media_epoch: 1,
            sequence: 1,
        })
        .await
        .unwrap();
    let stamp = input.input_stamp().unwrap();
    exercise_disabled_devices(&mut handles.audio_sender, &mut audio, 0).await;
    handles
        .video_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 2,
            capture_us: 32_000,
            random_access: false,
            data: valid_av1_delta(),
        })))
        .await
        .unwrap();
    assert_eq!(video.next().await.unwrap().sequence, 2);
    assert_eq!(input.input_stamp(), Some(stamp));
    let key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(key.clone()).await.unwrap();
    input.send(ViewerEvent::ReleaseInput).await.unwrap();
    for expected in [key, ViewerEvent::ReleaseInput] {
        assert_eq!(
            tokio::time::timeout(BUDGET, handles.inputs.recv())
                .await
                .unwrap(),
            Some(expected)
        );
    }
    assert_eq!(handles.audio_sender.sent_frames(), 0);
    drop((video, input, audio));
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

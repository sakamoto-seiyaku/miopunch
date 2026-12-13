//! Member transport, four-channel QUIC, and persistent host authorization integration test.
use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use miocube_native::{
    desktop_stream::{
        BacklogSignal, Codec, DesktopStreamHost, EncodeResolutionCap, Frame, HostSession,
        HostStreamItem, InputCapabilities, KeyframeReason, MaxBitrate, MediaResetReason, Rotation,
        StreamSettings, TargetFps, VerifiedCapture, ViewerEvent, ViewerMediaEvent,
        encode_dimensions_for_cap,
    },
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    resources::ResourceConfig,
    service_policy::{Service, ServiceRule, now},
};
use p2panda_core::VerifyingKey;
use tokio::sync::mpsc;

const BUDGET: Duration = Duration::from_secs(8);

fn valid_av1_keyframe() -> Vec<u8> {
    vec![0x0a, 1, 4, 0x32, 1, 0x10]
}

fn local_config() -> ResourceConfig {
    serde_json::from_value(serde_json::json!({
        "defaults": {"revision": 2, "resources": []}, "replacement": [],
        "disabled": [], "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
        "lan_discovery": "Disabled", "port_mapping": "Disabled"
    }))
    .unwrap()
}

#[derive(Debug, Eq, PartialEq)]
enum Observed {
    Opened(Codec),
    Input(ViewerEvent),
    Closed,
}

struct BoundaryHost(mpsc::UnboundedSender<Observed>);
struct CloseNotice(mpsc::UnboundedSender<Observed>);
impl Drop for CloseNotice {
    fn drop(&mut self) {
        let _ = self.0.send(Observed::Closed);
    }
}

impl DesktopStreamHost for BoundaryHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let codec = session.initial_settings().codec;
        Box::pin(async move {
            let _close = CloseNotice(self.0.clone());
            self.0
                .send(Observed::Opened(codec))
                .map_err(io::Error::other)?;
            let (frames, source) = mpsc::channel(1);
            frames
                .send(Ok(Frame {
                    sequence: 3,
                    capture_us: 32000,
                    random_access: true,
                    data: valid_av1_keyframe(),
                }))
                .await
                .map_err(io::Error::other)?;
            session
                .serve_frames(source, |event| {
                    self.0
                        .send(Observed::Input(event))
                        .map_err(io::Error::other)
                })
                .await
        })
    }
}

async fn assert_open_refused(viewer: &NativeClient, host: &NativeClient, kind: io::ErrorKind) {
    let Err(error) = viewer
        .open_desktop_stream_at(host.address(), Codec::Av1)
        .await
    else {
        panic!("desktop stream unexpectedly opened while expecting {kind:?}");
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(kind),
        "{error}"
    );
}

#[tokio::test]
async fn desktop_stream_uses_member_access_and_revokes_a_live_view_without_closing_ping() {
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
        config.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        viewer.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );
    let other = NativeClient::join_with_resources(
        root.path().join("other"),
        &invite,
        Ipv4Addr::LOCALHOST,
        config,
    )
    .await
    .unwrap();
    assert_eq!(
        other.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );
    host.sync_services(viewer.address()).await.unwrap();
    host.sync_services(other.address()).await.unwrap();

    assert_open_refused(&viewer, &host, io::ErrorKind::PermissionDenied).await;
    let provider = VerifyingKey::from_bytes(host.address().id.as_bytes()).unwrap();
    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let other_peer = VerifyingKey::from_bytes(other.address().id.as_bytes()).unwrap();
    let mut rule = ServiceRule {
        members: false,
        guests: false,
        allowed: Default::default(),
        denied: Default::default(),
    };
    let restricted = host
        .set_service_rule(provider, Service::DesktopStream, None, rule.clone())
        .await
        .unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    host.set_desktop_stream_host_enabled(true, Some(Arc::new(BoundaryHost(observed))))
        .await
        .unwrap();
    assert_open_refused(&viewer, &host, io::ErrorKind::PermissionDenied).await;
    assert!(
        events.try_recv().is_err(),
        "unauthorized viewer reached the host"
    );
    rule.allowed.insert(peer);
    rule.allowed.insert(other_peer);
    let granted = host
        .set_service_rule(
            provider,
            Service::DesktopStream,
            Some(restricted),
            rule.clone(),
        )
        .await
        .unwrap();
    let mut view = viewer
        .open_desktop_stream_at(host.address(), Codec::Av1)
        .await
        .unwrap();
    let media_epoch = view.media_epoch();
    let (video, input) = view.parts();
    let frame = tokio::time::timeout(BUDGET, video.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.data, valid_av1_keyframe());
    input
        .send(ViewerEvent::Presented {
            media_epoch,
            sequence: frame.sequence,
        })
        .await
        .unwrap();
    let key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(key.clone()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Opened(Codec::Av1))
    );
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(key))
    );
    // Single-viewer mutex rejects a different authorized member with WouldBlock/Busy.
    assert_open_refused(&other, &host, io::ErrorKind::WouldBlock).await;

    rule.allowed.clear();
    host.set_service_rule(provider, Service::DesktopStream, Some(granted), rule)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Closed)
    );
    assert_eq!(
        tokio::time::timeout(BUDGET, video.next())
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_open_refused(&viewer, &host, io::ErrorKind::PermissionDenied).await;
    assert_eq!(viewer.ping(host.address()).await.unwrap()["reply"], "PONG");
    drop(view);
    other.close().await.unwrap();
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

struct BacklogHost {
    events: mpsc::UnboundedSender<Observed>,
    frames: Mutex<Option<mpsc::Receiver<io::Result<Frame>>>>,
    keyframe_tx: Mutex<Option<tokio::sync::oneshot::Sender<Arc<AtomicBool>>>>,
}

impl DesktopStreamHost for BacklogHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let codec = session.initial_settings().codec;
        let frames = self.frames.lock().unwrap().take().unwrap();
        let keyframe_tx = self.keyframe_tx.lock().unwrap().take();
        Box::pin(async move {
            let _close = CloseNotice(self.events.clone());
            self.events
                .send(Observed::Opened(codec))
                .map_err(io::Error::other)?;
            session.set_backlog_budget(Duration::from_millis(80));
            if let Some(tx) = keyframe_tx {
                let _ = tx.send(session.keyframe_request());
            }
            session
                .serve_frames(frames, |event| {
                    self.events
                        .send(Observed::Input(event))
                        .map_err(io::Error::other)
                })
                .await
        })
    }
}

#[tokio::test]
async fn desktop_stream_three_channel_quic_recovers_from_media_reset_and_routes_datagram_motion() {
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
    let invite = host.issue_precode(now() + 300, Some(1)).await.unwrap();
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

    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    let (frame_tx, frame_rx) = mpsc::channel::<io::Result<Frame>>(8);
    let (kf_tx, kf_rx) = tokio::sync::oneshot::channel();
    host.set_desktop_stream_member_allowed(peer, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(BacklogHost {
            events: observed,
            frames: Mutex::new(Some(frame_rx)),
            keyframe_tx: Mutex::new(Some(kf_tx)),
        })),
    )
    .await
    .unwrap();

    frame_tx
        .send(Ok(Frame {
            sequence: 1,
            capture_us: 1_000,
            random_access: true,
            data: valid_av1_keyframe(),
        }))
        .await
        .unwrap();

    let mut view = viewer
        .open_desktop_stream_at(host.address(), Codec::Av1)
        .await
        .unwrap();
    let keyframe = tokio::time::timeout(BUDGET, kf_rx).await.unwrap().unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Opened(Codec::Av1))
    );

    let (video, input) = view.parts();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame {
                sequence: 1,
                random_access: true,
                ..
            }
        }
    ));
    // Pre-Presented datagram & key must be dropped by the host fence, never replayed.
    assert!(input.uses_datagrams());
    input
        .send(ViewerEvent::Pointer { x: 111, y: 222 })
        .await
        .unwrap();
    input
        .send(ViewerEvent::Key {
            usage: 9,
            down: true,
        })
        .await
        .unwrap();
    input
        .send(ViewerEvent::Presented {
            media_epoch: 1,
            sequence: 1,
        })
        .await
        .unwrap();
    // Synchronize host processing of Presented on the ordered control stream before
    // sending unreliable b"DS" datagrams (which can otherwise race ahead of streams).
    let ready_key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(ready_key.clone()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ready_key))
    );

    // Pointer motion over b"DS" datagram arrives cleanly once input_ready is open.
    input
        .send(ViewerEvent::Pointer { x: 12000, y: 24000 })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::Pointer { x: 12000, y: 24000 }))
    );

    // Trigger keyframe request -> media stream resets to epoch 2 inside the same session.
    input
        .request_keyframe(1, KeyframeReason::SequenceGap)
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            reason: Some(MediaResetReason::KeyframeRequested),
            ..
        }
    ));
    assert!(keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );

    // Send a forced IDR for epoch 2.
    frame_tx
        .send(Ok(Frame {
            sequence: 2,
            capture_us: 20_000,
            random_access: true,
            data: valid_av1_keyframe(),
        }))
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
                sequence: 2,
                random_access: true,
                ..
            }
        }
    ));

    // Now inject a sequence jump (backlog frame drop) -> epoch 3 reset + forced IDR.
    frame_tx
        .send(Ok(Frame {
            sequence: 6,
            capture_us: 80_000,
            random_access: false,
            data: vec![0x32, 1, 0x99],
        }))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 3,
            reason: Some(MediaResetReason::SendBacklog),
            ..
        }
    ));
    assert!(keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );
    frame_tx
        .send(Ok(Frame {
            sequence: 7,
            capture_us: 96_000,
            random_access: true,
            data: valid_av1_keyframe(),
        }))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 3,
            frame: Frame {
                sequence: 7,
                random_access: true,
                ..
            }
        }
    ));

    // Present epoch 3 and confirm automatic datagram->control fallback delivers pointer motion.
    input
        .send(ViewerEvent::Presented {
            media_epoch: 3,
            sequence: 7,
        })
        .await
        .unwrap();
    input.disable_datagrams();
    assert!(!input.uses_datagrams());
    input
        .send(ViewerEvent::Pointer { x: 4000, y: 5000 })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::Pointer { x: 4000, y: 5000 }))
    );

    drop(frame_tx);
    drop(view);
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Closed)
    );
    assert_eq!(viewer.ping(host.address()).await.unwrap()["reply"], "PONG");
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

fn valid_hevc_keyframe() -> Vec<u8> {
    vec![
        0, 0, 0, 1, 0x40, 0x01, 0x0c, // VPS (32)
        0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS (33)
        0, 0, 0, 1, 0x44, 0x01, 0xc0, // PPS (34)
        0, 0, 0, 1, 0x26, 0x01, 0xaf, // IDR_W_RADL (19)
    ]
}

fn valid_h264_keyframe() -> Vec<u8> {
    vec![
        0, 0, 0, 1, 0x67, 0x42, // SPS (7)
        0, 0, 0, 1, 0x68, 0xce, // PPS (8)
        0, 0, 0, 1, 0x65, 0x88, // IDR (5)
    ]
}

struct LiveSettingsHandles {
    initial_settings: StreamSettings,
    backlog: BacklogSignal,
    keyframe: Arc<AtomicBool>,
    item_tx: mpsc::Sender<io::Result<HostStreamItem>>,
}

struct LiveSettingsHost {
    events: mpsc::UnboundedSender<Observed>,
    observed_settings: mpsc::UnboundedSender<StreamSettings>,
    handles_tx: Mutex<Option<tokio::sync::oneshot::Sender<LiveSettingsHandles>>>,
}

impl DesktopStreamHost for LiveSettingsHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let codec = session.initial_settings().codec;
        let handles_tx = self.handles_tx.lock().unwrap().take();
        Box::pin(async move {
            let _close = CloseNotice(self.events.clone());
            self.events
                .send(Observed::Opened(codec))
                .map_err(io::Error::other)?;
            let initial_settings = session.initial_settings();
            let (init_w, init_h) =
                encode_dimensions_for_cap(2560, 1440, initial_settings.resolution_cap)?;
            let mut settings_rx = session.settings_updates();
            let backlog = session.backlog_signal();
            let keyframe = session.keyframe_request();
            let (item_tx, item_rx) = mpsc::channel::<io::Result<HostStreamItem>>(8);

            // Seed initial AV1 IDR frame.
            item_tx
                .send(Ok(HostStreamItem::Frame(Frame {
                    sequence: 1,
                    capture_us: 10_000,
                    random_access: true,
                    data: valid_av1_keyframe(),
                })))
                .await
                .map_err(io::Error::other)?;

            if let Some(tx) = handles_tx {
                let _ = tx.send(LiveSettingsHandles {
                    initial_settings,
                    backlog,
                    keyframe,
                    item_tx: item_tx.clone(),
                });
            }

            let settings_log = self.observed_settings.clone();
            let reconfig_tx = item_tx.clone();
            let watcher = tokio::spawn(async move {
                let mut seq = 10u64;
                while settings_rx.changed().await.is_ok() {
                    let updated = *settings_rx.borrow_and_update();
                    let _ = settings_log.send(updated);
                    let Ok((w, h)) = encode_dimensions_for_cap(2560, 1440, updated.resolution_cap)
                    else {
                        break;
                    };
                    let (name, data) = match updated.codec {
                        Codec::Av1 => (Some("custom-av1"), valid_av1_keyframe()),
                        Codec::Hevc => (None, valid_hevc_keyframe()),
                        Codec::H264 => (Some("mediacodec-h264"), valid_h264_keyframe()),
                    };
                    let item = HostStreamItem::Reconfigured {
                        capture: VerifiedCapture::fixture(updated.codec, w, h, name),
                        first_frame: Frame {
                            sequence: seq,
                            capture_us: seq * 10_000,
                            random_access: true,
                            data,
                        },
                        topology: None,
                        on_epoch_switch: None,
                    };
                    seq += 10;
                    if reconfig_tx.send(Ok(item)).await.is_err() {
                        break;
                    }
                }
            });

            let result = session
                .serve_capture(
                    VerifiedCapture::fixture(codec, init_w, init_h, Some("custom-av1")),
                    item_rx,
                    None,
                    |event| {
                        self.events
                            .send(Observed::Input(event))
                            .map_err(io::Error::other)
                    },
                )
                .await;
            watcher.abort();
            result
        })
    }
}

#[tokio::test]
async fn desktop_stream_live_update_settings_and_non_blocking_backlog_preserve_control_session() {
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
    let invite = host.issue_precode(now() + 300, Some(1)).await.unwrap();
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

    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    let (settings_log_tx, mut settings_log_rx) = mpsc::unbounded_channel();
    let (handles_tx, handles_rx) = tokio::sync::oneshot::channel();
    host.set_desktop_stream_member_allowed(peer, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(LiveSettingsHost {
            events: observed,
            observed_settings: settings_log_tx,
            handles_tx: Mutex::new(Some(handles_tx)),
        })),
    )
    .await
    .unwrap();

    let initial_settings = StreamSettings {
        codec: Codec::Av1,
        resolution_cap: EncodeResolutionCap::P1080,
        target_fps: TargetFps::Fps60,
        max_bitrate: MaxBitrate::Mbps10,
        host_display_mode: Default::default(),
        display_id: None,
        client_monitor_size: None,
        constant_fps: false,
        audio_enabled: true,
    };
    let mut view = viewer
        .open_desktop_stream_with_settings_at(host.address(), initial_settings)
        .await
        .unwrap();
    let handles = tokio::time::timeout(BUDGET, handles_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(handles.initial_settings, initial_settings);
    assert_eq!(view.frame_size(), (1920, 1080));
    assert_eq!(view.encoder_name(), Some("custom-av1"));
    assert_eq!(view.media_epoch(), 1);
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Opened(Codec::Av1))
    );

    let (video, input) = view.parts();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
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
    let first_key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(first_key.clone()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(first_key))
    );

    // 1. Live in-session UpdateSettings: AV1 1080p60 10Mbps -> HEVC 720p120 20Mbps.
    let hevc_settings = StreamSettings {
        codec: Codec::Hevc,
        resolution_cap: EncodeResolutionCap::P720,
        target_fps: TargetFps::Fps120,
        max_bitrate: MaxBitrate::Mbps20,
        host_display_mode: Default::default(),
        display_id: None,
        client_monitor_size: None,
        constant_fps: false,
        audio_enabled: true,
    };
    input.update_settings(hevc_settings).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, settings_log_rx.recv())
            .await
            .unwrap(),
        Some(hevc_settings)
    );
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            rotation: Rotation::R0,
            codec: Codec::Hevc,
            encoder_name: None,
            width: 1280,
            height: 720,
            reason: Some(MediaResetReason::SettingsChanged),
        }
    ));
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame {
                sequence: 10,
                random_access: true,
                ..
            }
        }
    ));
    assert_eq!(video.codec(), Codec::Hevc);
    assert_eq!(video.frame_size(), (1280, 720));
    assert_eq!(video.encoder_name(), None);
    assert_eq!(host.desktop_stream_status().encoder, Some(Codec::Hevc));

    // Control stream stayed live across the switch (ReleaseInput fires on epoch reset,
    // followed by our new key once epoch 2 is Presented).
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );
    input
        .send(ViewerEvent::Presented {
            media_epoch: 2,
            sequence: 10,
        })
        .await
        .unwrap();
    let second_key = ViewerEvent::Key {
        usage: 5,
        down: true,
    };
    input.send(second_key.clone()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(second_key))
    );

    // 2. Non-blocking capture backlog signal immediately resets only the media stream.
    handles.backlog.signal();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 3,
            rotation: Rotation::R0,
            codec: Codec::Hevc,
            encoder_name: None,
            width: 1280,
            height: 720,
            reason: Some(MediaResetReason::SendBacklog),
        }
    ));
    assert!(handles.keyframe.swap(false, Ordering::AcqRel));
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );
    handles
        .item_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 11,
            capture_us: 110_000,
            random_access: true,
            data: valid_hevc_keyframe(),
        })))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 3,
            frame: Frame {
                sequence: 11,
                random_access: true,
                ..
            }
        }
    ));

    // 3. Second live in-session switch: HEVC 720p -> H.264 Original (2560x1440) 30fps Auto.
    let h264_settings = StreamSettings {
        codec: Codec::H264,
        resolution_cap: EncodeResolutionCap::Original,
        target_fps: TargetFps::Fps30,
        max_bitrate: MaxBitrate::Auto,
        host_display_mode: Default::default(),
        display_id: None,
        client_monitor_size: None,
        constant_fps: false,
        audio_enabled: true,
    };
    input.update_settings(h264_settings).await.unwrap();
    assert_eq!(
        tokio::time::timeout(BUDGET, settings_log_rx.recv())
            .await
            .unwrap(),
        Some(h264_settings)
    );
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 4,
            rotation: Rotation::R0,
            codec: Codec::H264,
            encoder_name: _,
            width: 2560,
            height: 1440,
            reason: Some(MediaResetReason::SettingsChanged),
        }
    ));
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 4,
            frame: Frame {
                sequence: 20,
                random_access: true,
                ..
            }
        }
    ));
    assert_eq!(video.codec(), Codec::H264);
    assert_eq!(video.frame_size(), (2560, 1440));
    assert_eq!(
        host.desktop_stream_status().encoder_name(),
        Some("mediacodec-h264")
    );
    assert_eq!(host.desktop_stream_status().encoder, Some(Codec::H264));

    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Input(ViewerEvent::ReleaseInput))
    );

    // Control session was never torn down or re-opened (only one Observed::Opened ever arrived).
    drop(handles.item_tx);
    drop(view);
    assert_eq!(
        tokio::time::timeout(BUDGET, events.recv()).await.unwrap(),
        Some(Observed::Closed)
    );
    assert_eq!(viewer.ping(host.address()).await.unwrap()["reply"], "PONG");
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

struct ReconfigCallbackHost {
    item_rx: Mutex<Option<mpsc::Receiver<io::Result<HostStreamItem>>>>,
    result_tx: Mutex<Option<tokio::sync::oneshot::Sender<io::Result<()>>>>,
}

impl DesktopStreamHost for ReconfigCallbackHost {
    fn serve(
        &self,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let item_rx = self
                .item_rx
                .lock()
                .unwrap()
                .take()
                .expect("single session item_rx");
            let result = session
                .serve_capture(
                    VerifiedCapture::fixture(Codec::Av1, 1920, 1080, None),
                    item_rx,
                    None,
                    |_| Ok(()),
                )
                .await;
            let report = match &result {
                Ok(()) => Ok(()),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            };
            if let Some(tx) = self.result_tx.lock().unwrap().take() {
                let _ = tx.send(report);
            }
            result
        })
    }
}

#[tokio::test]
async fn desktop_stream_reconfigured_on_epoch_switch_fires_only_after_reset_media_succeeds() {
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
    let invite = host.issue_precode(now() + 300, Some(1)).await.unwrap();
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

    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    host.set_desktop_stream_member_allowed(peer, true)
        .await
        .unwrap();

    // 1. In-session Reconfigured: callback fires once after valid reset_media / MediaReset,
    //    and never fires when a subsequent Reconfigured fails validation.
    let (item_tx, item_rx) = mpsc::channel(4);
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(ReconfigCallbackHost {
            item_rx: Mutex::new(Some(item_rx)),
            result_tx: Mutex::new(Some(result_tx)),
        })),
    )
    .await
    .unwrap();

    item_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 1,
            capture_us: 10_000,
            random_access: true,
            data: valid_av1_keyframe(),
        })))
        .await
        .unwrap();

    let mut view = viewer
        .open_desktop_stream_at(host.address(), Codec::Av1)
        .await
        .unwrap();
    let (video, _input) = view.parts();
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

    let switched_ok = Arc::new(AtomicUsize::new(0));
    let cb_ok = switched_ok.clone();
    item_tx
        .send(Ok(HostStreamItem::Reconfigured {
            capture: VerifiedCapture::fixture(Codec::Hevc, 1280, 720, None),
            first_frame: Frame {
                sequence: 10,
                capture_us: 100_000,
                random_access: true,
                data: valid_hevc_keyframe(),
            },
            topology: None,
            on_epoch_switch: Some(Box::new(move || {
                cb_ok.fetch_add(1, Ordering::SeqCst);
            })),
        }))
        .await
        .unwrap();

    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            rotation: Rotation::R0,
            codec: Codec::Hevc,
            encoder_name: None,
            width: 1280,
            height: 720,
            reason: Some(MediaResetReason::SettingsChanged),
        }
    ));
    assert!(matches!(
        tokio::time::timeout(BUDGET, video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 2,
            frame: Frame { sequence: 10, .. }
        }
    ));
    assert_eq!(switched_ok.load(Ordering::SeqCst), 1);

    // Invalid in-session Reconfigured (non-keyframe first_frame) must abort before
    // reset_media and must NOT invoke on_epoch_switch.
    let switched_bad = Arc::new(AtomicUsize::new(0));
    let cb_bad = switched_bad.clone();
    item_tx
        .send(Ok(HostStreamItem::Reconfigured {
            capture: VerifiedCapture::fixture(Codec::H264, 1280, 720, None),
            first_frame: Frame {
                sequence: 20,
                capture_us: 200_000,
                random_access: false,
                data: valid_h264_keyframe(),
            },
            topology: None,
            on_epoch_switch: Some(Box::new(move || {
                cb_bad.fetch_add(1, Ordering::SeqCst);
            })),
        }))
        .await
        .unwrap();
    let serve_err = tokio::time::timeout(BUDGET, result_rx)
        .await
        .unwrap()
        .unwrap()
        .expect_err("invalid Reconfigured must fail HostSession");
    assert_eq!(serve_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(switched_bad.load(Ordering::SeqCst), 0);
    drop(view);

    // 2. Invalid initial first_item Reconfigured must also fail without invoking on_epoch_switch.
    let (item_tx2, item_rx2) = mpsc::channel(2);
    let (result_tx2, result_rx2) = tokio::sync::oneshot::channel();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(ReconfigCallbackHost {
            item_rx: Mutex::new(Some(item_rx2)),
            result_tx: Mutex::new(Some(result_tx2)),
        })),
    )
    .await
    .unwrap();
    let switched_init = Arc::new(AtomicUsize::new(0));
    let cb_init = switched_init.clone();
    item_tx2
        .send(Ok(HostStreamItem::Reconfigured {
            capture: VerifiedCapture::fixture(Codec::Hevc, 1280, 720, None),
            first_frame: Frame {
                sequence: 1,
                capture_us: 10_000,
                random_access: false,
                data: valid_hevc_keyframe(),
            },
            topology: None,
            on_epoch_switch: Some(Box::new(move || {
                cb_init.fetch_add(1, Ordering::SeqCst);
            })),
        }))
        .await
        .unwrap();
    assert!(
        viewer
            .open_desktop_stream_at(host.address(), Codec::Av1)
            .await
            .is_err()
    );
    let init_err = tokio::time::timeout(BUDGET, result_rx2)
        .await
        .unwrap()
        .unwrap()
        .expect_err("invalid initial Reconfigured must fail HostSession");
    assert_eq!(init_err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(switched_init.load(Ordering::SeqCst), 0);

    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

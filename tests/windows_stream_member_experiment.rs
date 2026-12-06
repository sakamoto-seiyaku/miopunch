//! Member transport, three-channel QUIC, and persistent host authorization integration test.
use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use miopunch_native_probe::{
    desktop_stream_experiment::{
        Codec, DesktopStreamHost, Frame, HostSession, KeyframeReason, MediaResetReason,
        ViewerEvent, ViewerMediaEvent,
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
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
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
    host.export_recovery_card(None).await.unwrap();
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
    input.send(key).await.unwrap();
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
        codec: Codec,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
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
    host.export_recovery_card(None).await.unwrap();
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
            frame: Frame { sequence: 1, random_access: true, .. }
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
    input.send(ready_key).await.unwrap();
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
            frame: Frame { sequence: 2, random_access: true, .. }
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
            frame: Frame { sequence: 7, random_access: true, .. }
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

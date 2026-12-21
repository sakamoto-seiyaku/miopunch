use std::{
    net::Ipv4Addr,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{native_client::MemberAcquisition, resources::ResourceConfig, service_policy::now};

use super::{presentation::Presentation, *};

pub(super) fn sample_keyframe(codec: Codec) -> Vec<u8> {
    match codec {
        Codec::Av1 => vec![0x0a, 1, 4, 0x32, 1, 0x10],
        Codec::H264 => vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
        Codec::Hevc => vec![
            0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1, 0x28, 1, 1,
        ],
    }
}

#[test]
fn video_epoch_requires_a_unique_reader_and_a_presented_bootstrap() {
    let header = MediaHeader {
        session_id: 1,
        media_epoch: 3,
        codec: Codec::H264,
        width: 1280,
        height: 720,
    };
    let mut epoch = wire::VideoEpoch::announced(header);
    assert!(
        epoch
            .attach(MediaHeader {
                width: 1920,
                ..header
            })
            .is_err()
    );
    assert!(epoch.attach(header).unwrap());
    assert!(!epoch.attach(header).unwrap());
    let mut frame = Frame {
        sequence: 2,
        capture_us: 0,
        random_access: true,
        data: sample_keyframe(header.codec),
    };
    assert!(!epoch.present(3, 2));
    epoch.accept(&frame).unwrap();
    assert!(!epoch.allows_input(3));
    assert!(!epoch.present(3, 1));
    assert!(epoch.present(3, 2));
    assert!(epoch.allows_input(3));
    assert!(!epoch.retire(2));
    frame.sequence = 4;
    assert!(epoch.accept(&frame).is_err());
    assert!(epoch.retire(3));
    assert!(!epoch.retire(3));
    assert!(!epoch.attach(header).unwrap());
    assert!(!epoch.present(3, 2));
    assert!(!epoch.allows_input(3));

    let mut next = wire::VideoEpoch::announced(MediaHeader {
        media_epoch: 4,
        ..header
    });
    assert!(
        next.attach(MediaHeader {
            media_epoch: 4,
            ..header
        })
        .unwrap()
    );
    frame.random_access = false;
    assert!(next.accept(&frame).is_err());
    assert!(!next.allows_input(4));
}

#[tokio::test]
async fn control_mailbox_visibility_preserves_pending_cursor_shape_and_clear() {
    use cursor_sync::{CursorShape, CursorShapeKind};

    let mailbox = VideoControlMailbox::new();
    let shape = CursorShape {
        kind: CursorShapeKind::Color,
        width: 1,
        height: 1,
        pitch: 4,
        hotspot_x: 0,
        hotspot_y: 0,
        data: vec![1, 2, 3, 4],
    };
    mailbox.push_control(wire::cursor(CursorUpdate::new(true, Some(shape.clone()))));
    mailbox.push_control(wire::cursor(CursorUpdate::new(false, None)));
    assert_eq!(
        mailbox.recv().await.unwrap().unwrap(),
        wire::cursor(CursorUpdate::new(false, Some(shape)))
    );

    mailbox.push_control(wire::cursor(CursorUpdate {
        visible: false,
        shape: None,
        clear_shape: true,
    }));
    mailbox.push_control(wire::cursor(CursorUpdate::new(true, None)));
    assert_eq!(
        mailbox.recv().await.unwrap().unwrap(),
        wire::cursor(CursorUpdate {
            visible: true,
            shape: None,
            clear_shape: true
        })
    );
}

fn local_test_config() -> ResourceConfig {
    serde_json::from_value(serde_json::json!({
        "defaults": {"revision": 2, "resources": []}, "replacement": [],
        "disabled": [], "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
        "lan_discovery": "Disabled", "port_mapping": "Disabled",
        "tcp_listen": "127.0.0.1:0"
    }))
    .unwrap()
}

#[test]
fn desktop_stream_retries_wrapped_member_transport_drops_but_not_rejections() {
    use iroh::endpoint::ConnectionError;

    let open_loss: ClientError = io::Error::other(ConnectionError::TimedOut).into();
    let tag_write_loss: ClientError =
        io::Error::other(WriteError::ConnectionLost(ConnectionError::TimedOut)).into();
    assert!(retry_open(&open_loss));
    assert!(retry_open(&tag_write_loss));
    assert!(interrupted(&io::Error::other(ReadError::ConnectionLost(
        ConnectionError::TimedOut,
    ))));
    assert!(retry_open(
        &io::Error::from(io::ErrorKind::WouldBlock).into()
    ));
    for code in [
        STOP_DENIED,
        STOP_BUSY,
        STOP_HARDWARE,
        STOP_INVALID_MEDIA,
        STOP_HOST_ERROR,
        STOP_NO_DISPLAY,
    ] {
        let rejection = remote_stream_error(ReadError::Reset(code.into()).into());
        assert!(!interrupted(&rejection), "{rejection}");
        assert!(!retry_open(&rejection.into()));
    }
}

#[test]
fn desktop_stream_no_display_is_a_distinct_diagnostic_not_a_timeout() {
    let missing = io::Error::new(io::ErrorKind::NotFound, "no display");
    assert_eq!(stream_issue_from_io(&missing), StreamIssue::NoDisplay);
    assert_eq!(
        issue_to_io(StreamIssue::NoDisplay, "x".into()).kind(),
        io::ErrorKind::NotFound
    );
    let remote = remote_stream_error(ReadError::Reset(STOP_NO_DISPLAY.into()).into());
    assert_eq!(
        stream_issue_from_error(&remote.into()),
        StreamIssue::NoDisplay
    );
    assert_ne!(StreamIssue::NoDisplay, StreamIssue::Interrupted);
}

#[test]
fn desktop_stream_motion_fence_rejects_unready_wrong_session_and_stale_sequences() {
    let peer = *p2panda_core::SigningKey::generate()
        .verifying_key()
        .as_bytes();
    let other_peer = *p2panda_core::SigningKey::generate()
        .verifying_key()
        .as_bytes();
    let fence = MotionFence::new(peer, 42);
    let stamp = InputStamp::new(42, 1, 1);
    let point = InputPacket {
        stamp,
        seq: 1,
        barrier: 0,
        event: ViewerEvent::Pointer { x: 100, y: 200 },
    };
    assert!(!fence.on_datagram(peer, point.clone()));
    assert_eq!(fence.mark_presented(1, 10), None);
    fence.mark_sent(1, 10);
    assert_eq!(fence.mark_presented(2, 10), None);
    assert_eq!(fence.mark_presented(1, 11), None);
    assert_eq!(fence.mark_presented(1, 10), Some(stamp));
    assert!(!fence.on_datagram(other_peer, point.clone()));
    assert!(!fence.on_datagram(
        peer,
        InputPacket {
            stamp: InputStamp::new(43, 1, 1),
            ..point.clone()
        }
    ));
    assert!(fence.on_datagram(peer, point.clone()));
    let received = fence.motion.lock().unwrap().pop_front().unwrap();
    assert_eq!(received, point);
    assert!(
        fence
            .accept(&received, InputCapabilities::WINDOWS, false)
            .unwrap()
    );
    assert!(!fence.on_datagram(peer, point.clone()));
    let queued = InputPacket {
        seq: 2,
        ..point.clone()
    };
    assert!(fence.on_datagram(peer, queued.clone()));
    assert!(fence.on_datagram(
        peer,
        InputPacket {
            seq: 3,
            ..queued.clone()
        }
    ));
    assert!(!fence.on_datagram(peer, queued.clone()));
    assert_eq!(fence.motion.lock().unwrap().len(), 1);
    let stale = fence.motion.lock().unwrap().front().unwrap().clone();
    assert_eq!(stale.seq, 3);
    assert!(fence.begin_reset(2));
    assert!(fence.motion.lock().unwrap().is_empty());
    assert!(fence.grant().is_none());
    assert_eq!(fence.mark_presented(1, 10), None);
    fence.mark_sent(2, 12);
    let next = InputStamp::new(42, 2, 2);
    assert_eq!(fence.mark_presented(2, 12), Some(next));
    assert!(!fence.begin_reset(2));
    assert!(!fence.begin_reset(1));
    assert_eq!(fence.grant(), Some(next));
    assert!(
        !fence
            .accept(&stale, InputCapabilities::WINDOWS, false)
            .unwrap()
    );
    assert!(!fence.on_datagram(peer, queued));
    assert!(fence.on_datagram(
        peer,
        InputPacket {
            stamp: next,
            ..point
        }
    ));
    assert_eq!(fence.revoke(), Some(next));
    assert!(!fence.begin_reset(3));
    assert_eq!(fence.mark_presented(2, 12), None);
    fence.mark_sent(3, 13);
    assert_eq!(fence.mark_presented(3, 13), Some(InputStamp::new(42, 3, 3)));
    assert!(fence.begin_reset(4));
}

#[derive(Debug, Eq, PartialEq)]
enum Observed {
    Started(Codec),
    Input(ViewerEvent),
    Released,
}

struct TestHost {
    events: mpsc::UnboundedSender<Observed>,
    next_sequence: AtomicU64,
    interrupt: Arc<tokio::sync::Notify>,
}

struct Release(mpsc::UnboundedSender<Observed>);
impl Drop for Release {
    fn drop(&mut self) {
        let _ = self.0.send(Observed::Released);
    }
}

impl DesktopStreamHost for TestHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let codec = session.initial_settings().codec;
        Box::pin(async move {
            let _release = Release(self.events.clone());
            self.events.send(Observed::Started(codec)).unwrap();
            let (send, source) = mpsc::channel(2);
            let sequence = self.next_sequence.fetch_add(10, Ordering::Relaxed) + 10;
            send.send(Ok(Frame {
                sequence,
                capture_us: 0,
                random_access: true,
                data: sample_keyframe(codec),
            }))
            .await
            .unwrap();
            tokio::select! {
                result = session.serve_capture(
                    VerifiedCapture::fixture(codec, 2560, 1440, None),
                    source,
                    None,
                    |event| {
                        self.events.send(Observed::Input(event)).map_err(io::Error::other)
                    },
                ) => result,
                _ = self.interrupt.notified() => Err(io::ErrorKind::TimedOut.into()),
            }
        })
    }
}

async fn admit(host: &NativeClient, directory: &Path, config: ResourceConfig) -> NativeClient {
    let invite = host.issue_precode(now() + 300, Some(1)).await.unwrap();
    let client = NativeClient::join_with_resources(directory, &invite, Ipv4Addr::LOCALHOST, config)
        .await
        .unwrap();
    client.request_admission(&invite).await.unwrap();
    host.sync_services(client.address()).await.unwrap();
    client.sync_services(host.address()).await.unwrap();
    client
}

async fn observation(events: &mut mpsc::UnboundedReceiver<Observed>) -> Observed {
    tokio::time::timeout(Duration::from_secs(8), events.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn refused(viewer: &NativeClient, host: &NativeClient, issue: StreamIssue) {
    let Err(error) = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
    else {
        panic!("desktop stream unexpectedly opened")
    };
    assert_eq!(stream_issue_from_error(&error), issue, "{error}");
}

#[tokio::test]
async fn desktop_stream_product_rules_and_fresh_epochs_on_admitted_member_nodes() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config.clone()).await;
    let other = admit(&host, &root.path().join("other"), config).await;

    assert_eq!(host.desktop_stream_status(), DesktopStreamStatus::default());
    refused(&viewer, &host, StreamIssue::Denied).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let other_key = VerifyingKey::from_bytes(other.address().id.as_bytes()).unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    let interrupt = Arc::new(tokio::sync::Notify::new());
    let source = Arc::new(TestHost {
        events: observed,
        next_sequence: AtomicU64::new(0),
        interrupt: interrupt.clone(),
    });

    // Adding a member while master toggle is OFF persists the allowlist but keeps host closed.
    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    assert!(!host.desktop_stream_status().enabled);
    assert!(!host.desktop_stream_status().host_ready);
    assert_eq!(
        host.desktop_stream_status().allowed,
        BTreeSet::from([viewer_key])
    );
    refused(&viewer, &host, StreamIssue::Denied).await;
    assert!(events.try_recv().is_err());

    // Enabling master toggle activates host for allowlisted members only.
    host.set_desktop_stream_host_enabled(true, Some(source.clone()))
        .await
        .unwrap();
    assert!(host.desktop_stream_status().enabled);
    assert!(host.desktop_stream_status().host_ready);
    refused(&other, &host, StreamIssue::Denied).await;
    assert!(
        events.try_recv().is_err(),
        "unauthorized viewer reached the host"
    );

    let target = host.address().id;
    let session_id = viewer
        .ping_member(target)
        .await
        .session_id
        .expect("live member session");
    let mut slot = Presentation::default();
    let mut previous = None;
    for (codec, simulate_outage, sample_id) in [
        (Codec::Av1, false, 10),
        (Codec::Hevc, true, 20),
        (Codec::Hevc, false, 30),
        (Codec::H264, false, 40),
    ] {
        slot.restart();
        let epoch = slot.generation;
        assert_eq!(slot.image(epoch).as_deref().copied(), previous);
        assert!(!slot.accepts_input(epoch));
        assert!(!slot.queue(epoch - 1, 99));
        let mut view = viewer.open_desktop_stream(target, codec).await.unwrap();
        assert_eq!(observation(&mut events).await, Observed::Started(codec));
        assert_eq!(host.desktop_stream_status().viewer, Some(viewer_key));
        if sample_id == 10 {
            host.set_desktop_stream_member_allowed(other_key, true)
                .await
                .unwrap();
            refused(&other, &host, StreamIssue::Busy).await;
            assert_eq!(
                host.desktop_stream_status().allowed,
                BTreeSet::from([viewer_key, other_key])
            );
        }
        let media_epoch = view.media_epoch();
        let (video, controls) = view.parts();
        let key = ViewerEvent::Key {
            usage: 4,
            down: true,
        };
        let early = ViewerEvent::Key {
            usage: 5,
            down: true,
        };
        // Early input before Presented is silently dropped, never replayed.
        controls.send(early).await.unwrap();
        controls
            .send(ViewerEvent::Pointer { x: 123, y: 456 })
            .await
            .unwrap();
        let frame = video.next().await.unwrap();
        assert_eq!(frame.sequence, sample_id);
        assert!(frame.random_access);
        assert!(slot.queue(epoch, frame.sequence));
        assert!(
            !slot.queue(epoch, 99),
            "cannot replace the initial keyframe before paint"
        );
        assert!(!slot.accepts_input(epoch));
        let picture = slot.image(epoch).unwrap();
        assert_eq!(*picture, sample_id);
        assert!(slot.painted(epoch, picture));
        previous = Some(sample_id);
        assert!(slot.accepts_input(epoch));
        assert!(!slot.accepts_input(epoch - 1));
        controls
            .send(ViewerEvent::Presented {
                media_epoch,
                sequence: frame.sequence,
            })
            .await
            .unwrap();
        controls.send(key.clone()).await.unwrap();
        assert_eq!(
            observation(&mut events).await,
            Observed::Input(key.clone()),
            "early input must not be replayed"
        );
        // Pointer motion via b"DS" datagram (or fallback) arrives after Presented.
        controls
            .send(ViewerEvent::Pointer { x: 32000, y: 16000 })
            .await
            .unwrap();
        assert_eq!(
            observation(&mut events).await,
            Observed::Input(ViewerEvent::Pointer { x: 32000, y: 16000 }),
        );
        // Both wheel axes must follow a reliable copy of the pending point.
        if sample_id == 10 {
            for wheel in [
                ViewerEvent::wheel_units(0, 120),
                ViewerEvent::wheel_units(-120, 0),
            ] {
                let target = ViewerEvent::Pointer { x: 65000, y: 1200 };
                controls.send(target.clone()).await.unwrap();
                let pending = controls.last_pointer.is_some();
                controls.send(wheel.clone()).await.unwrap();
                let mut positions = 0;
                loop {
                    let event = observation(&mut events).await;
                    if event == Observed::Input(wheel.clone()) {
                        break;
                    }
                    assert_eq!(event, Observed::Input(target.clone()));
                    positions += 1;
                }
                assert!(positions >= 1);
                assert!(controls.last_pointer.is_none());
                if pending {
                    assert_eq!(controls.barrier, controls.seq);
                }
            }
        }
        controls.send_pointer_fallback(1111, 2222).await.unwrap();
        assert_eq!(
            observation(&mut events).await,
            Observed::Input(ViewerEvent::Pointer { x: 1111, y: 2222 }),
        );

        if simulate_outage {
            interrupt.notify_one();
            assert!(video.next().await.is_err(), "interrupted epoch must retire");
            assert_eq!(
                observation(&mut events).await,
                Observed::Input(ViewerEvent::ReleaseInput)
            );
            assert_eq!(observation(&mut events).await, Observed::Released);
            slot.restart();
            assert_eq!(slot.image(slot.generation).as_deref().copied(), previous);
            assert!(!slot.accepts_input(slot.generation));
            tokio::time::sleep(Duration::from_millis(200)).await;
        } else if sample_id == 40 {
            host.set_desktop_stream_member_allowed(viewer_key, false)
                .await
                .unwrap();
            assert_eq!(
                observation(&mut events).await,
                Observed::Input(ViewerEvent::ReleaseInput)
            );
            assert_eq!(observation(&mut events).await, Observed::Released);
            assert_eq!(
                stream_issue_from_io(&video.next().await.unwrap_err()),
                StreamIssue::Denied
            );
            refused(&viewer, &host, StreamIssue::Denied).await;
            assert_eq!(
                host.desktop_stream_status().allowed,
                BTreeSet::from([other_key])
            );
        } else {
            let mut held = super::viewer_input::HeldControls::default();
            held.record(key);
            controls.release_and_finish(&held).await.unwrap();
            assert_eq!(
                observation(&mut events).await,
                Observed::Input(ViewerEvent::Key {
                    usage: 4,
                    down: false,
                })
            );
            assert_eq!(
                observation(&mut events).await,
                Observed::Input(ViewerEvent::ReleaseInput)
            );
            assert_eq!(observation(&mut events).await, Observed::Released);
            let stopped = video.next().await.unwrap_err();
            assert_eq!(stopped.kind(), io::ErrorKind::TimedOut, "{stopped}");
            assert!(stopped.to_string().contains("fresh keyframe"), "{stopped}");
            assert_eq!(host.desktop_stream_status().last_issue, None);
        }
    }

    let ping = viewer.ping_member(target).await;
    assert!(ping.failure.is_none(), "{ping:?}");
    assert_eq!(ping.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(ping.acquisition, Some(MemberAcquisition::Reused));
    other.close().await.unwrap();
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

#[tokio::test]
async fn desktop_stream_persists_master_toggle_and_allowlist_across_host_restart() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
    let host_dir = root.path().join("host");
    let host = NativeClient::create_with_resources(&host_dir, Ipv4Addr::LOCALHOST, config.clone())
        .await
        .unwrap();
    host.export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    let viewer = admit(&host, &root.path().join("viewer"), config.clone()).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    let source = Arc::new(TestHost {
        events: observed.clone(),
        next_sequence: AtomicU64::new(0),
        interrupt: Arc::new(tokio::sync::Notify::new()),
    });

    // Enable master toggle + allow viewer, verify live session opens.
    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(true, Some(source.clone()))
        .await
        .unwrap();
    let mut live = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
        .unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Started(Codec::Av1)
    );
    let epoch = live.media_epoch();
    let (video, input) = live.parts();
    let first = video.next().await.unwrap();
    assert!(first.random_access);
    input
        .send(ViewerEvent::Presented {
            media_epoch: epoch,
            sequence: first.sequence,
        })
        .await
        .unwrap();
    let held_key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(held_key.clone()).await.unwrap();
    assert_eq!(observation(&mut events).await, Observed::Input(held_key));

    // Turning master toggle OFF immediately disconnects active viewer, releases held input, AND preserves allowlist.
    host.set_desktop_stream_host_enabled(false, None)
        .await
        .unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(ViewerEvent::ReleaseInput)
    );
    assert_eq!(observation(&mut events).await, Observed::Released);
    assert_eq!(
        stream_issue_from_io(&video.next().await.unwrap_err()),
        StreamIssue::Denied
    );
    drop(live);
    let status_off = host.desktop_stream_status();
    {
        let runtime = host.runtime();
        let state = runtime.desktop_stream.state.lock().unwrap();
        let access = state.access.as_ref().unwrap();
        let declaration = access
            .ledger
            .declaration(access.local, Service::DesktopStream)
            .unwrap();
        assert!(declaration.capable && !declaration.enabled);
        assert!(stream_capable(access));
        assert!(state.active.is_none());
    }
    assert!(!status_off.enabled);
    assert!(!status_off.host_ready);
    assert_eq!(status_off.allowed, BTreeSet::from([viewer_key]));
    refused(&viewer, &host, StreamIssue::Denied).await;

    // Restart host while master toggle is OFF: allowlist survives, restore_host keeps it OFF.
    host.close().await.unwrap();
    let host = NativeClient::open(&host_dir, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(!host.desktop_stream_status().enabled);
    assert_eq!(
        host.desktop_stream_status().allowed,
        BTreeSet::from([viewer_key])
    );
    host.restore_desktop_stream_host(source.clone())
        .await
        .unwrap();
    assert!(!host.desktop_stream_status().host_ready);
    host.sync_services(viewer.address()).await.unwrap();
    refused(&viewer, &host, StreamIssue::Denied).await;

    // Turn master toggle back ON (no re-grant needed!), verify persisted across restart.
    host.set_desktop_stream_host_enabled(true, Some(source.clone()))
        .await
        .unwrap();
    host.close().await.unwrap();

    // Simulated restart with master toggle ON: restore_desktop_stream_host restores hosting
    // so the previously allowed viewer connects immediately with zero clicks.
    let host = NativeClient::open(&host_dir, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let restored_before = host.desktop_stream_status();
    assert!(restored_before.enabled);
    assert!(!restored_before.host_ready);
    assert_eq!(restored_before.allowed, BTreeSet::from([viewer_key]));

    host.restore_desktop_stream_host(source.clone())
        .await
        .unwrap();
    assert!(host.desktop_stream_status().host_ready);
    host.sync_services(viewer.address()).await.unwrap();

    let mut reconnected = viewer
        .open_desktop_stream(host.address().id, Codec::Hevc)
        .await
        .unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Started(Codec::Hevc)
    );
    let (video, _input) = reconnected.parts();
    assert!(video.next().await.unwrap().random_access);
    drop(reconnected);
    assert_eq!(observation(&mut events).await, Observed::Released);

    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

type RecoverySignals = (
    Arc<AtomicBool>,
    Arc<std::sync::atomic::AtomicU64>,
    tokio::sync::watch::Receiver<Option<u64>>,
    HostInputAvailability,
);

struct ResettableTestHost {
    events: mpsc::UnboundedSender<Observed>,
    frames_rx: Mutex<Option<mpsc::Receiver<io::Result<Frame>>>>,
    keyframe_out: Mutex<Option<tokio::sync::oneshot::Sender<RecoverySignals>>>,
    backlog_budget: Duration,
}

impl DesktopStreamHost for ResettableTestHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let codec = session.initial_settings().codec;
        let frames = self.frames_rx.lock().unwrap().take().unwrap();
        let keyframe_tx = self.keyframe_out.lock().unwrap().take();
        let budget = self.backlog_budget;
        Box::pin(async move {
            let _release = Release(self.events.clone());
            self.events.send(Observed::Started(codec)).unwrap();
            session.set_backlog_budget(budget);
            if let Some(tx) = keyframe_tx {
                let _ = tx.send((
                    session.keyframe_request(),
                    session.media_backlog_resets(),
                    session.recovery_epochs(),
                    session.input_availability(),
                ));
            }
            session
                .serve_capture(
                    VerifiedCapture::fixture(codec, 1920, 1080, Some("custom-hardware")),
                    frames,
                    None,
                    |event| {
                        self.events
                            .send(Observed::Input(event))
                            .map_err(io::Error::other)
                    },
                )
                .await
        })
    }
}

#[tokio::test]
async fn desktop_stream_resets_media_stream_on_backlog_and_keyframe_request_in_same_session() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();

    let (observed, mut events) = mpsc::unbounded_channel();
    let (frame_tx, frame_rx) = mpsc::channel::<io::Result<Frame>>(8);
    let (kf_tx, kf_rx) = tokio::sync::oneshot::channel();
    let source = Arc::new(ResettableTestHost {
        events: observed,
        frames_rx: Mutex::new(Some(frame_rx)),
        keyframe_out: Mutex::new(Some(kf_tx)),
        backlog_budget: Duration::from_millis(80),
    });

    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(true, Some(source))
        .await
        .unwrap();

    // Prime epoch 1 IDR so handshake completes immediately.
    frame_tx
        .send(Ok(Frame {
            sequence: 1,
            capture_us: 1_000,
            random_access: true,
            data: sample_keyframe(Codec::Av1),
        }))
        .await
        .unwrap();

    let mut view = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
        .unwrap();
    let session_id = view.session_id();
    assert_eq!(view.media_epoch(), 1);
    assert_eq!(
        observation(&mut events).await,
        Observed::Started(Codec::Av1)
    );
    let (keyframe_flag, media_backlog_resets, mut recovery, availability) =
        tokio::time::timeout(Duration::from_secs(5), kf_rx)
            .await
            .unwrap()
            .unwrap();
    let (video, controls) = view.parts();

    // Receive epoch 1 IDR, present it, confirm input works.
    let ev1 = video.next_event().await.unwrap();
    assert!(matches!(
        ev1,
        ViewerMediaEvent::Frame {
            media_epoch: 1,
            frame: Frame {
                sequence: 1,
                random_access: true,
                ..
            }
        }
    ));
    controls
        .send(ViewerEvent::Presented {
            media_epoch: 1,
            sequence: 1,
        })
        .await
        .unwrap();
    let key1 = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    controls.send(key1.clone()).await.unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(key1.clone())
    );

    // Scenario A: Viewer requests a keyframe -> host resets media stream to epoch 2,
    // raises keyframe_flag, drops stale non-IDR frames, and opens a fresh media stream
    // inside the SAME control session!
    controls
        .request_keyframe(1, KeyframeReason::SequenceGap)
        .await
        .unwrap();
    let reset_event = tokio::time::timeout(Duration::from_secs(5), video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            reset_event,
            ViewerMediaEvent::EpochReset {
                media_epoch: 2,
                reason: Some(MediaResetReason::KeyframeRequested),
                ..
            }
        ),
        "unexpected event: {reset_event:?}"
    );
    assert!(
        keyframe_flag.swap(false, Ordering::AcqRel),
        "host must request forced IDR from encoder on media reset"
    );
    // No telemetry poll runs in this host. A reset wakes its own consumer.
    assert!(recovery.has_changed().unwrap());
    assert_eq!(*recovery.borrow_and_update(), Some(2));
    // B1: Host must immediately release held keys/buttons on media epoch reset.
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(ViewerEvent::ReleaseInput),
        "media reset must immediately release held controls on the host"
    );

    // Once the owner has released, neither stale ups nor new presses cross the fence.
    let key1_up = ViewerEvent::Key {
        usage: 4,
        down: false,
    };
    controls.send(key1_up.clone()).await.unwrap();
    assert!(controls.input_stamp().is_none());
    assert!(events.try_recv().is_err());
    controls
        .send(ViewerEvent::Key {
            usage: 9,
            down: true,
        })
        .await
        .unwrap();

    controls
        .request_keyframe(2, KeyframeReason::Explicit)
        .await
        .unwrap();
    assert_eq!(
        controls.requested_epoch,
        Some(1),
        "no speculative PLI while waiting for bytes"
    );

    // Stale non-IDR frame is dropped by host; forced IDR opens epoch 2 media stream.
    frame_tx
        .send(Ok(Frame {
            sequence: 2,
            capture_us: 17_000,
            random_access: false,
            data: vec![0x32, 1, 0x22],
        }))
        .await
        .unwrap();
    frame_tx
        .send(Ok(Frame {
            sequence: 3,
            capture_us: 33_000,
            random_access: true,
            data: sample_keyframe(Codec::Av1),
        }))
        .await
        .unwrap();

    let ev2 = tokio::time::timeout(Duration::from_secs(5), video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            ev2,
            ViewerMediaEvent::Frame {
                media_epoch: 2,
                frame: Frame {
                    sequence: 3,
                    random_access: true,
                    ..
                }
            }
        ),
        "expected epoch 2 IDR, got {ev2:?}"
    );
    assert!(recovery.has_changed().unwrap());
    assert_eq!(*recovery.borrow_and_update(), None);
    controls
        .send(ViewerEvent::Presented {
            media_epoch: 2,
            sequence: 3,
        })
        .await
        .unwrap();
    let key2 = ViewerEvent::Key {
        usage: 6,
        down: true,
    };
    controls.send(key2.clone()).await.unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(key2),
        "fenced epoch-2 early input (usage 9) must not be replayed"
    );

    // Scenario B: Queued frame drop (sequence jump 3 -> 7) simulates send backlog ->
    // host proactively resets media stream to epoch 3 with SendBacklog and recovers on IDR.
    frame_tx
        .send(Ok(Frame {
            sequence: 7,
            capture_us: 100_000,
            random_access: false,
            data: vec![0x32, 1, 0x33],
        }))
        .await
        .unwrap();
    let backlog_reset = tokio::time::timeout(Duration::from_secs(5), video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            backlog_reset,
            ViewerMediaEvent::EpochReset {
                media_epoch: 3,
                reason: Some(MediaResetReason::SendBacklog),
                ..
            }
        ),
        "expected SendBacklog epoch 3 reset, got {backlog_reset:?}"
    );
    assert!(
        keyframe_flag.swap(false, Ordering::AcqRel),
        "host must request forced IDR on backlog reset"
    );
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(ViewerEvent::ReleaseInput),
        "backlog reset must immediately release held controls on the host"
    );
    frame_tx
        .send(Ok(Frame {
            sequence: 8,
            capture_us: 116_000,
            random_access: true,
            data: sample_keyframe(Codec::Av1),
        }))
        .await
        .unwrap();
    let ev3 = tokio::time::timeout(Duration::from_secs(5), video.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            ev3,
            ViewerMediaEvent::Frame {
                media_epoch: 3,
                frame: Frame {
                    sequence: 8,
                    random_access: true,
                    ..
                }
            }
        ),
        "expected epoch 3 IDR, got {ev3:?}"
    );
    // A first frame alone does not reopen input, nor can a late Presented for epoch 2.
    controls
        .send(ViewerEvent::Presented {
            media_epoch: 2,
            sequence: 3,
        })
        .await
        .unwrap();
    controls.send(key1.clone()).await.unwrap();
    controls.send(key1_up.clone()).await.unwrap();
    assert!(controls.input_stamp().is_none());
    assert!(events.try_recv().is_err());
    controls
        .send(ViewerEvent::Presented {
            media_epoch: 3,
            sequence: 8,
        })
        .await
        .unwrap();
    let held_button = ViewerEvent::Button {
        button: MouseButton::Left,
        down: true,
    };
    controls.send(held_button.clone()).await.unwrap();
    assert_eq!(observation(&mut events).await, Observed::Input(held_button));

    // Scenario C: Genuine time-based backlog write-stall (consecutive sequence numbers,
    // NO sequence jump): stall viewer reads while pumping multi-MiB frames until QUIC flow
    // control stalls write_media_frame past backlog_budget (80 ms), resetting to epoch 4.
    let mut seq = 9u64;
    let stall_deadline = Instant::now() + Duration::from_secs(5);
    while !keyframe_flag.load(Ordering::Acquire) {
        assert!(
            Instant::now() < stall_deadline,
            "expected time-based backlog_budget write stall to trigger media reset"
        );
        let mut big = vec![0x32u8; 2 * 1024 * 1024];
        big[0] = 0x32;
        big[1] = 1;
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            frame_tx.send(Ok(Frame {
                sequence: seq,
                capture_us: seq * 16_000,
                random_access: false,
                data: big,
            })),
        )
        .await;
        seq += 1;
    }
    assert!(keyframe_flag.swap(false, Ordering::AcqRel));
    assert!(
        media_backlog_resets.load(Ordering::Acquire) >= 1,
        "time-based network media write timeout must signal media_backlog_resets to rate controller"
    );
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(ViewerEvent::ReleaseInput),
        "time-based backlog reset must release held button on the host"
    );

    // A recovery OBU larger than fresh stream credit must progress across
    // multiple credit updates instead of inheriting the 80 ms delta clock.
    let mut recovery_data = vec![0x0a, 1, 4, 0x32, 0x80, 0x80, 0xc0, 1, 0x10];
    recovery_data.resize(8 + 3 * 1024 * 1024, 0);
    frame_tx
        .send(Ok(Frame {
            sequence: seq,
            capture_us: seq * 16_000,
            random_access: true,
            data: recovery_data,
        }))
        .await
        .unwrap();
    let mut saw_epoch4_reset = false;
    let mut saw_epoch4_idr = false;
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while !saw_epoch4_idr {
        assert!(
            Instant::now() < drain_deadline,
            "timed out waiting for epoch 4 IDR"
        );
        match tokio::time::timeout(Duration::from_secs(2), video.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            ViewerMediaEvent::EpochReset {
                media_epoch: 4,
                reason: Some(MediaResetReason::SendBacklog),
                ..
            } => {
                saw_epoch4_reset = true;
            }
            ViewerMediaEvent::Frame {
                media_epoch: 4,
                frame:
                    Frame {
                        random_access: true,
                        data,
                        ..
                    },
            } => {
                assert_eq!(data.len(), 8 + 3 * 1024 * 1024);
                saw_epoch4_idr = true;
            }
            _ => {}
        }
    }
    assert!(saw_epoch4_reset, "expected EpochReset(4, SendBacklog)");

    assert_eq!(video.current_media_epoch(), 4);
    // Losing only the injection adapter revokes the held key, not video.
    let present = ViewerEvent::Presented {
        media_epoch: 4,
        sequence: seq,
    };
    controls.send(present.clone()).await.unwrap();
    controls.send(key1.clone()).await.unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(key1.clone())
    );
    availability.restrict(InputCapabilities::default());
    availability.restrict(InputCapabilities::WINDOWS);
    assert_eq!(
        observation(&mut events).await,
        Observed::Input(ViewerEvent::ReleaseInput)
    );
    tokio::time::timeout(
        Duration::from_secs(2),
        controls
            .grant
            .wait_for(|(caps, stamp)| *caps == InputCapabilities::default() && stamp.is_none()),
    )
    .await
    .unwrap()
    .unwrap();
    controls.send(ViewerEvent::ReleaseInput).await.unwrap();
    controls.send(present).await.unwrap();
    controls.send(key1.clone()).await.unwrap();
    controls
        .request_keyframe(4, KeyframeReason::Explicit)
        .await
        .unwrap();
    assert!(matches!(
        video.next_event().await.unwrap(),
        ViewerMediaEvent::EpochReset { media_epoch: 5, .. }
    ));
    frame_tx
        .send(Ok(Frame {
            sequence: seq + 1,
            capture_us: (seq + 1) * 16_000,
            random_access: true,
            data: sample_keyframe(Codec::Av1),
        }))
        .await
        .unwrap();
    assert!(matches!(
        video.next_event().await.unwrap(),
        ViewerMediaEvent::Frame { media_epoch: 5, .. }
    ));
    controls
        .send(ViewerEvent::Presented {
            media_epoch: 5,
            sequence: seq + 1,
        })
        .await
        .unwrap();
    controls.send(key1).await.unwrap();
    assert_eq!(controls.capabilities(), InputCapabilities::default());
    assert_eq!(controls.readiness(), InputReadiness::Released);
    assert!(events.try_recv().is_err());
    assert_eq!(
        view.session_id(),
        session_id,
        "control session never tore down"
    );
    assert_eq!(view.media_epoch(), 5);

    drop(frame_tx);
    drop(view);
    assert_eq!(observation(&mut events).await, Observed::Released);
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

struct HeldVideoControls {
    fence: Arc<MotionFence>,
    inputs: mpsc::UnboundedReceiver<ViewerEvent>,
    held: mpsc::Receiver<HostControl>,
    forward: mpsc::Sender<HostControl>,
    connection: MemberConnection,
}

/// Hold outgoing controls before the QUIC writer, leaving the video writer untouched.
struct MediaFirstHost {
    frames: Mutex<Option<mpsc::Receiver<io::Result<HostStreamItem>>>>,
    gate: Mutex<Option<tokio::sync::oneshot::Sender<HeldVideoControls>>>,
}

impl DesktopStreamHost for MediaFirstHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let codec = session.initial_settings().codec;
        let frames = self.frames.lock().unwrap().take().unwrap();
        session.set_input_capabilities(InputCapabilities::WINDOWS);
        let (forward, rx) = mpsc::channel(8);
        let held = std::mem::replace(&mut session.control_out_rx, rx);
        let (input_tx, inputs) = mpsc::unbounded_channel();
        let gate = self.gate.lock().unwrap().take().unwrap();
        assert!(
            gate.send(HeldVideoControls {
                fence: session.motion_fence.clone(),
                inputs,
                held,
                forward,
                connection: session.connection.clone(),
            })
            .is_ok()
        );
        Box::pin(session.serve_capture(
            VerifiedCapture::fixture(codec, 1920, 1080, Some("custom-av1")),
            frames,
            None,
            move |event| input_tx.send(event).map_err(io::Error::other),
        ))
    }
}

#[tokio::test]
async fn both_video_arrival_orders_preserve_idr_and_loss_fences_input_despite_heartbeats() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let (items, frames) = mpsc::channel(2);
    let (gate, gated) = tokio::sync::oneshot::channel();
    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(MediaFirstHost {
            frames: Mutex::new(Some(frames)),
            gate: Mutex::new(Some(gate)),
        })),
    )
    .await
    .unwrap();

    let idr = |sequence, codec| Frame {
        sequence,
        capture_us: sequence * 10_000,
        random_access: true,
        data: sample_keyframe(codec),
    };
    items
        .send(Ok(HostStreamItem::Frame(idr(1, Codec::Av1))))
        .await
        .unwrap();
    let mut view = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
        .unwrap();
    let HeldVideoControls {
        fence,
        mut inputs,
        mut held,
        forward,
        connection,
    } = gated.await.unwrap();
    assert_eq!(view.next().await.unwrap(), idr(1, Codec::Av1));

    let first = idr(10, Codec::Hevc);
    items
        .send(Ok(HostStreamItem::Reconfigured {
            capture: VerifiedCapture::fixture(Codec::Hevc, 1280, 720, Some("custom-hevc")),
            first_frame: first.clone(),
            topology: None,
            on_epoch_switch: None,
        }))
        .await
        .unwrap();
    // The control writer cannot send the reset until we forward it below.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), view.next_event())
            .await
            .is_err()
    );
    assert_eq!(view.media_epoch(), 1);
    let reset = tokio::time::timeout(VIDEO_IDLE, async {
        loop {
            let msg = held.recv().await.unwrap();
            if matches!(msg, HostControl::MediaReset { .. }) {
                break msg;
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        reset,
        HostControl::MediaReset {
            media_epoch: 2,
            reason: MediaResetReason::SettingsChanged,
            ..
        }
    ));
    forward.send(reset).await.unwrap();
    assert_eq!(
        view.next_event().await.unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 2,
            rotation: Rotation::R0,
            reason: Some(MediaResetReason::SettingsChanged),
            codec: Codec::Hevc,
            encoder_name: Some("custom-hevc".into()),
            width: 1280,
            height: 720,
        }
    );

    // A cursor record on the same ordered control stream witnesses delivery
    // of the late reset. Neither it nor the IDR may be preceded by a second reset.
    let cursor = CursorUpdate::new(false, None);
    forward.send(wire::cursor(cursor.clone())).await.unwrap();
    let mut events = [
        view.next_event().await.unwrap(),
        view.next_event().await.unwrap(),
    ];
    if matches!(events[0], ViewerMediaEvent::Cursor(_)) {
        events.swap(0, 1);
    }
    assert_eq!(
        events,
        [
            ViewerMediaEvent::Frame {
                media_epoch: 2,
                frame: first
            },
            ViewerMediaEvent::Cursor(cursor),
        ]
    );

    assert_eq!(view.encoder_name(), Some("custom-hevc"));

    // Control-first uses exactly the same framing as media-first.
    let header = MediaHeader {
        session_id: view.session_id(),
        media_epoch: 3,
        codec: Codec::Hevc,
        width: 1280,
        height: 720,
    };
    forward
        .send(HostControl::MediaReset {
            media_epoch: 3,
            geometry_generation: 3,
            rotation: Rotation::R90,
            reason: MediaResetReason::SettingsChanged,
            codec: Codec::Hevc,
            encoder_name: None,
            width: 1280,
            height: 720,
        })
        .await
        .unwrap();
    assert!(matches!(
        view.next_event().await.unwrap(),
        ViewerMediaEvent::EpochReset {
            media_epoch: 3,
            rotation: Rotation::R90,
            reason: Some(MediaResetReason::SettingsChanged),
            ..
        }
    ));
    let mut bare = open_media_stream_cancellable(
        &connection,
        &header,
        &CancellationToken::new(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    let first = idr(11, Codec::Hevc);
    wire::write_media_frame(&mut bare.writer, &first)
        .await
        .unwrap();
    assert_eq!(
        view.next_event().await.unwrap(),
        ViewerMediaEvent::Frame {
            media_epoch: 3,
            frame: first
        }
    );
    assert_eq!(view.parts().0.rotation(), Rotation::R90);
    // This track was written directly. Register its sent range just as the
    // normal generation writer does, then use the real host grant and sink.
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), inputs.recv())
            .await
            .unwrap(),
        Some(ViewerEvent::ReleaseInput)
    );
    fence.begin_reset(3);
    fence.mark_sent(3, 11);
    let (video, input) = view.parts();
    let (grant, presented) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let control = held.recv().await.unwrap();
                if matches!(control, HostControl::InputGranted { .. }) {
                    break control;
                }
            }
        }),
        input.send(ViewerEvent::Presented {
            media_epoch: 3,
            sequence: 11
        }),
    );
    let grant = grant.unwrap();
    presented.unwrap();
    // The local send budget has expired. A real grant for this presentation
    // must still become visible without a second event or a moving image.
    assert_eq!(input.readiness(), InputReadiness::Submitted);
    forward.send(grant.clone()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        input.grant.wait_for(|(_, stamp)| stamp.is_some()),
    )
    .await
    .unwrap()
    .unwrap();
    let stamp = input.input_stamp().unwrap();
    assert_eq!(input.readiness(), InputReadiness::Granted(stamp));
    assert_eq!(stamp.media_epoch, 3);
    let key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(key.clone()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), inputs.recv())
            .await
            .unwrap(),
        Some(key.clone())
    );
    // An open, motionless desktop is usable; a partial frame followed by
    // FIN must synchronously revoke input on detection, even without reset.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), video.next_event())
            .await
            .is_err()
    );
    assert_eq!(input.input_stamp(), Some(stamp));
    bare.writer.write_raw(&[0, 0, 0]).await.unwrap();
    bare.writer.finish().unwrap();
    let started = Instant::now();
    tokio::select! {
        result = video.next_event() => panic!("unexpected event {result:?}"),
        _ = async {
            while input.input_stamp().is_some() {
                assert!(started.elapsed()<Duration::from_secs(2));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }
    input
        .send(ViewerEvent::Presented {
            media_epoch: 3,
            sequence: 11,
        })
        .await
        .unwrap();
    // The host lease is still live. The ordered release must arrive without
    // polling video again, before lease expiration could mask a lost release.
    assert_eq!(
        tokio::time::timeout(INPUT_LEASE / 2, inputs.recv())
            .await
            .unwrap(),
        Some(ViewerEvent::ReleaseInput)
    );
    forward.send(grant).await.unwrap();
    let mut stale = open_media_stream_cancellable(
        &connection,
        &header,
        &CancellationToken::new(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    let _ = wire::write_media_frame(&mut stale.writer, &idr(12, Codec::Hevc)).await;
    let traffic = async {
        loop {
            forward
                .send(HostControl::AudioState {
                    state: AudioHostState::Unavailable,
                    host_muted: false,
                })
                .await
                .unwrap();
            forward.send(HostControl::KeepAlive).await.unwrap();
            input.send(ViewerEvent::KeepAlive).await.unwrap();
            assert!(input.input_stamp().is_none());
            input.send(key.clone()).await.unwrap();
            assert!(inputs.try_recv().is_err());
            while held.try_recv().is_ok() {}
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::select! {
        result = video.next_event() => assert_eq!(result.unwrap_err().kind(),io::ErrorKind::TimedOut),
        _ = traffic => unreachable!(),
        _ = tokio::time::sleep(VIDEO_IDLE + Duration::from_secs(1)) => panic!("control extended recovery"),
    }
    assert!(started.elapsed() >= VIDEO_IDLE);

    drop(view);
    drop(items);
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

#[tokio::test]
async fn reconfigured_video_validates_before_reset_and_calls_back_only_after_enqueue() {
    let (tx, mut rx) = mpsc::channel(1);
    let control = audio_session::HostControlSender::new(tx.clone());
    let fence = MotionFence::new([0; 32], 42);
    let keyframe_requested = AtomicBool::new(false);
    let header = MediaHeader {
        session_id: 42,
        media_epoch: 2,
        codec: Codec::Av1,
        width: 1920,
        height: 1080,
    };
    // The encoder supplies settings and a frame while we are waiting for an IDR.
    fence.begin_reset(header.media_epoch);
    let deadline = Some(Instant::now() + OPEN_TIMEOUT);
    let initial = VerifiedCapture::fixture(header.codec, header.width, header.height, None);
    let encoder_status = Mutex::new(Some(initial.clone()));
    let mut video = VideoGeneration {
        writer: None,
        header,
        first_frame_deadline: deadline,
        last_sequence: None,
        fence: &fence,
        release: &Notify::new(),
        keyframe_requested: &keyframe_requested,
        recovery_epoch: &watch::channel(None).0,
        encoder_status: &encoder_status,
        backlog: &BacklogSignal::default(),
        control: &control,
        cancel: &CancellationToken::new(),
        done: &CancellationToken::new(),
    };
    let callbacks = Arc::new(AtomicU64::new(0));
    let mut frame = Frame {
        sequence: 10,
        capture_us: 100_000,
        random_access: false,
        data: sample_keyframe(Codec::Hevc),
    };
    fn settings<'a>(frame: &'a Frame, callbacks: &Arc<AtomicU64>) -> VideoTransition<'a> {
        let callbacks = callbacks.clone();
        VideoTransition::UseFirstFrame {
            capture: VerifiedCapture::fixture(Codec::Hevc, 1280, 720, Some("custom-hevc")),
            first_frame: frame,
            on_epoch_switch: Some(Box::new(move || {
                callbacks.fetch_add(1, Ordering::Relaxed);
            })),
        }
    }

    let err = video
        .advance(settings(&frame, &callbacks))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(video.header, header);
    assert_eq!(video.first_frame_deadline, deadline);
    assert_eq!(*encoder_status.lock().unwrap(), Some(initial));
    assert_eq!(callbacks.load(Ordering::Relaxed), 0);
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    frame.random_access = true;
    tx.try_send(HostControl::KeepAlive).unwrap();
    {
        let switch = video.advance(settings(&frame, &callbacks));
        tokio::pin!(switch);
        tokio::select! {
            biased;
            result = &mut switch => panic!("full control queue accepted reset: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(callbacks.load(Ordering::Relaxed), 0);
        assert_eq!(rx.try_recv().unwrap(), HostControl::KeepAlive);
        assert!(switch.await.unwrap());
    }
    assert_eq!(callbacks.load(Ordering::Relaxed), 1);
    assert_eq!(
        rx.try_recv().unwrap(),
        HostControl::MediaReset {
            geometry_generation: 3,
            rotation: Rotation::R0,
            media_epoch: 3,
            reason: MediaResetReason::SettingsChanged,
            codec: Codec::Hevc,
            encoder_name: Some("custom-hevc".into()),
            width: 1280,
            height: 720,
        }
    );
    assert_eq!(video.first_frame_deadline, None);
    assert!(!keyframe_requested.load(Ordering::Acquire));
    assert!(fence.mark_presented(3, 10).is_none());

    rx.close();
    assert!(!video.advance(settings(&frame, &callbacks)).await.unwrap());
    assert_eq!(callbacks.load(Ordering::Relaxed), 1);
}

struct NamedEncoderHost {
    implementation: Arc<Mutex<Option<&'static str>>>,
    released: mpsc::UnboundedSender<()>,
}

struct NotifyDrop(mpsc::UnboundedSender<()>);
impl Drop for NotifyDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

impl DesktopStreamHost for NamedEncoderHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let implementation = *self.implementation.lock().unwrap();
        let released = self.released.clone();
        Box::pin(async move {
            let _drop = NotifyDrop(released);
            let settings = session.select_profile(|p| {
                implementation != Some("h264-only") || p.codec == Codec::H264
            })?;
            let codec = settings.codec;
            let (width, height) =
                wire::encode_dimensions_for_cap(3072, 1920, settings.resolution_cap)?;
            let (send, source) = mpsc::channel(1);
            send.send(Ok(Frame {
                sequence: 1,
                capture_us: 0,
                random_access: true,
                data: sample_keyframe(codec),
            }))
            .await
            .unwrap();
            session
                .serve_capture(
                    VerifiedCapture::fixture(codec, width, height, implementation),
                    source,
                    None,
                    |_| Ok(()),
                )
                .await
        })
    }
}

#[tokio::test]
async fn desktop_stream_negotiates_the_codec_without_requiring_an_encoder_label() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let implementation = Arc::new(Mutex::new(None));
    let (released_tx, mut released_rx) = mpsc::unbounded_channel();
    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(NamedEncoderHost {
            implementation: implementation.clone(),
            released: released_tx,
        })),
    )
    .await
    .unwrap();

    for (codec, name) in [
        (Codec::H264, Some("mediacodec-h264")),
        (Codec::Hevc, Some("custom-hevc")),
        (Codec::Av1, None),
    ] {
        *implementation.lock().unwrap() = name;
        let mut live = viewer
            .open_desktop_stream(host.address().id, codec)
            .await
            .unwrap();
        assert_eq!(live.encoder_name(), name);
        assert_eq!(live.frame_size(), (3072, 1920));
        let status = host.desktop_stream_status();
        assert_eq!(status.encoder, Some(codec));
        assert_eq!(status.encoder_name(), name);
        let (video, _input) = live.parts();
        let frame = video.next().await.unwrap();
        assert!(frame.random_access);
        drop(live);
        tokio::time::timeout(Duration::from_secs(8), released_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }

    *implementation.lock().unwrap() = Some("h264-only");
    let settings = StreamSettings {
        resolution_cap: EncodeResolutionCap::P1080,
        target_fps: TargetFps::Fps60,
        ..StreamSettings::with_codec(Codec::Hevc)
    };
    let mut caps = ViewerCapabilities::desktop(Codec::Hevc);
    caps.strict_codec = false;
    caps.profiles = vec![
        settings.into(),
        VideoProfile {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::P720,
            target_fps: TargetFps::Fps60,
        },
    ];
    let mut live = viewer
        .open_desktop_stream_with_capabilities_at(host.address(), settings, caps)
        .await
        .unwrap();
    let ready = live.ready();
    assert_eq!(ready.codec, Codec::H264);
    assert_eq!(ready.resolution_cap, EncodeResolutionCap::P720);
    assert_eq!(ready.target_fps, TargetFps::Fps60);
    assert!(ready.height <= 720);
    assert!(live.parts().0.next().await.unwrap().random_access);
    drop(live);
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

#[tokio::test]
async fn desktop_stream_provider_close_returns_at_once_without_a_session() {
    let provider = Provider::default();
    assert_eq!(provider.suspension(), StreamSuspension::Running);
    provider.set_suspended(true).await.unwrap();
    provider.set_suspended(true).await.unwrap();
    assert_eq!(provider.suspension(), StreamSuspension::Suspended);
    provider.set_suspended(false).await.unwrap();
    assert_eq!(provider.suspension(), StreamSuspension::Running);
    tokio::time::timeout(Duration::from_secs(1), provider.close())
        .await
        .expect("closing an idle provider must not wait");
}

struct ControlDecoupledTestHost {
    frames_rx: Mutex<Option<mpsc::Receiver<io::Result<HostStreamItem>>>>,
    controls_rx: Mutex<Option<mpsc::Receiver<HostControlItem>>>,
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    released: mpsc::UnboundedSender<()>,
}

impl DesktopStreamHost for ControlDecoupledTestHost {
    fn serve(
        &self,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let codec = session.initial_settings().codec;
        let frames = self.frames_rx.lock().unwrap().take().unwrap();
        let controls = self.controls_rx.lock().unwrap().take().unwrap();
        let started = self.started.lock().unwrap().take();
        let released = self.released.clone();
        Box::pin(async move {
            let _drop = NotifyDrop(released);
            if let Some(tx) = started {
                let _ = tx.send(());
            }
            session
                .serve_capture(
                    VerifiedCapture::fixture(codec, 1920, 1080, None),
                    frames,
                    Some(controls),
                    |_| Ok(()),
                )
                .await
        })
    }
}

#[tokio::test]
async fn desktop_stream_revocation_before_initial_frame_never_emits_frame_zero() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();

    let (frame_tx, frame_rx) = mpsc::channel::<io::Result<HostStreamItem>>(4);
    let (_ctrl_tx, ctrl_rx) = mpsc::channel::<HostControlItem>(16);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (released_tx, mut released_rx) = mpsc::unbounded_channel();

    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(ControlDecoupledTestHost {
            frames_rx: Mutex::new(Some(frame_rx)),
            controls_rx: Mutex::new(Some(ctrl_rx)),
            started: Mutex::new(Some(started_tx)),
            released: released_tx,
        })),
    )
    .await
    .unwrap();

    // Start opening the stream; host will wait for initial frame #0 before Ready.
    let host_id = host.address().id;
    let open_task =
        tokio::spawn(async move { viewer.open_desktop_stream(host_id, Codec::Av1).await });

    // Wait until HostSession::serve has started, then revoke access BEFORE frame #0 arrives.
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    host.set_desktop_stream_member_allowed(viewer_key, false)
        .await
        .unwrap();

    // Try sending frame #0 right as revocation races with initial open/write.
    let _ = frame_tx.try_send(Ok(HostStreamItem::Frame(Frame {
        sequence: 0,
        capture_us: 0,
        random_access: true,
        data: sample_keyframe(Codec::Av1),
    })));

    // Host must release promptly and viewer must never receive a live frame #0.
    tokio::time::timeout(Duration::from_secs(5), released_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let open_res = tokio::time::timeout(Duration::from_secs(5), open_task)
        .await
        .unwrap()
        .unwrap();
    if let Ok(mut view) = open_res {
        let (video, _controls) = view.parts();
        let next = tokio::time::timeout(Duration::from_secs(2), video.next_event())
            .await
            .unwrap();
        assert!(
            next.is_err(),
            "revoked session must never deliver initial frame #0, got {next:?}"
        );
    }

    host.close().await.unwrap();
}

#[tokio::test]
async fn desktop_stream_controls_channel_delivers_cursor_and_displays_independently() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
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
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();

    let (frame_tx, frame_rx) = mpsc::channel::<io::Result<HostStreamItem>>(4);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<HostControlItem>(16);
    let (released_tx, mut released_rx) = mpsc::unbounded_channel();

    host.set_desktop_stream_member_allowed(viewer_key, true)
        .await
        .unwrap();
    host.set_desktop_stream_host_enabled(
        true,
        Some(Arc::new(ControlDecoupledTestHost {
            frames_rx: Mutex::new(Some(frame_rx)),
            controls_rx: Mutex::new(Some(ctrl_rx)),
            started: Mutex::new(None),
            released: released_tx,
        })),
    )
    .await
    .unwrap();

    frame_tx
        .send(Ok(HostStreamItem::Frame(Frame {
            sequence: 0,
            capture_us: 1_000,
            random_access: true,
            data: sample_keyframe(Codec::Av1),
        })))
        .await
        .unwrap();

    let mut view = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
        .unwrap();
    let (video, _controls) = view.parts();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), video.next_event())
            .await
            .unwrap()
            .unwrap(),
        ViewerMediaEvent::Frame {
            frame: Frame { sequence: 0, .. },
            ..
        }
    ));

    // Send Cursor and Displays through the dedicated control channel without
    // touching the video queue at all.
    ctrl_tx
        .send(HostControlItem::Cursor(
            super::cursor_sync::CursorUpdate::new(false, None),
        ))
        .await
        .unwrap();
    ctrl_tx
        .send(HostControlItem::Displays(DisplayTopology {
            displays: vec![DisplayDescriptor {
                id: 1,
                name: "Primary".into(),
                device_name: r"\\.\DISPLAY1".into(),
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 0,
                refresh_hz: 120,
                primary: true,
            }],
            active_display_id: Some(1),
            mode_notice: None,
        }))
        .await
        .unwrap();

    let mut saw_cursor = false;
    let mut saw_displays = false;
    for _ in 0..4 {
        if saw_cursor && saw_displays {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(5), video.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            ViewerMediaEvent::Cursor(update) => {
                assert!(!update.visible);
                saw_cursor = true;
            }
            ViewerMediaEvent::DisplaysUpdated {
                active_display_id, ..
            } => {
                assert_eq!(active_display_id, Some(1));
                saw_displays = true;
            }
            _ => {}
        }
    }
    assert!(saw_cursor, "expected Cursor from decoupled control channel");
    assert!(
        saw_displays,
        "expected DisplaysUpdated from decoupled control channel"
    );

    drop(frame_tx);
    drop(ctrl_tx);
    drop(view);
    tokio::time::timeout(Duration::from_secs(5), released_rx.recv())
        .await
        .unwrap()
        .unwrap();
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

#[test]
fn snapshot_pressure_is_not_a_capability_loss() {
    assert!(!lost_datagram_capability(io::ErrorKind::WouldBlock));
    assert!(lost_datagram_capability(io::ErrorKind::Unsupported));
    assert!(lost_datagram_capability(io::ErrorKind::BrokenPipe));
}

#[test]
fn admission_does_not_rewind_delta_age_or_expire_a_progressing_bootstrap() {
    let start = Instant::now();
    let mut flight = VideoFlight::new(start);
    let budget = DEFAULT_BACKLOG_BUDGET;
    flight.bootstrap = Some((3_145_728, start + VIDEO_IDLE));
    for i in 1..=3 {
        let now = start + Duration::from_millis(800 * i);
        flight.observe(now, i * 1_000_000);
        assert!(flight.deadline(budget, Some(start)).unwrap() > now);
    }
    let drained = start + Duration::from_millis(2600);
    flight.observe(drained, 3_145_728);
    assert!(flight.deltas.record(3_200_000, drained));
    assert!(flight.deltas.record(3_300_000, drained + budget / 2));
    flight.observe(drained + budget, 3_199_999);
    assert_eq!(flight.deadline(budget, None), Some(drained + budget));
    flight.observe(drained + budget, 3_200_000);
    assert_eq!(
        flight.deadline(budget, None),
        Some(drained + budget + budget / 2)
    );
}

#[test]
fn presentation_retry_is_bounded_and_never_treats_submission_as_a_grant() {
    let now = std::time::Instant::now();
    let due = now + Duration::from_millis(500);
    let mut retry = PresentationRetry::default();
    let first = retry.presented(1, 9, now);
    assert_eq!(retry.retry(1, InputReadiness::Submitted, now), None);
    assert_eq!(retry.retry(1, InputReadiness::Submitted, due), Some(first));
    assert_eq!(retry.retry(1, InputReadiness::Submitted, due), None);
    retry.presented(1, 9, now);
    retry.release();
    assert_eq!(retry.retry(1, InputReadiness::Submitted, due), None);
    retry.presented(1, 9, now);
    assert_eq!(
        retry.retry(1, InputReadiness::Granted(InputStamp::new(8, 1, 2)), due),
        None
    );
    retry.presented(1, 9, now);
    assert_eq!(retry.retry(2, InputReadiness::Submitted, due), None);
}

#[test]
fn viewer_chain_recovers_only_from_a_current_decodable_keyframe() {
    use VideoAdmission::*;
    let mut chain = ViewerGop::new(1);
    let codec = Codec::H264;
    let key = Frame {
        sequence: 1,
        capture_us: 0,
        random_access: true,
        data: sample_keyframe(codec),
    };
    let delta = Frame {
        random_access: false,
        ..key.clone()
    };
    let invalid = Frame {
        data: vec![],
        ..key.clone()
    };
    assert_eq!(chain.admit(1, codec, &key, false), Replace);
    assert_eq!(chain.admit(1, codec, &delta, false), Append);
    assert!(chain.reset(2));
    assert!(!chain.reset(1));
    assert_eq!(chain.admit(1, codec, &key, false), Ignore);
    assert_eq!(chain.admit(2, codec, &delta, false), Ignore);
    assert_eq!(chain.admit(2, codec, &key, true), Replace);
    assert_eq!(chain.admit(2, codec, &delta, true), Recover);
    assert_eq!(chain.admit(2, codec, &delta, false), Ignore);
    assert_eq!(chain.admit(2, codec, &invalid, false), Recover);
    assert_eq!(chain.admit(2, codec, &key, false), Replace);
}

#[tokio::test]
async fn disconnected_viewer_releases_slot_for_immediate_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let config = local_test_config();
    let host_dir = root.path().join("host");
    let host = NativeClient::create_with_resources(&host_dir, Ipv4Addr::LOCALHOST, config.clone())
        .await
        .unwrap();
    host.export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    let viewer = admit(&host, &root.path().join("viewer"), config.clone()).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let (observed, mut events) = mpsc::unbounded_channel();
    let source = Arc::new(TestHost {
        events: observed,
        next_sequence: AtomicU64::new(0),
        interrupt: Arc::new(tokio::sync::Notify::new()),
    });
    host.set_desktop_stream_host_enabled(true, Some(source.clone()))
        .await
        .unwrap();
    // With `members: true` auto-enabled, formal member `viewer` is already permitted without per-peer allowlist.
    let first = viewer
        .open_desktop_stream(host.address().id, Codec::Av1)
        .await
        .unwrap();
    assert_eq!(
        observation(&mut events).await,
        Observed::Started(Codec::Av1)
    );
    // Drop first viewer cleanly and immediately reopen; host must hand off or release without STOP_BUSY.
    drop(first);
    let second = viewer
        .open_desktop_stream(host.address().id, Codec::Hevc)
        .await
        .unwrap();
    assert_eq!(second.codec(), Codec::Hevc);
    drop(second);
    // Subtractively denying `viewer` immediately revokes access despite `members: true`.
    host.set_desktop_stream_member_allowed(viewer_key, false)
        .await
        .unwrap();
    let denied = viewer
        .open_desktop_stream(host.address().id, Codec::H264)
        .await;
    assert!(denied.is_err());
}

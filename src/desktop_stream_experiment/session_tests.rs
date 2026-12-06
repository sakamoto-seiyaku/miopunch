use std::{
    net::Ipv4Addr,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{native_client::MemberAcquisition, resources::ResourceConfig, service_policy::now};

use super::{presentation::Presentation, *};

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
    assert!(retry_open(&io::Error::from(io::ErrorKind::WouldBlock).into()));
    for code in [STOP_DENIED, STOP_BUSY, STOP_HARDWARE, STOP_INVALID_MEDIA, STOP_HOST_ERROR] {
        let rejection = remote_stream_error(ReadError::Reset(code.into()).into());
        assert!(!interrupted(&rejection), "{rejection}");
        assert!(!retry_open(&rejection.into()));
    }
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
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let _release = Release(self.events.clone());
            self.events.send(Observed::Started(codec)).unwrap();
            let (send, source) = mpsc::channel(1);
            let sequence = self.next_sequence.fetch_add(10, Ordering::Relaxed) + 10;
            let data = match codec {
                Codec::Av1 => vec![0x0a, 1, 4, 0x32, 1, 0x10],
                Codec::H264 => vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
                Codec::Hevc => vec![
                    0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1, 0x28,
                    1, 1,
                ],
            };
            send.send(Frame {
                sequence,
                capture_us: 0,
                random_access: true,
                data,
            })
            .await
            .unwrap();
            tokio::select! {
                result = session.serve_hardware_frames(codec.hardware_encoder_name(), (2560, 1440), source, |event| {
                    self.events.send(Observed::Input(event)).map_err(io::Error::other)
                }) => result,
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
    assert_eq!(StreamIssue::from_error(&error), issue, "{error}");
}

#[tokio::test]
async fn desktop_stream_product_rules_and_fresh_epochs_on_admitted_member_nodes() {
    let root = tempfile::tempdir().unwrap();
    let config: ResourceConfig = serde_json::from_value(serde_json::json!({
        "defaults": {"revision": 2, "resources": []}, "replacement": [],
        "disabled": [], "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
        "lan_discovery": "Disabled", "port_mapping": "Disabled"
    }))
    .unwrap();
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    host.export_recovery_card(None).await.unwrap();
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
    host.set_desktop_stream_access(viewer_key, Some(source.clone()))
        .await
        .unwrap();
    let Err(legacy_error) = viewer
        .open_experimental_desktop_stream(host.address(), Codec::Av1)
        .await
    else {
        panic!("legacy viewer bypassed the product handshake")
    };
    assert_eq!(
        StreamIssue::from_error(&legacy_error),
        StreamIssue::InvalidMedia
    );
    assert!(
        events.try_recv().is_err(),
        "legacy request reached the product capture host"
    );
    refused(&other, &host, StreamIssue::Denied).await;
    assert!(
        events.try_recv().is_err(),
        "unauthorized input never reached the host"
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
            host.set_desktop_stream_access(other_key, Some(source.clone()))
                .await
                .unwrap();
            refused(&other, &host, StreamIssue::Busy).await;
            assert_eq!(
                host.desktop_stream_status().allowed,
                BTreeSet::from([viewer_key, other_key])
            );
        }
        let (video, controls) = view.parts();
        let key = ViewerEvent::Key {
            usage: 4,
            down: true,
        };
        let early = ViewerEvent::Key {
            usage: 5,
            down: true,
        };
        controls.send(early).await.unwrap();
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
                sequence: frame.sequence,
            })
            .await
            .unwrap();
        controls.send(key).await.unwrap();
        assert_eq!(
            observation(&mut events).await,
            Observed::Input(key),
            "early input must not be replayed"
        );

        if simulate_outage {
            interrupt.notify_one();
            assert!(video.next().await.is_err(), "interrupted epoch must retire");
            assert_eq!(observation(&mut events).await, Observed::Released);
            // Model ~3 seconds without a usable video stream. No old events or
            // frames can cross into the new stream; the member QUIC stays up.
            slot.restart();
            assert_eq!(slot.image(slot.generation).as_deref().copied(), previous);
            assert!(!slot.accepts_input(slot.generation));
            tokio::time::sleep(Duration::from_secs(3)).await;
        } else if sample_id == 40 {
            host.set_desktop_stream_access(viewer_key, None)
                .await
                .unwrap();
            assert_eq!(observation(&mut events).await, Observed::Released);
            assert_eq!(
                StreamIssue::from_io(&video.next().await.unwrap_err()),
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
            assert_eq!(observation(&mut events).await, Observed::Released);
            let stopped = video.next().await.unwrap_err();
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

struct NamedEncoderHost {
    implementation: Arc<Mutex<&'static str>>,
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
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let implementation = *self.implementation.lock().unwrap();
        let released = self.released.clone();
        Box::pin(async move {
            let _drop = NotifyDrop(released);
            let (send, source) = mpsc::channel(1);
            let data = match codec {
                Codec::Av1 => vec![0x0a, 1, 4, 0x32, 1, 0x10],
                Codec::H264 => vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
                Codec::Hevc => vec![
                    0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1, 0x28,
                    1, 1,
                ],
            };
            send.send(Frame {
                sequence: 1,
                capture_us: 0,
                random_access: true,
                data,
            })
            .await
            .unwrap();
            session
                .serve_hardware_frames(implementation, (3072, 1920), source, |_| Ok(()))
                .await
        })
    }
}

#[tokio::test]
async fn desktop_stream_accepts_amf_nvenc_qsv_and_rejects_software_encoders() {
    let root = tempfile::tempdir().unwrap();
    let config: ResourceConfig = serde_json::from_value(serde_json::json!({
        "defaults": {"revision": 2, "resources": []}, "replacement": [],
        "disabled": [], "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
        "lan_discovery": "Disabled", "port_mapping": "Disabled"
    }))
    .unwrap();
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    host.export_recovery_card(None).await.unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    let viewer = admit(&host, &root.path().join("viewer"), config).await;
    let viewer_key = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
    let implementation = Arc::new(Mutex::new("h264_nvenc"));
    let (released_tx, mut released_rx) = mpsc::unbounded_channel();
    host.set_desktop_stream_access(
        viewer_key,
        Some(Arc::new(NamedEncoderHost {
            implementation: implementation.clone(),
            released: released_tx,
        })),
    )
    .await
    .unwrap();

    for (codec, name, expected_backend) in [
        (Codec::H264, "h264_nvenc", EncoderBackend::Nvenc),
        (Codec::Hevc, "hevc_qsv", EncoderBackend::Qsv),
        (Codec::Av1, "av1_amf", EncoderBackend::Amf),
    ] {
        *implementation.lock().unwrap() = name;
        let mut live = viewer
            .open_desktop_stream(host.address().id, codec)
            .await
            .unwrap();
        assert_eq!(live.encoder_backend(), Some(expected_backend));
        assert_eq!(live.frame_size(), (3072, 1920));
        let status = host.desktop_stream_status();
        assert_eq!(status.encoder, Some(codec));
        assert_eq!(status.encoder_backend, Some(expected_backend));
        assert_eq!(status.encoder_name(), Some(name));
        let (video, _input) = live.parts();
        let frame = video.next().await.unwrap();
        assert!(frame.random_access);
        drop(live);
        tokio::time::timeout(Duration::from_secs(8), released_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }

    // Software encoder must never advertise readiness.
    *implementation.lock().unwrap() = "libx264";
    assert!(
        viewer
            .open_desktop_stream(host.address().id, Codec::H264)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(8), released_rx.recv())
        .await
        .unwrap()
        .unwrap();

    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

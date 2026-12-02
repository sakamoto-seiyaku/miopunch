//! Member transport and authorization only; not a media or Windows acceptance test.
use std::{future::Future, io, net::Ipv4Addr, pin::Pin, sync::Arc, time::Duration};

use miopunch_native_probe::{
    desktop_stream_experiment::{Codec, DesktopStreamHost, Frame, HostSession, ViewerEvent},
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    resources::ResourceConfig,
    service_policy::{Service, ServiceRule, now},
};
use p2panda_core::VerifyingKey;
use tokio::sync::mpsc;

const BUDGET: Duration = Duration::from_secs(8);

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
                .send(Frame {
                    sequence: 3,
                    capture_us: 32000,
                    random_access: true,
                    data: vec![1, 2, 3],
                })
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
        .open_experimental_desktop_stream(host.address(), Codec::Av1)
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

    assert_open_refused(&viewer, &host, io::ErrorKind::PermissionDenied).await;
    let provider = VerifyingKey::from_bytes(host.address().id.as_bytes()).unwrap();
    let peer = VerifyingKey::from_bytes(viewer.address().id.as_bytes()).unwrap();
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
    host.set_experimental_desktop_stream_host(Some(Arc::new(BoundaryHost(observed))))
        .await
        .unwrap();
    assert_open_refused(&viewer, &host, io::ErrorKind::PermissionDenied).await;
    assert!(
        events.try_recv().is_err(),
        "unauthorized viewer reached the host"
    );
    rule.allowed.insert(peer);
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
        .open_experimental_desktop_stream(host.address(), Codec::Av1)
        .await
        .unwrap();
    let (video, input) = view.parts();
    let frame = tokio::time::timeout(BUDGET, video.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.data, [1, 2, 3]);
    input
        .send(ViewerEvent::Presented {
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
    assert_open_refused(&viewer, &host, io::ErrorKind::WouldBlock).await;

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
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

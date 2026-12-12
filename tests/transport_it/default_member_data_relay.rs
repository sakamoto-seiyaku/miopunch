#![cfg(feature = "nat-lab-test-hooks")]

use iroh::{EndpointAddr, EndpointId, TransportAddr, endpoint::MemberConnection};
use miopunch_native_probe::{
    desktop_stream::{
        Codec, ConnectionTelemetry, DesktopStreamHost, Frame, HostSession, MaxBitrate,
        StreamSettings, TargetFps, effective_ceiling_kbps,
    },
    device_operation::{DeviceAction, DeviceOperation},
    manual_admission::AdmissionStage,
    native_client::{MemberPathKind, NativeClient},
    resources::{LanDiscovery, Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy,
};
use p2panda_core::VerifyingKey;
use std::{
    future::Future,
    io,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn config(relay: Option<&iroh::RelayUrl>) -> ResourceConfig {
    let resources = relay
        .into_iter()
        .map(|url| Resource {
            url: url.to_string(),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "owned native member data relay fixture".into(),
        })
        .collect();
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources,
    });
    config.lan_discovery = LanDiscovery::Disabled;
    config.udp_direct_disabled = true;
    config.tcp_listen = Some((LOCAL, 0).into());
    config.maintenance.contact_timeout_ms = 5000;
    config.maintenance.exploration_interval_ms = 60_000;
    config
}

struct Members {
    _directory: tempfile::TempDir,
    a: NativeClient,
    b: NativeClient,
    c: NativeClient,
    id_a: EndpointId,
    id_b: EndpointId,
    id_c: EndpointId,
}

impl Members {
    async fn close(self) {
        self.a.close().await.unwrap();
        self.b.close().await.unwrap();
        self.c.close().await.unwrap();
    }
}

async fn join(directory: &Path, c: &NativeClient, config: ResourceConfig) -> NativeClient {
    let invite = c
        .issue_precode(service_policy::now() + 180, Some(1))
        .await
        .unwrap();
    let client = NativeClient::join_with_resources(directory, &invite, LOCAL, config)
        .await
        .unwrap();
    assert_eq!(
        client.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );
    client
}

async fn peers(a: &NativeClient, id_b: EndpointId) {
    timeout(Duration::from_secs(12), async {
        while !a
            .member_links()
            .await
            .peers
            .iter()
            .any(|link| link.peer == id_b)
        {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("ordinary membership sync");
}

async fn prepare(relay: Option<&iroh::RelayUrl>) -> Members {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = config(relay);
    let c = NativeClient::create_with_resources(root.join("c"), LOCAL, config.clone())
        .await
        .unwrap();
    c.export_recovery_card_to(root.join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    c.acknowledge_recovery_saved().await.unwrap();
    let id_c = c.address().id;
    let hold_a = TcpListener::bind((LOCAL, 0)).unwrap();
    let hold_b = TcpListener::bind((LOCAL, 0)).unwrap();
    let address_a = hold_a.local_addr().unwrap();
    let address_b = hold_b.local_addr().unwrap();
    let mut config_a = config.clone();
    config_a.tcp_listen = Some(address_a);
    config_a.disabled_tcp_addresses.insert(address_b);
    let mut config_b = config;
    config_b.tcp_listen = Some(address_b);
    config_b.disabled_tcp_addresses.insert(address_a);
    drop(hold_a);
    let a = join(&root.join("a"), &c, config_a).await;
    drop(hold_b);
    let b = join(&root.join("b"), &c, config_b).await;
    let id_a = a.address().id;
    let id_b = b.address().id;
    assert_eq!(a.ping(c.address()).await.unwrap()["reply"], "PONG");
    assert_eq!(b.ping(c.address()).await.unwrap()["reply"], "PONG");
    let (a_sync, b_sync) = tokio::join!(a.sync_services(c.address()), b.sync_services(c.address()));
    a_sync.unwrap();
    b_sync.unwrap();
    peers(&a, id_b).await;
    peers(&b, id_a).await;
    if relay.is_some() {
        timeout(Duration::from_secs(6), async {
            while !selected_direct(&a, id_c).await || !selected_direct(&b, id_c).await {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("healthy direct outer legs");
    } else {
        for client in [&a, &b] {
            let outer = client.test_member_connection(id_c).await.unwrap();
            assert!(
                matches!(outer.initial_data_path(), TransportAddr::Custom(address)
                if address.id() == miopunch_native_probe::tcp_transport::DATA_TRANSPORT_ID)
            );
        }
    }
    Members {
        _directory: directory,
        a,
        b,
        c,
        id_a,
        id_b,
        id_c,
    }
}

async fn selected_direct(node: &NativeClient, peer: EndpointId) -> bool {
    node.member_links()
        .await
        .peers
        .iter()
        .find(|link| link.peer == peer)
        .and_then(|link| link.session.as_ref())
        .is_some_and(|session| {
            session
                .paths
                .iter()
                .any(|path| path.selected && path.kind == MemberPathKind::Direct)
        })
}

async fn mid1_path(node: &NativeClient, peer: EndpointId, via: EndpointId, selected: bool) -> bool {
    node.member_links()
        .await
        .peers
        .iter()
        .find(|link| link.peer == peer)
        .and_then(|link| link.session.as_ref())
        .is_some_and(|session| {
            session
                .paths
                .iter()
                .any(|path| path.relay_via == Some(via) && (!selected || path.selected))
        })
}

async fn wait_mid1(node: &NativeClient, peer: EndpointId, via: EndpointId, selected: bool) {
    timeout(Duration::from_secs(6), async {
        while !mid1_path(node, peer, via, selected).await {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("original session has the expected member relay path");
}

async fn cold(members: &Members) -> MemberConnection {
    let Members {
        a,
        b,
        c,
        id_a,
        id_b,
        id_c,
        ..
    } = members;
    for node in [a, b, c] {
        assert!(node.member_links().await.member_data_relay_enabled);
        assert!(!node.address().addrs.iter().any(TransportAddr::is_relay));
    }
    assert!(a.test_member_connection(*id_b).await.is_err());
    assert!(b.test_member_connection(*id_a).await.is_err());
    assert_eq!(
        a.ping(EndpointAddr::new(*id_b)).await.unwrap()["reply"],
        "PONG"
    );
    wait_mid1(a, *id_b, *id_c, true).await;
    wait_mid1(b, *id_a, *id_c, true).await;
    let outgoing = a.test_member_connection(*id_b).await.unwrap();
    let incoming = b.test_member_connection(*id_a).await.unwrap();
    assert_eq!(outgoing.remote_id(), *id_b);
    assert_eq!(incoming.remote_id(), *id_a);
    assert_eq!(
        miopunch_native_probe::native_network::member_fusion_attempt_id(&outgoing).unwrap(),
        miopunch_native_probe::native_network::member_fusion_attempt_id(&incoming).unwrap(),
    );
    outgoing
}

struct TelemetryHost(mpsc::Sender<ConnectionTelemetry>);

impl DesktopStreamHost for TelemetryHost {
    fn serve(
        &self,
        _codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            self.0
                .try_send(session.telemetry())
                .map_err(io::Error::other)?;
            let (frames, source) = mpsc::channel(1);
            frames
                .try_send(Ok(Frame {
                    sequence: 0,
                    capture_us: 0,
                    random_access: true,
                    data: vec![
                        0, 0, 0, 1, 0x67, 0x42, // SPS
                        0, 0, 0, 1, 0x68, 0xce, // PPS
                        0, 0, 0, 1, 0x65, 0x88, // IDR
                    ],
                }))
                .map_err(io::Error::other)?;
            session.serve_frames(source, |_| Ok(())).await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_stream_observes_the_selected_member_relay() {
    let members = prepare(None).await;
    cold(&members).await;
    let host = &members.a;
    let (tx, mut rx) = mpsc::channel(1);
    host.set_desktop_stream_host_enabled(true, Some(Arc::new(TelemetryHost(tx))))
        .await
        .unwrap();
    let peer = VerifyingKey::from_bytes(members.id_b.as_bytes()).unwrap();
    host.set_desktop_stream_member_allowed(peer, true)
        .await
        .unwrap();
    let settings = StreamSettings {
        codec: Codec::H264,
        target_fps: TargetFps::Fps60,
        max_bitrate: MaxBitrate::Auto,
        ..StreamSettings::default()
    };
    let viewer = members
        .b
        .open_desktop_stream_with_settings(members.id_a, settings)
        .await
        .unwrap();

    let links = host.member_links().await;
    let path = links
        .peers
        .iter()
        .find(|peer| peer.peer == members.id_b)
        .and_then(|peer| peer.session.as_ref())
        .and_then(|session| session.paths.iter().find(|path| path.selected))
        .expect("selected path for the active desktop session");
    assert_eq!(path.relay_via, Some(members.id_c));
    assert_eq!(path.kind, MemberPathKind::Relay);

    let mut telemetry = rx.try_recv().unwrap();
    let sample = telemetry.sample();
    assert_eq!(sample.path_id.unwrap().to_string(), path.id);
    assert_eq!(sample.route, Some(path.kind));
    assert_eq!(telemetry.route(), sample.route);
    assert_eq!(host.desktop_stream_status().route, sample.route);
    let (viewer_kind, viewer_rtt) = viewer.route().unwrap();
    assert_eq!(viewer_kind, path.kind);
    assert!(viewer_rtt.is_some() && sample.rtt_ms.is_some());
    assert_eq!(sample.packet_loss_delta, 0);
    assert_eq!(
        effective_ceiling_kbps(settings, 1920, 1080, sample.route),
        20_000
    );

    drop(viewer);
    // A host can retain its telemetry handle while the client shuts down.
    members.close().await;
    drop(telemetry);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_business_uses_only_existing_outer_member_sessions() {
    let members = prepare(None).await;
    let original = cold(&members).await;
    let a_c = members
        .a
        .test_member_connection(members.id_c)
        .await
        .unwrap();
    let b_c = members
        .b
        .test_member_connection(members.id_c)
        .await
        .unwrap();
    members
        .c
        .set_member_data_relay_enabled(false)
        .await
        .unwrap();
    assert!(!members.c.member_links().await.member_data_relay_enabled);
    assert!(
        members
            .a
            .ping(EndpointAddr::new(members.id_b))
            .await
            .is_err()
    );
    timeout(Duration::from_secs(40), original.closed())
        .await
        .expect("sole MID1 path is withdrawn");
    assert!(a_c.close_reason().is_none());
    assert!(b_c.close_reason().is_none());
    let config = miopunch_native_probe::resources::ResourceConfig::load(
        &members._directory.path().join("c/resources.json"),
    )
    .unwrap();
    assert!(config.member_data_relay_disabled);
    members.c.set_member_data_relay_enabled(true).await.unwrap();
    assert_eq!(
        members
            .a
            .ping(EndpointAddr::new(members.id_b))
            .await
            .unwrap()["reply"],
        "PONG"
    );
    wait_mid1(&members.a, members.id_b, members.id_c, true).await;
    let proposal = members
        .c
        .propose_device_operation(
            DeviceAction::RemoveMember,
            members.b.status().await.node.node_id,
        )
        .await
        .unwrap();
    let operation: DeviceOperation = serde_json::from_value(proposal["operation"].clone()).unwrap();
    assert_eq!(
        members
            .c
            .execute_device_operation(operation.id)
            .await
            .unwrap()["effective_locally"],
        true
    );
    timeout(Duration::from_secs(5), b_c.closed())
        .await
        .expect("removed outer member closes");
    assert!(
        members
            .a
            .ping(EndpointAddr::new(members.id_b))
            .await
            .is_err()
    );
    members.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "holds a real session beyond the old five-minute registration lifetime"]
async fn idle_member_relay_has_the_outer_session_lifetime() {
    let members = prepare(None).await;
    let original = cold(&members).await;
    sleep(Duration::from_secs(301)).await;
    assert_eq!(
        members
            .a
            .ping(EndpointAddr::new(members.id_b))
            .await
            .unwrap()["reply"],
        "PONG"
    );
    wait_mid1(&members.a, members.id_b, members.id_c, true).await;
    assert_eq!(
        members
            .a
            .test_member_connection(members.id_b)
            .await
            .unwrap()
            .stable_id(),
        original.stable_id()
    );
    let Members { a, b, c, id_b, .. } = members;
    c.close().await.unwrap();
    assert!(a.ping(EndpointAddr::new(id_b)).await.is_err());
    timeout(Duration::from_secs(40), original.closed())
        .await
        .expect("last carrier ends with C");
    a.close().await.unwrap();
    b.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_member_relay_can_be_withdrawn_without_losing_an_iroh_session() {
    let mut server = iroh_relay::server::ServerConfig::default();
    server.relay = Some(iroh_relay::server::RelayConfig::new((LOCAL, 0)));
    let server = iroh_relay::server::Server::spawn(server).await.unwrap();
    let members = prepare(Some(&server.http_url().unwrap())).await;
    let Members {
        a,
        b,
        c,
        id_b,
        id_c,
        ..
    } = &members;
    c.set_member_data_relay_enabled(false).await.unwrap();
    assert_eq!(
        a.ping(EndpointAddr::new(*id_b)).await.unwrap()["reply"],
        "PONG"
    );
    let original = a.test_member_connection(*id_b).await.unwrap();
    assert!(original.initial_data_path().is_relay());
    let mut stream = original.open_bi().await.unwrap();
    stream.streams().0.write_all(&[0]).await.unwrap();
    c.set_member_data_relay_enabled(true).await.unwrap();
    a.set_member_data_relay_enabled(false).await.unwrap();
    a.set_member_data_relay_enabled(true).await.unwrap();
    wait_mid1(a, *id_b, *id_c, false).await;
    a.set_member_data_relay_enabled(false).await.unwrap();
    timeout(Duration::from_secs(6), async {
        while original.paths().iter().any(|path| matches!(path.remote_addr(),
            TransportAddr::Custom(address) if address.id() == miopunch_native_probe::member_transport::DATA_TRANSPORT_ID))
        {
            sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("MID1 path withdrawn from the original");
    let (send, recv) = stream.streams();
    send.write_all(b"PING").await.unwrap();
    send.finish().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), recv.read_to_end(64))
            .await
            .unwrap()
            .unwrap(),
        b"PONG"
    );
    assert_eq!(
        a.test_member_connection(*id_b).await.unwrap().stable_id(),
        original.stable_id()
    );
    assert!(
        b.test_member_connection(members.id_a)
            .await
            .unwrap()
            .close_reason()
            .is_none()
    );
    members.close().await;
    server.shutdown().await.unwrap();
}

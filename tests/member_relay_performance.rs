//! Opt-in measurements at ordinary iroh and admitted shared-session boundaries.
#![cfg(feature = "nat-lab-test-hooks")]
#[path = "support/delayed_relay.rs"]
mod delayed_relay;
use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
use miopunch_native_probe::{
    native_client::NativeClient,
    resources::{LanDiscovery, ResourceConfig, ResourceTable},
    service_policy,
};
use std::{net::Ipv4Addr, time::Duration};
use tokio::time::{Instant, sleep, timeout};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
const SIZE: usize = 16 * 1024 * 1024;
fn payload() -> Vec<u8> {
    (0..SIZE).map(|i| ((i * 31 + 17) % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real performance reference; run with --nocapture --test-threads=1"]
async fn ordinary_iroh_reference() {
    for delay in [0, 50] {
        let mut config = iroh_relay::server::ServerConfig::default();
        config.relay = Some(iroh_relay::server::RelayConfig::new((LOCAL, 0)));
        let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
        let (url, stop) =
            delayed_relay::delay_relay(relay.http_addr().unwrap(), Duration::from_millis(delay))
                .await;
        let endpoint = || {
            Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .relay_mode(RelayMode::custom([url.clone()]))
                .alpns(vec![b"miocube/performance-reference/1".to_vec()])
                .bind()
        };
        let a = endpoint().await.unwrap();
        let b = endpoint().await.unwrap();
        a.online().await;
        b.online().await;
        let outgoing = a.connect(
            EndpointAddr::new(b.id()).with_relay_url(url.clone()),
            b"miocube/performance-reference/1",
        );
        let incoming = async { b.accept().await.unwrap().await.unwrap() };
        let (outgoing, incoming) = tokio::join!(outgoing, incoming);
        let outgoing = outgoing.unwrap();
        for repetition in 0..3 {
            let bytes = payload();
            let expected = bytes.clone();
            let started = Instant::now();
            let receive = async {
                let (_, mut recv) = incoming.accept_bi().await.unwrap();
                let received = recv.read_to_end(SIZE).await.unwrap();
                assert_eq!(received, expected);
            };
            let send = async {
                let (mut send, _) = outgoing.open_bi().await.unwrap();
                send.write_all(&bytes).await.unwrap();
                send.finish().unwrap();
                send.stopped().await.unwrap();
            };
            timeout(Duration::from_secs(120), async {
                tokio::join!(send, receive);
            })
            .await
            .unwrap();
            let elapsed = started.elapsed().as_secs_f64();
            let paths = outgoing.paths();
            let path = paths.iter().find(|p| p.is_selected()).unwrap();
            println!(
                "{}",
                serde_json::json!({"event":"ordinary_iroh_reference","delay_ms_per_tcp_leg":delay,"repetition":repetition,"bytes":SIZE,"seconds":elapsed,"mib_per_second":SIZE as f64/1048576.0/elapsed,"verified":true,"remote":path.remote_addr(),"stats":format!("{:?}",path.stats())})
            );
        }
        a.close().await;
        b.close().await;
        stop.cancel();
        relay.shutdown().await.unwrap();
    }
}

fn native_config() -> ResourceConfig {
    let mut c = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![],
    });
    c.lan_discovery = LanDiscovery::Disabled;
    c.udp_direct_disabled = true;
    c.tcp_listen = Some((LOCAL, 0).into());
    c.maintenance.exploration_interval_ms = 60000;
    c
}
async fn join(c: &NativeClient, path: &std::path::Path, config: ResourceConfig) -> NativeClient {
    let invitation = c
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let node = NativeClient::join_with_resources(path, &invitation, LOCAL, config)
        .await
        .unwrap();
    assert_eq!(
        node.request_admission(&invitation).await.unwrap(),
        miopunch_native_probe::manual_admission::AdmissionStage::Complete
    );
    node
}
async fn native_members() -> (
    tempfile::TempDir,
    NativeClient,
    NativeClient,
    NativeClient,
    EndpointAddr,
    iroh::endpoint::MemberConnection,
    iroh::endpoint::MemberConnection,
) {
    let root = tempfile::tempdir().unwrap();
    let config = native_config();
    let c = NativeClient::create_with_resources(root.path().join("c"), LOCAL, config.clone())
        .await
        .unwrap();
    c.export_recovery_card_to(root.path().join("card"), None)
        .await
        .unwrap();
    c.acknowledge_recovery_saved().await.unwrap();
    let hold_a = std::net::TcpListener::bind((LOCAL, 0)).unwrap();
    let hold_b = std::net::TcpListener::bind((LOCAL, 0)).unwrap();
    let mut ca = config.clone();
    let mut cb = config;
    ca.tcp_listen = Some(hold_a.local_addr().unwrap());
    cb.tcp_listen = Some(hold_b.local_addr().unwrap());
    ca.disabled_tcp_addresses.insert(cb.tcp_listen.unwrap());
    cb.disabled_tcp_addresses.insert(ca.tcp_listen.unwrap());
    drop(hold_a);
    let a = join(&c, &root.path().join("a"), ca).await;
    drop(hold_b);
    let b = join(&c, &root.path().join("b"), cb).await;
    a.ping(c.address()).await.unwrap();
    b.ping(c.address()).await.unwrap();
    a.sync_services(c.address()).await.unwrap();
    b.sync_services(c.address()).await.unwrap();
    sleep(Duration::from_secs(1)).await;
    let target = EndpointAddr::new(b.address().id);
    a.ping(target.clone()).await.unwrap();
    let outgoing = a.test_member_connection(target.id).await.unwrap();
    let incoming = b.test_member_connection(a.address().id).await.unwrap();
    assert!(
        matches!(outgoing.initial_data_path(),iroh::TransportAddr::Custom(p) if p.id()==0x6d696f646174)
    );
    (root, a, b, c, target, outgoing, incoming)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real encrypted small-datagram MID1 load; measurements are not pass thresholds"]
async fn member_relay_small_datagram_baseline() {
    let (_root, a, b, c, _target, outgoing, incoming) = native_members().await;
    let started = Instant::now();
    let before = incoming.stats();
    let send = async {
        let data = bytes::Bytes::from(vec![0x53; 64]);
        let mut count = 0u64;
        while started.elapsed() < Duration::from_secs(10) {
            outgoing.connection().send_datagram(data.clone()).unwrap();
            count += 1;
            tokio::task::yield_now().await;
        }
        count
    };
    let receive = async {
        let mut count = 0u64;
        while started.elapsed() < Duration::from_secs(10) {
            if let Ok(Ok(data)) = timeout(
                Duration::from_millis(100),
                incoming.connection().read_datagram(),
            )
            .await
            {
                assert_eq!(&data[..], &[0x53; 64]);
                count += 1;
            }
        }
        count
    };
    let (submitted, received) = tokio::join!(send, receive);
    let after = incoming.stats();
    println!(
        "{}",
        serde_json::json!({"event":"mid1_small_datagrams","payload_bytes":64,
        "seconds":started.elapsed().as_secs_f64(),"submitted_messages":submitted,"received_messages":received,
        "received_quic_datagrams":after.udp_rx.datagrams-before.udp_rx.datagrams,
        "received_quic_bytes":after.udp_rx.bytes-before.udp_rx.bytes,
        "path":format!("{:?}",outgoing.initial_data_path())})
    );
    a.close().await.unwrap();
    b.close().await.unwrap();
    c.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "normal file and protected control under sustained MID1 load"]
async fn member_relay_file_control_baseline() {
    let (root, a, b, c, target, outgoing, _incoming) = native_members().await;
    // Exercise the existing protected path-repair control on the same original
    // while the normal file receiver keeps recording progress.
    b.enable_files(root.path().join("inbox")).await.unwrap();
    b.sync_services(c.address()).await.unwrap();
    a.sync_services(c.address()).await.unwrap();
    let expected = payload();
    let source = root.path().join("control-load.bin");
    std::fs::write(&source, &expected).unwrap();
    let file_started = Instant::now();
    let task = a.send_file(target.clone(), source).await.unwrap();
    let mut samples = Vec::new();
    {
        let (ready, begin) = tokio::sync::oneshot::channel();
        let mut ready = Some(ready);
        let repair = async {
            let bytes_at_start = begin
                .await
                .expect("file must progress before control starts");
            let began = Instant::now();
            let start_ms = file_started.elapsed().as_millis();
            let (ping, control) = tokio::join!(
                a.ping(target.clone()),
                outgoing.repair_path_until(
                    n0_future::time::Instant::now() + Duration::from_secs(5),
                    tokio_util::sync::CancellationToken::new(),
                ),
            );
            serde_json::json!({"start_ms":start_ms,"finish_ms":file_started.elapsed().as_millis(),
            "elapsed_ms":began.elapsed().as_millis(),"bytes_at_start":bytes_at_start,
            "ping":ping.map_err(|e|e.to_string()), "control":format!("{control:?}")})
        };
        tokio::pin!(repair);
        let mut control = None;
        let final_status = timeout(Duration::from_secs(180), async {
            loop {
                if let Some(status) = b.file_tasks().into_iter().find(|t| t.id == task) {
                    if status.state
                        == miopunch_native_probe::file_transfer::FileState::AwaitingApproval
                    {
                        b.approve_file(&task).unwrap();
                    }
                    samples.push((file_started.elapsed().as_millis(), status.bytes));
                    if status.bytes >= 512 * 1024 && status.bytes < status.size {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(status.bytes);
                        }
                    }
                    assert!(status.error.is_none(), "{status:?}");
                    if status.state == miopunch_native_probe::file_transfer::FileState::Complete {
                        break status;
                    }
                }
                tokio::select! {
                    result = &mut repair, if control.is_none() => control=Some(result),
                    _ = sleep(Duration::from_millis(50)) => {},
                }
            }
        })
        .await
        .unwrap();
        let file_completed_ms = file_started.elapsed().as_millis();
        assert!(
            ready.is_none(),
            "workload completed without exercising loaded control"
        );
        if control.is_none() {
            control = Some(repair.await);
        }
        let control = control.unwrap();
        assert!(control["start_ms"].as_u64().unwrap() < file_completed_ms as u64);
        assert_eq!(
            std::fs::read(final_status.local_path.unwrap()).unwrap(),
            expected
        );
        println!(
            "{}",
            serde_json::json!({"event":"mid1_file_control","bytes":final_status.bytes,
        "file_completed_ms":file_completed_ms,"file_verified":true,"thresholds_evaluated":false,"control":control,"samples":samples})
        );
    }
    a.close().await.unwrap();
    b.close().await.unwrap();
    c.close().await.unwrap();
}

/// Host only the existing Rust delay fixture for the browser diagnostic. The
/// ordinary relay processes and all product artifacts remain unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "external diagnostic helper; requires MIO_PERF_RELAY_TARGETS"]
async fn serve_rust_delayed_relays() {
    let targets: Vec<std::net::SocketAddr> = serde_json::from_str(
        &std::env::var("MIO_PERF_RELAY_TARGETS").expect("owned relay targets required"),
    )
    .unwrap();
    let delay = std::env::var("MIO_PERF_DELAY_MS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let mut urls = Vec::new();
    let mut stops = Vec::new();
    for target in targets {
        let (url, stop) = delayed_relay::delay_relay(target, Duration::from_millis(delay)).await;
        urls.push(url);
        stops.push(stop);
    }
    println!(
        "RUST_DELAY_RELAYS {}",
        serde_json::to_string(&urls).unwrap()
    );
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    let lifetime_ms = std::env::var("MIO_PERF_RELAY_LIFETIME_MS")
        .map(|value| value.parse::<u64>().expect("finite relay lifetime in milliseconds"))
        .unwrap_or(180_000);
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = sleep(Duration::from_millis(lifetime_ms)) => {},
    }
    for stop in stops {
        stop.cancel();
    }
}

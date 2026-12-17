//! Public node lifecycle, real admission and durable LogSync; no mocked peers.
#[path = "../rtc_it/network_maintenance_fixture.rs"]
mod maintenance_fixture;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/member_fusion_arbitration.rs"]
mod member_fusion_arbitration;
#[cfg(all(target_os = "linux", feature = "nat-lab-test-hooks"))]
#[path = "../support/member_path_lab.rs"]
mod member_path_lab;
#[cfg(target_os = "linux")]
#[path = "../support/tcp_binding_observer.rs"]
mod tcp_binding_observer;

use crate::common::{local_custom_resource_config, spawn_local_relay_config};
use iroh::endpoint::{Connection, RestrictedEndpoint};
#[cfg(target_os = "linux")]
use maintenance_fixture::ObserveReplica;
use maintenance_fixture::{join, native_connections, wait_neighbors};
use miocube_native::{
    native_network::NativeNetwork,
    network_recovery::RECOVERY_REPLICA_ALPN,
    resources::{Resource, ResourceUse},
};
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tcp_binding_observer_preserves_rejections_after_an_abandoned_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (observer, server, mut sources) =
        tcp_binding_observer::tcp_binding_observer_with_sources(None, 2).await;
    let mut abandoned = tokio::net::TcpStream::connect(observer).await.unwrap();
    abandoned.shutdown().await.unwrap();
    drop(abandoned);

    let mut request = [0; 20];
    request[..8].copy_from_slice(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
    for rejected in [true, true, false] {
        let mut stream = tokio::net::TcpStream::connect(observer).await.unwrap();
        let source = stream.local_addr().unwrap();
        stream.write_all(&request).await.unwrap();
        let mut header = [0; 20];
        let response = tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut header))
            .await
            .expect("observer must process the request");
        if rejected {
            assert_eq!(
                response.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        } else {
            response.expect("the third complete request must receive a response");
            assert_eq!(&header[..8], &[1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42]);
        }
        let observed = tokio::time::timeout(Duration::from_secs(2), sources.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed, source);
    }
    assert!(!server.is_finished());
    server.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn observed_tcp_moves_the_application_members_original_stream_after_fresh_ack() {
    observed_tcp_on_application_members(TcpRound::Commit).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn observed_ipv6_tcp_moves_the_application_members_original_stream_after_fresh_ack() {
    observed_tcp_on_application_members_family(TcpRound::Commit, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelling_application_tcp_traversal_retires_the_candidate_and_preserves_the_relay() {
    observed_tcp_on_application_members(TcpRound::Cancel).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn original_application_members_retry_a_failed_tcp_observation_after_network_change() {
    observed_tcp_on_application_members(TcpRound::RetryAfterNetworkChange).await;
}

#[cfg(target_os = "linux")]
fn add_ipv6_source(address: &str) {
    assert!(
        std::process::Command::new("ip")
            .args(["-6", "addr", "add", address, "dev", "lo", "nodad"])
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires a disposable network namespace to remove the TCP observation source"]
async fn losing_the_tcp_source_releases_a_round_waiting_for_peer_ready() {
    add_ipv6_source("2001:db8:205::7/128");
    observed_tcp_on_application_members_family(TcpRound::LoseSourceBeforeReady, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn active_original_application_members_retry_tcp_after_same_generation_cooldown() {
    observed_tcp_on_application_members(TcpRound::RetryAfterCooldown).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn active_original_application_members_requalify_tcp_after_path_retirement() {
    observed_tcp_on_application_members(TcpRound::Requalify).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn application_standby_tcp_retry_is_independent_of_sync() {
    for interval in [1_000, 30_000] {
        observed_tcp_on_application_members(TcpRound::StandbyRetry(interval)).await;
    }
}

#[tokio::test]
async fn same_identity_candidate_cannot_replace_a_responsive_member_session() {
    use iroh::{Endpoint, endpoint::presets};

    let directory = tempfile::tempdir().unwrap();
    let mut left = NativeNetwork::create(directory.path().join("left"))
        .await
        .unwrap();
    let right = join(&mut left, &directory.path().join("right")).await;
    for node in [&left, &right] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        node.save_resource_configuration(&config).unwrap();
    }
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
    };
    let deadline = Duration::from_secs(5);
    let a = left
        .bind_member_fusion_endpoint_with(builder(), deadline)
        .await
        .unwrap();
    let b = right
        .bind_member_fusion_endpoint_with(builder(), deadline)
        .await
        .unwrap();
    let (a_session, b_session) = tokio::join!(a.connect(b.addr()), b.accept());
    let a_session = a_session.unwrap();
    let b_session = b_session.unwrap().unwrap();
    let mut outbound = a_session.open_bi().await.unwrap();
    outbound.streams().0.write_all(b"before").await.unwrap();
    let mut inbound = b_session.accept_bi().await.unwrap();
    let mut before = [0; 6];
    inbound.streams().1.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before");

    // Both authenticated chooser roles see an admissible fresh endpoint with
    // the original identity but no established session of its own.
    for (node, survivor, incumbent) in [(&left, &b, &b_session), (&right, &a, &a_session)] {
        let duplicate = node
            .bind_member_fusion_endpoint_with(builder(), deadline)
            .await
            .unwrap();
        let error = duplicate.connect(survivor.addr()).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
        assert_eq!(
            survivor
                .selected_connection(duplicate.id())
                .unwrap()
                .stable_id(),
            incumbent.stable_id()
        );
        assert!(incumbent.close_reason().is_none());
        duplicate.close().await;
    }

    inbound.streams().0.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    outbound.streams().1.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn live_member_repairs_over_its_original_control_and_keeps_the_stream() {
    use iroh::endpoint::{BeforeConnectOutcome, EndpointHooks};
    use iroh::{EndpointAddr, TransportAddr};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    #[derive(Clone, Debug, Default)]
    struct Dials(Arc<AtomicUsize>);
    impl EndpointHooks for Dials {
        async fn before_connect(&self, _: &EndpointAddr, _: &[u8]) -> BeforeConnectOutcome {
            self.0.fetch_add(1, Relaxed);
            BeforeConnectOutcome::Accept
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut provider = NativeNetwork::create(directory.path().join("provider"))
        .await
        .unwrap();
    let consumer = join(&mut provider, &directory.path().join("consumer")).await;
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let url = relay.http_url().unwrap();
    for node in [&provider, &consumer] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![Resource {
            url: url.to_string(),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "owned original control path".into(),
        }]);
        config.tcp_direct_disabled = true;
        config.udp_direct_disabled = true;
        config.member_data_relay_disabled = true;
        node.save_resource_configuration(&config).unwrap();
    }
    let dials = [Dials::default(), Dials::default()];
    let provider = provider
        .maintain_application_network(Ipv4Addr::LOCALHOST, |builder| {
            builder.hooks(dials[0].clone())
        })
        .await
        .unwrap();
    let consumer = consumer
        .maintain_application_network(Ipv4Addr::LOCALHOST, |builder| {
            builder.hooks(dials[1].clone())
        })
        .await
        .unwrap();
    let (out, incoming) = tokio::join!(
        consumer.connect_member(
            EndpointAddr::new(provider.endpoint().id()).with_relay_url(url.clone())
        ),
        provider.accept_member()
    );
    let originals = [out.unwrap(), incoming.unwrap().unwrap()];
    let ids = originals.each_ref().map(|original| original.stable_id());
    let (a, b) = tokio::join!(originals[0].open_bi(), originals[1].accept_bi());
    let (mut a, mut b) = (a.unwrap(), b.unwrap());
    a.streams().0.write_all(b"before").await.unwrap();
    b.streams().1.read_exact(&mut [0; 6]).await.unwrap();
    let before = dials.each_ref().map(|dial| dial.0.load(Relaxed));
    let stream = originals[0].test_open_repair_exchange().await.unwrap();
    let mut binding = [0; 32];
    originals[0]
        .export_keying_material(
            &mut binding,
            b"miocube-existing-connection-path-recovery/1",
            &[],
        )
        .unwrap();
    let request = serde_json::json!({"binding":binding, "offer":EndpointAddr::new(consumer.endpoint().id()),
        "require_confirmation":true,"batched":true,"budget_ms":120});
    let format = iroh::endpoint::ControlMessageFormat::LengthPrefixed16 { maximum: 4096 };
    let started = tokio::time::Instant::now();
    stream
        .send_message(format, &serde_json::to_vec(&request).unwrap())
        .await
        .unwrap();
    let response: serde_json::Value =
        serde_json::from_slice(&stream.recv_message(format).await.unwrap()).unwrap();
    assert_eq!(response["batched"], true);
    tokio::time::timeout(Duration::from_millis(600),async {
        while stream.recv_message(format).await.is_ok() {}
    }).await.expect("the responder must release the original repair after the advertised 120ms while the requester keeps its stream");
    assert!(started.elapsed() < Duration::from_millis(600));
    assert!(
        originals
            .iter()
            .all(|original| original.close_reason().is_none())
    );
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let failure = originals[0]
        .repair_path_until(
            tokio::time::Instant::now() + Duration::from_secs(2),
            cancelled,
        )
        .await
        .unwrap_err();
    assert_eq!(failure.kind(), std::io::ErrorKind::Interrupted);
    let (path, _) = originals[0]
        .repair_path_until(
            tokio::time::Instant::now() + Duration::from_secs(2),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(matches!(path, TransportAddr::Relay(_)));
    assert_eq!(
        dials.each_ref().map(|dial| dial.0.load(Relaxed)),
        before,
        "available original control must avoid another connection"
    );
    a.streams().0.write_all(b"after").await.unwrap();
    let mut bytes = [0; 5];
    b.streams().1.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"after");
    b.streams().0.write_all(b"there").await.unwrap();
    a.streams().1.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"there");
    assert_eq!(
        originals.each_ref().map(|original| original.stable_id()),
        ids
    );
    originals[0].test_close(0, b"original lifetime completed");
    tokio::time::timeout(Duration::from_secs(1), originals[1].closed())
        .await
        .unwrap();
    let terminal = originals[0]
        .repair_path_until(
            tokio::time::Instant::now() + Duration::from_secs(2),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(terminal.kind(), std::io::ErrorKind::NotConnected);
    assert!(a.streams().0.write_all(b"old").await.is_err());
    let (out, incoming) = tokio::join!(
        consumer.connect_member(EndpointAddr::new(provider.endpoint().id()).with_relay_url(url)),
        provider.accept_member()
    );
    let replacements = [out.unwrap(), incoming.unwrap().unwrap()];
    for (replacement, old) in replacements.iter().zip(&ids) {
        assert_ne!(replacement.stable_id(), *old);
    }
    let (a, b) = tokio::join!(replacements[0].open_bi(), replacements[1].accept_bi());
    let (mut a, mut b) = (a.unwrap(), b.unwrap());
    a.streams().0.write_all(b"new").await.unwrap();
    let mut bytes = [0; 3];
    b.streams().1.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"new");
    b.streams().0.write_all(b"yes").await.unwrap();
    a.streams().1.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"yes");
    eprintln!(
        "MIO204_TERMINAL_RECONTACT old={ids:?} new={:?}",
        replacements
            .each_ref()
            .map(|replacement| replacement.stable_id())
    );
    tokio::join!(consumer.close(), provider.close());
    relay.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default)]
struct Dials(Arc<std::sync::atomic::AtomicUsize>);
#[cfg(target_os = "linux")]
impl iroh::endpoint::EndpointHooks for Dials {
    async fn before_connect(
        &self,
        _: &iroh::EndpointAddr,
        alpn: &[u8],
    ) -> iroh::endpoint::BeforeConnectOutcome {
        use miocube_native::{
            connection_coordinator::ACTIVE_IMPROVEMENT_ALPN, native_network::FUSED_MEMBER_ALPN,
        };
        if matches!(alpn, FUSED_MEMBER_ALPN | ACTIVE_IMPROVEMENT_ALPN) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        iroh::endpoint::BeforeConnectOutcome::Accept
    }
}
#[cfg(target_os = "linux")]
async fn echo(
    a: &mut iroh::endpoint::MemberStream,
    b: &mut iroh::endpoint::MemberStream,
    sequence: u64,
) {
    let bytes = sequence.to_be_bytes();
    let (send, recv) = a.streams();
    let (send_back, recv_at_peer) = b.streams();
    let mut read = [0; 8];
    send.write_all(&bytes).await.unwrap();
    recv_at_peer.read_exact(&mut read).await.unwrap();
    assert_eq!(read, bytes);
    send_back.write_all(&read).await.unwrap();
    recv.read_exact(&mut read).await.unwrap();
    assert_eq!(read, bytes);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires a disposable network namespace for an IPv6-only address change"]
async fn ipv6_addition_keeps_ipv4_and_relay_validations_on_the_original_member() {
    use iroh::{
        Endpoint, EndpointAddr, TransportAddr,
        endpoint::{MemberConnection, presets},
    };
    use miocube_native::tcp_transport::TcpTransport;
    use std::sync::atomic::Ordering::Relaxed;
    use tokio::time::{sleep, timeout};

    let dir = tempfile::tempdir().unwrap();
    let mut hub = NativeNetwork::create(dir.path().join("hub")).await.unwrap();
    let peer = join(&mut hub, &dir.path().join("peer")).await;
    let (relay, _, mut config) = spawn_local_relay_config(true).await;
    config.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
    let dials = Dials::default();
    for node in [&hub, &peer] {
        node.save_resource_configuration(&config).unwrap();
    }
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .hooks(dials.clone())
            .test_suppress_member_direct_announcements()
    };
    let setup = Duration::from_secs(15);
    let client = hub
        .bind_member_fusion_endpoint_with(builder(), setup)
        .await
        .unwrap();
    let listener = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::default());
    let server = peer
        .bind_member_fusion_endpoint_with(
            builder().add_custom_transport(Arc::new(listener.clone())),
            setup,
        )
        .await
        .unwrap();
    client.test_disable_background_udp();
    server.test_disable_background_udp();
    timeout(setup, async {
        tokio::join!(client.online(), server.online())
    })
    .await
    .unwrap();
    let udp = *server.addr().ip_addrs().find(|ip| ip.is_ipv4()).unwrap();
    let (out, incoming) = tokio::join!(
        client.connect(EndpointAddr::new(server.id()).with_ip_addr(udp)),
        server.accept()
    );
    let originals = [out.unwrap(), incoming.unwrap().unwrap()];
    let ids = originals.each_ref().map(MemberConnection::stable_id);
    let original = &originals[0];
    assert_eq!(original.initial_data_path(), &TransportAddr::Ip(udp));
    assert_eq!(dials.0.load(Relaxed), 1);
    let mut a = original.open_bi().await.unwrap();
    a.streams().0.write_all(b"m").await.unwrap();
    let mut b = originals[1].accept_bi().await.unwrap();
    let mut first = [0];
    b.streams().1.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"m");
    echo(&mut a, &mut b, 1).await;

    let tcp = TransportAddr::Custom(TcpTransport::address(listener.bound_socket_addr().unwrap()));
    let backup = TransportAddr::Relay(relay.http_url().unwrap());
    let (direct_started, resume_direct, direct_retained) =
        original.test_hold_validation(tcp.clone());
    let (relay_started, resume_relay, relay_retained) =
        original.test_hold_validation(backup.clone());
    client
        .learn_path_candidates(
            EndpointAddr::new(server.id()).with_addrs([tcp.clone(), backup.clone()]),
        )
        .await;
    timeout(Duration::from_secs(5), async {
        let (direct_id, relay_id) = tokio::try_join!(direct_started, relay_started).unwrap();
        assert_ne!(direct_id, relay_id);
        let v4 = originals
            .each_ref()
            .map(|m| m.test_family_generation(false));
        let v6 = originals.each_ref().map(|m| m.test_family_generation(true));
        add_ipv6_source("2001:db8:205::8/128");
        while v6.iter().any(|token| token.is_current()) {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(v4.iter().all(|token| token.is_current()));
        echo(&mut a, &mut b, 2).await;
        resume_direct.send(()).unwrap();
        resume_relay.send(()).unwrap();
        tokio::try_join!(direct_retained, relay_retained)
            .expect("both original validations retained");
        for (id, address) in [(direct_id, tcp), (relay_id, backup)] {
            let paths = original.paths();
            let path = paths.get(id).unwrap();
            assert_eq!(path.remote_addr(), &address);
            assert!(path.stats().acknowledgment.is_some());
        }
        echo(&mut a, &mut b, 3).await;
    })
    .await
    .expect("IPv6-only update must not restart either validation");
    assert_eq!(ids, originals.each_ref().map(MemberConnection::stable_id));
    assert_eq!(dials.0.load(Relaxed), 1);
    drop((a, b));
    tokio::join!(client.close(), server.close());
    tokio::join!(hub.close(), peer.close());
    relay.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
enum TcpRound {
    LoseSourceBeforeReady,
    Commit,
    Cancel,
    RetryAfterNetworkChange,
    RetryAfterCooldown,
    StandbyRetry(u64),
    Requalify,
}

#[cfg(target_os = "linux")]
async fn observed_tcp_on_application_members(scenario: TcpRound) {
    observed_tcp_on_application_members_family(scenario, false).await;
}

#[cfg(target_os = "linux")]
async fn observed_tcp_on_application_members_family(scenario: TcpRound, ipv6: bool) {
    use iroh::{EndpointAddr, TransportAddr, endpoint::MemberConnection};
    use miocube_native::{
        native_network::member_fusion_attempt_id, path_selection::PathPreference,
        tcp_transport::TcpTransport,
    };
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use tokio::time::{Instant, timeout};

    let dir = tempfile::tempdir().unwrap();
    let mut provider = NativeNetwork::create(dir.path().join("provider"))
        .await
        .unwrap();
    let consumer = join(&mut provider, &dir.path().join("consumer")).await;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let relay_url = relay.http_url().unwrap();
    let cooldown_retry = matches!(
        scenario,
        TcpRound::RetryAfterCooldown | TcpRound::StandbyRetry(_)
    );
    let requalify = matches!(scenario, TcpRound::Requalify);
    let retry = cooldown_retry || matches!(scenario, TcpRound::RetryAfterNetworkChange);
    let retry_interval = Duration::from_millis(600);
    let loopback: std::net::IpAddr = if matches!(scenario, TcpRound::LoseSourceBeforeReady) {
        "2001:db8:205::7".parse().unwrap()
    } else if ipv6 {
        std::net::Ipv6Addr::LOCALHOST.into()
    } else {
        Ipv4Addr::LOCALHOST.into()
    };
    let gate_replies = !matches!(scenario, TcpRound::StandbyRetry(_));
    let (observer0, listener0, mut sources0) =
        tcp_binding_observer::tcp_binding_observer_gated(loopback, None, usize::from(retry), gate_replies)
            .await;
    let (observer1, listener1, mut sources1) =
        tcp_binding_observer::tcp_binding_observer_gated(loopback, None, usize::from(retry), gate_replies)
            .await;
    let observers = [observer0, observer1];
    let (merged_tx, mut sources) = tokio::sync::mpsc::unbounded_channel();
    let merge0 = {
        let tx = merged_tx.clone();
        tokio::spawn(async move {
            while let Some((peer, release)) = sources0.recv().await {
                if tx.send((0usize, peer, release)).is_err() {
                    break;
                }
            }
        })
    };
    let merge1 = {
        let tx = merged_tx;
        tokio::spawn(async move {
            while let Some((peer, release)) = sources1.recv().await {
                if tx.send((1usize, peer, release)).is_err() {
                    break;
                }
            }
        })
    };
    for (side, node) in [&consumer, &provider].into_iter().enumerate() {
        let observer = observers[side];
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![
            Resource {
                url: relay_url.to_string(),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "owned healthy relay".into(),
            },
            Resource {
                url: format!("stun+tcp://{observer}/"),
                uses: [ResourceUse::Observation].into(),
                limitation: "owned TCP observer of the per-round punch listener".into(),
            },
        ]);
        if matches!(scenario, TcpRound::Commit) && !ipv6 {
            config.replacement.as_mut().unwrap().insert(
                0,
                Resource {
                    url: "stun+tcp://[::1]:9/".into(),
                    uses: [ResourceUse::Observation].into(),
                    limitation: "an unusable first observer leaves IPv4 alternatives eligible"
                        .into(),
                },
            );
        }
        config.udp_direct_disabled = true;
        config.tcp_listen = Some(
            (
                if matches!(scenario, TcpRound::RetryAfterCooldown) {
                    // Only the observed listener participates in the cooldown test.
                    // Other host interfaces can otherwise qualify TCP while ACKs
                    // for the observed loopback route are still suppressed.
                    loopback
                } else if ipv6 {
                    std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
                } else {
                    Ipv4Addr::UNSPECIFIED.into()
                },
                0,
            )
                .into(),
        );
        config.path_selection.preference = PathPreference::PreferDirect;
        config.maintenance.quality_interval_ms = 250;
        if cooldown_retry || requalify || matches!(scenario, TcpRound::LoseSourceBeforeReady) {
            config.maintenance.exploration_interval_ms = match scenario {
                TcpRound::StandbyRetry(interval) => interval,
                _ => 30_000,
            };
            config.maintenance.path_retry_base_ms = retry_interval.as_millis() as u64;
        }
        if matches!(scenario, TcpRound::Cancel) {
            config.maintenance.standby_member_limit = Some(0);
        }
        config.maintenance.contact_timeout_ms = 8_000;
        node.save_resource_configuration(&config).unwrap();
    }
    let dials = [Dials::default(), Dials::default()];
    let consumer = consumer
        .maintain_network_with_endpoint(
            Ipv4Addr::LOCALHOST,
            |b| {
                b.hooks(dials[0].clone())
                    .test_suppress_member_direct_announcements()
            },
            |router| router,
        )
        .await
        .unwrap();
    let provider = provider
        .maintain_application_network(Ipv4Addr::LOCALHOST, |b| {
            b.hooks(dials[1].clone())
                .test_suppress_member_direct_announcements()
        })
        .await
        .unwrap();
    let announced = [&consumer, &provider].map(|node| {
        node.addr()
            .addrs
            .iter()
            .find_map(|addr| match addr {
                TransportAddr::Custom(addr) => TcpTransport::socket_addr(addr).ok(),
                _ => None,
            })
            .unwrap()
    });
    assert!(
        announced.iter().all(|addr| !addr.ip().is_unspecified()),
        "{announced:?}"
    );
    let announced_loopback = announced.map(|addr| std::net::SocketAddr::from((loopback, addr.port())));
    let relay_path = TransportAddr::Relay(relay_url.clone());
    let (out, entrance) = tokio::join!(
        consumer
            .connect_member(EndpointAddr::new(provider.endpoint().id()).with_relay_url(relay_url)),
        provider.accept_member()
    );
    let originals = [out.unwrap(), entrance.unwrap().unwrap()];
    let ids = originals.each_ref().map(MemberConnection::stable_id);
    let initial_dials = dials.each_ref().map(|d| d.0.load(Relaxed));
    assert!(initial_dials.iter().all(|count| *count <= 1));
    assert!((1..=2).contains(&initial_dials.iter().sum::<usize>()));
    assert_eq!(
        member_fusion_attempt_id(&originals[0]).unwrap(),
        member_fusion_attempt_id(&originals[1]).unwrap()
    );
    assert!(
        originals
            .iter()
            .all(|m| m.initial_data_path() == &relay_path)
    );
    if let TcpRound::StandbyRetry(_) = scenario {
        timeout(Duration::from_secs(6), async {
            let mut first = [None; 2];
            for _ in 0..2 {
                let (side, addr, _) = sources.recv().await.unwrap();
                assert_eq!(addr.ip(), loopback);
                assert_ne!(addr.port(), 0);
                assert_ne!(addr.port(), announced[side].port());
                first[side] = Some(addr);
            }
            let first = first.map(Option::unwrap);
            let failed = Instant::now();
            let mut second = [None; 2];
            for _ in 0..2 {
                let (side, addr, _) = sources.recv().await.unwrap();
                assert_eq!(addr.ip(), loopback);
                assert_ne!(addr.port(), 0);
                assert_ne!(addr.port(), announced[side].port());
                assert_ne!(addr.port(), first[side].port(), "retry round must use a fresh punch listener port");
                second[side] = Some(addr);
            }
            assert!(failed.elapsed() >= retry_interval * 2 - Duration::from_millis(80));
            while !originals.iter().all(|conn| conn.paths().iter().any(|p|
                p.is_selected() && matches!(p.remote_addr(), TransportAddr::Custom(addr) if addr.id() == miocube_native::tcp_transport::DATA_TRANSPORT_ID) && p.stats().acknowledgment.is_some())) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (a,b) = tokio::join!(originals[0].open_bi(), originals[1].accept_bi());
            echo(&mut a.unwrap(), &mut b.unwrap(), 158).await;
        }).await.expect("standby TCP retries without stream traffic or ping");
        tokio::join!(consumer.close(), provider.close());
        listener0.abort();
        listener1.abort();
        merge0.abort();
        merge1.abort();
        relay.shutdown().await.unwrap();
        return;
    }
    let suppressed = Arc::new(AtomicBool::new(true));
    let client_side = usize::from(!originals[0].side().is_client());
    let ready = matches!(scenario, TcpRound::LoseSourceBeforeReady)
        .then(|| originals[1 - client_side].test_delay_tcp_ready());
    let endpoints = [consumer.endpoint(), provider.endpoint()];
    let generations =
        [consumer.endpoint(), provider.endpoint()].map(|e| e.udp_network_generation());
    let started = Instant::now();
    // The accepting side's real business can trigger the client-controlled TCP round.
    let mut a = originals[1].open_bi().await.unwrap();
    a.streams().0.write_all(b"open original").await.unwrap();
    let mut b = originals[0].accept_bi().await.unwrap();
    let stream = u64::from(a.streams().0.id());
    assert_eq!(u64::from(b.streams().0.id()), stream);
    let mut open = [0; 13];
    b.streams().1.read_exact(&mut open).await.unwrap();
    assert_eq!(&open, b"open original");
    echo(&mut a, &mut b, 1).await;
    if let Some((reached, hold_reply)) = ready {
        timeout(Duration::from_secs(5), reached)
            .await
            .expect("peer received the TCP request")
            .unwrap();
        let dialer = &originals[client_side];
        assert!(dialer.test_tcp_reservation_held(ipv6));
        let old_routes = [0, 1].map(|side| {
            endpoints[side]
                .binding_route_generation(announced_loopback[side], observers[side])
                .unwrap()
        });
        let v4 = originals
            .each_ref()
            .map(|member| member.test_family_generation(false));
        assert!(
            std::process::Command::new("ip")
                .args(["-6", "addr", "del", "2001:db8:205::7/128", "dev", "lo"])
                .status()
                .unwrap()
                .success()
        );
        timeout(Duration::from_secs(2), async {
            while dialer.test_tcp_reservation_held(ipv6) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the missing source releases TCP before the peer replies or the eight-second deadline expires");
        echo(&mut a, &mut b, 2).await;
        assert_eq!(ids, originals.each_ref().map(MemberConnection::stable_id));
        assert!(
            sources.try_recv().is_err(),
            "retired round must not observe"
        );
        timeout(Duration::from_secs(2), async {
            while old_routes.iter().any(|token| token.is_current()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both owners process the loss before restoration");
        drop(hold_reply);
        let removed = originals
            .each_ref()
            .map(|member| member.test_family_generation(true));
        add_ipv6_source("2001:db8:205::7/128");
        timeout(Duration::from_secs(2), async {
            while removed.iter().any(|token| token.is_current()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both owners process the restored binding");
        assert!(v4.iter().all(|token| token.is_current()));
        assert!(old_routes.iter().all(|token| !token.is_current()));
        // Fall through to the same two fresh listener observations, path ACK
        // and original stream checks as the normal successful round.
    }
    let mut failed_round: Option<[std::net::SocketAddr; 2]> = None;
    let mut cooldown_obs = None;
    if retry {
        let first = timeout(Duration::from_secs(4), async {
            [sources.recv().await.unwrap(), sources.recv().await.unwrap()]
        })
        .await
        .expect("the original member connection must perform both initial TCP observations");
        assert_ne!(first[0].0, first[1].0);
        let mut by_side = [None; 2];
        for (side, addr, release) in first {
            assert!(release.is_none());
            assert_eq!(addr.ip(), loopback);
            assert_ne!(addr.port(), 0);
            assert_ne!(addr.port(), announced[side].port());
            by_side[side] = Some(addr);
        }
        let by_side = by_side.map(Option::unwrap);
        assert_ne!(by_side[0], by_side[1]);
        let failed_routes = by_side.map(TcpTransport::address);
        failed_round = Some(by_side);
        assert!(
            originals.iter().enumerate().all(|(side, member)| !member
                .paths()
                .iter()
                .any(|path| path.remote_addr()
                    == &TransportAddr::Custom(failed_routes[1 - side].clone())))
        );
        echo(&mut a, &mut b, 10).await;
        if cooldown_retry {
            let first_round = Instant::now();
            let (obs, request_count) = timeout(Duration::from_secs(4), async {
                let mut business = tokio::time::interval(Duration::from_millis(25));
                let mut sequence = 11;
                loop {
                    tokio::select! {
                        biased;
                        obs = sources.recv() => break (obs.unwrap(), sequence - 11),
                        _ = business.tick() => {
                            echo(&mut a, &mut b, sequence).await;
                            sequence += 1;
                        }
                    }
                }
            })
            .await
            .expect(
                "continuous business must retry an observed TCP failure in the same generation",
            );
            let elapsed = first_round.elapsed();
            assert!(
                elapsed >= retry_interval * 2 - Duration::from_millis(50),
                "{elapsed:?}"
            );
            assert!(request_count >= 2);
            assert!(generations.iter().all(|generation| generation.is_current()));
            cooldown_obs = Some(obs);
            eprintln!("MIO155 TCP cooldown={elapsed:?} sameGenerationRequests={request_count}");
        } else {
            for endpoint in [provider.endpoint(), consumer.endpoint()] {
                let previous = endpoint.udp_network_generation();
                endpoint.network_change().await;
                timeout(Duration::from_secs(1), async {
                    while previous.is_current() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the socket actor must process the network notification");
            }
        }
    }
    let (observed, path_id) = timeout(Duration::from_secs(5), async {
        let first = match cooldown_obs {
            Some(obs) => obs,
            None => sources.recv().await.unwrap(),
        };
        let second = sources.recv().await.unwrap();
        assert_ne!(first.0, second.0, "both sides must observe their per-round punch listeners");
        let mut by_side = [None; 2];
        let mut releases = Vec::with_capacity(2);
        for (side, addr, release) in [first, second] {
            assert_eq!(addr.ip(), loopback);
            assert_ne!(addr.port(), 0);
            assert_ne!(addr.port(), announced[side].port(), "punch round must not reuse global listener port");
            if let Some(prev) = failed_round {
                assert_ne!(addr.port(), prev[side].port(), "retry round must use a fresh punch listener port");
            }
            by_side[side] = Some(addr);
            if let Some(rel) = release {
                releases.push(rel);
            }
        }
        let observed = by_side.map(Option::unwrap);
        assert_ne!(observed[0], observed[1]);
        let peer_routes = observed.map(TcpTransport::address);
        for (side, owner) in originals.iter().enumerate() {
            owner.test_suppress_custom_acks(
                endpoints[side],
                &peer_routes[1 - side],
                suppressed.clone(),
            );
        }
        for rel in releases {
            let _ = rel.send(());
        }
        loop {
            if let Some(id) = originals[0]
                .paths()
                .iter()
                .find(|p| {
                    p.remote_addr() == &TransportAddr::Custom(peer_routes[1].clone())
                        && originals[1].paths().get(p.id()).is_some_and(|other| {
                            other.remote_addr() == &TransportAddr::Custom(peer_routes[0].clone())
                        })
                })
                .map(|p| p.id())
            {
                break (observed, id);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("configured enhanced TCP must observe and prime the original QUIC connection");
    for m in &originals {
        assert!(
            m.paths()
                .iter()
                .any(|p| p.is_selected() && p.remote_addr() == &relay_path)
        );
        assert!(
            m.paths()
                .get(path_id)
                .unwrap()
                .stats()
                .acknowledgment
                .is_none()
        );
    }
    echo(&mut a, &mut b, 2).await;
    if matches!(scenario, TcpRound::Cancel) {
        let mut maintenance = originals[0].open_maintenance_bi().await.unwrap();
        maintenance
            .streams()
            .0
            .write_all(b"same original")
            .await
            .unwrap();
        let mut peer = originals[1].accept_bi().await.unwrap();
        peer.streams().1.read_exact(&mut open).await.unwrap();
        assert_eq!(&open, b"same original");
        assert!(!maintenance.is_business() && !peer.is_business());
        drop((a, b));
        timeout(Duration::from_secs(3), async {
            while originals.iter().any(|m| m.paths().get(path_id).is_some()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("last business release drops both uncommitted TCP candidates");
        for m in &originals {
            assert!(
                m.paths()
                    .iter()
                    .any(|p| p.is_selected() && p.remote_addr() == &relay_path)
            );
        }
        echo(&mut maintenance, &mut peer, 3).await;
        eprintln!("MIO155 TCP cancelled originals={ids:?} relayMaintenanceReply=3");
    } else {
        suppressed.store(false, Relaxed);
        timeout(Duration::from_secs(6), async {
            while !originals.iter().all(|m| {
                m.paths().get(path_id).is_some_and(|p| {
                    p.is_selected()
                        && p.stats()
                            .acknowledgment
                            .is_some_and(|ack| ack.sent_at >= started.into_std())
                })
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("only the exact fresh-ACK TCP path can take the original stream");
        let received = [
            originals[1]
                .test_observe_stream_receive(path_id, &a)
                .unwrap(),
            originals[0]
                .test_observe_stream_receive(path_id, &b)
                .unwrap(),
        ];
        echo(&mut a, &mut b, 3).await;
        assert!(received.into_iter().all(|received| received.confirm()));
        for (side, original) in originals.iter().enumerate() {
            let paths = original.paths();
            let path = paths.get(path_id).unwrap();
            eprintln!(
                "MIO155 TCP side={side} stable={} stream={stream} binding={} observed={} path={path_id} ack_ms={}",
                ids[side],
                announced[side],
                observed[side],
                path.stats()
                    .acknowledgment
                    .unwrap()
                    .received_at
                    .duration_since(started.into_std())
                    .as_millis()
            );
        }
        if requalify {
            suppressed.store(true, Relaxed);
            let retired = Instant::now();
            originals[0].paths().get(path_id).unwrap().close().unwrap();
            timeout(Duration::from_secs(3), async {
                while !originals.iter().all(|m| {
                    let paths = m.paths();
                    paths.get(path_id).is_none()
                        && paths
                            .iter()
                            .any(|p| p.is_selected() && p.remote_addr() == &relay_path)
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("retiring the selected TCP path must return both originals to their relay");
            let relay = noq_proto::PathId::ZERO;
            let relay_bytes = [
                originals[1].test_observe_stream_receive(relay, &a).unwrap(),
                originals[0].test_observe_stream_receive(relay, &b).unwrap(),
            ];
            echo(&mut a, &mut b, 4).await;
            assert!(relay_bytes.into_iter().all(|received| received.confirm()));

            let replacement = timeout(Duration::from_secs(5), async {
                let first = sources.recv().await.unwrap();
                let second = sources.recv().await.unwrap();
                assert_ne!(first.0, second.0, "observe both fresh round listeners again");
                let mut by_side = [None; 2];
                for (side, addr, release) in [first, second] {
                    assert_eq!(addr.ip(), loopback);
                    assert_ne!(addr.port(), 0);
                    assert_ne!(addr.port(), announced[side].port());
                    assert_ne!(
                        addr.port(),
                        observed[side].port(),
                        "requalification must bind a fresh per-round punch listener port"
                    );
                    by_side[side] = Some(addr);
                    if let Some(rel) = release {
                        let _ = rel.send(());
                    }
                }
                let replacement_routes = by_side.map(Option::unwrap).map(TcpTransport::address);
                suppressed.store(false, Relaxed);
                loop {
                    let ids = std::array::from_fn(|side| {
                        originals[side]
                            .paths()
                            .iter()
                            .find(|p| {
                                p.id() != path_id
                                    && p.is_selected()
                                    && p.remote_addr()
                                        == &TransportAddr::Custom(
                                            replacement_routes[1 - side].clone(),
                                        )
                                    && p.stats()
                                        .acknowledgment
                                        .is_some_and(|ack| ack.sent_at >= retired.into_std())
                            })
                            .map(|p| p.id())
                    });
                    if let [Some(a), Some(b)] = ids
                        && a == b
                    {
                        break a;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(
                "the original members must observe and requalify a new TCP path after retirement",
            );
            assert!(generations.iter().all(|generation| generation.is_current()));
            let tcp_bytes = [
                originals[1]
                    .test_observe_stream_receive(replacement, &a)
                    .unwrap(),
                originals[0]
                    .test_observe_stream_receive(replacement, &b)
                    .unwrap(),
            ];
            echo(&mut a, &mut b, 5).await;
            assert!(tcp_bytes.into_iter().all(|received| received.confirm()));
            eprintln!(
                "MIO155 TCP retired={path_id} relaySequence=4 replacement={replacement} tcpSequence=5 ids={ids:?} stream={stream} elapsed={:?}",
                retired.elapsed()
            );
        }
        drop((a, b));
    }
    assert_eq!(originals.each_ref().map(MemberConnection::stable_id), ids);
    assert_eq!(dials.each_ref().map(|d| d.0.load(Relaxed)), initial_dials);
    assert!(sources.try_recv().is_err());
    listener0.abort();
    listener1.abort();
    merge0.abort();
    merge1.abort();
    tokio::join!(consumer.close(), provider.close());
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn member_business_reaches_relay_missing_from_the_saved_contact() {
    use iroh::{
        EndpointAddr, TransportAddr,
        protocol::{AcceptError, ProtocolHandler},
    };
    use miocube_native::connection_coordinator::MEMBER_ALPN;

    #[derive(Debug)]
    struct Echo;
    impl ProtocolHandler for Echo {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            let (mut send, mut recv) = connection.accept_bi().await?;
            let request = recv.read_to_end(8).await.map_err(AcceptError::from_err)?;
            send.write_all(&request)
                .await
                .map_err(AcceptError::from_err)?;
            send.finish()?;
            send.stopped().await.map_err(AcceptError::from_err)?;
            Ok(())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let mut server = NativeNetwork::create(directory.path().join("server"))
        .await
        .unwrap();
    let client = join(&mut server, &directory.path().join("client")).await;
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let healthy = relay.http_url().unwrap();
    // Keep the listener open and leave its WebSocket handshakes unanswered.
    // The first candidate therefore consumes the old serial dial's entire budget.
    let blackhole = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let stale: iroh::RelayUrl = format!("http://{}/", blackhole.local_addr().unwrap())
        .parse()
        .unwrap();
    for (node, relays) in [(&server, vec![&healthy]), (&client, vec![&stale, &healthy])] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(
            relays
                .into_iter()
                .map(|url| Resource {
                    url: url.to_string(),
                    uses: BTreeSet::from([ResourceUse::DataRelay]),
                    limitation: "member relay redial fixture".into(),
                })
                .collect(),
        );
        config.udp_direct_disabled = true;
        config.tcp_direct_disabled = true;
        config.member_data_relay_disabled = true;
        config.maintenance.contact_timeout_ms = 3000;
        node.save_resource_configuration(&config).unwrap();
    }
    let server = server
        .maintain_network_with(Ipv4Addr::LOCALHOST, |router| {
            router.accept(MEMBER_ALPN, Echo)
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), server.endpoint().online())
        .await
        .unwrap();
    let client = client.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let peer = server.endpoint().id();
    let target = EndpointAddr::new(peer).with_addrs([TransportAddr::Relay(stale)]);
    let (connection, _activity) = client
        .connect(target, MEMBER_ALPN)
        .await
        .expect("a stale relay must leave time to reach the configured relay serving the peer");
    assert_eq!(connection.remote_id(), peer);
    assert!(
        connection
            .paths()
            .iter()
            .any(|path| path.remote_addr() == &TransportAddr::Relay(healthy.clone()))
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&42u64.to_be_bytes()).await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(8).await.unwrap(), 42u64.to_be_bytes());
    })
    .await
    .unwrap();
    client.close().await;
    server.close().await;
}

#[tokio::test]
async fn failed_shared_repair_leaves_the_original_stream_to_transport_timeout() {
    use iroh::EndpointAddr;
    use tokio::time::{Instant, timeout};
    use tokio_util::sync::CancellationToken;

    let dir = tempfile::tempdir().unwrap();
    let mut provider = NativeNetwork::create(dir.path().join("provider"))
        .await
        .unwrap();
    let consumer = join(&mut provider, &dir.path().join("consumer")).await;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let url = relay.http_url().unwrap();
    for node in [&provider, &consumer] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![Resource {
            url: url.to_string(),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "owned removable data relay".into(),
        }]);
        config.udp_direct_disabled = true;
        config.tcp_direct_disabled = true;
        config.member_data_relay_disabled = true;
        node.save_resource_configuration(&config).unwrap();
    }
    let provider = provider
        .maintain_network(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let consumer = consumer
        .maintain_network(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    tokio::join!(provider.endpoint().online(), consumer.endpoint().online());
    let target = EndpointAddr::new(provider.endpoint().id()).with_relay_url(url);
    let (out, incoming) = tokio::join!(
        consumer.connect_member(target.clone()),
        provider.accept_member()
    );
    let (original, peer) = (out.unwrap(), incoming.unwrap().unwrap());
    let (left, right) = tokio::join!(original.open_bi(), peer.accept_bi());
    let (mut left, mut right) = (left.unwrap(), right.unwrap());
    // Opening a separate ACTIVE exchange must fail on a native maintained node.
    let refused = consumer
        .endpoint()
        .connect_control(
            target,
            miocube_native::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN,
        )
        .await;
    assert!(refused.is_err());
    left.streams().0.write_all(b"before").await.unwrap();
    let mut received = [0; 6];
    right.streams().1.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"before");
    right.streams().0.write_all(&received).await.unwrap();
    left.streams().1.read_exact(&mut received).await.unwrap();
    assert_eq!(&received, b"before");

    relay.shutdown().await.unwrap();
    assert!(original.close_reason().is_none());
    let repair = || {
        original.repair_path_until(
            Instant::now() + Duration::from_millis(500),
            CancellationToken::new(),
        )
    };
    assert!(repair().await.is_err());
    assert!(original.close_reason().is_none());
    let reason = timeout(Duration::from_secs(45), original.closed())
        .await
        .unwrap();
    assert!(matches!(reason, iroh::endpoint::ConnectionError::TimedOut));
    assert_eq!(
        repair().await.unwrap_err().kind(),
        std::io::ErrorKind::NotConnected
    );
    assert!(left.streams().0.write_all(b"old stream").await.is_err());
    assert!(left.streams().1.read_exact(&mut [0]).await.is_err());
    tokio::join!(consumer.close(), provider.close());
}

async fn connect(
    client: &RestrictedEndpoint,
    server: &RestrictedEndpoint,
    alpn: &[u8],
) -> (Connection, Connection) {
    native_connections::member_pair(client, server, alpn).await
}

fn configure(node: &NativeNetwork, relay: Option<&str>) {
    let resources = relay
        .into_iter()
        .map(|url| Resource {
            url: url.into(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "owned maintenance relay".into(),
        })
        .collect();
    let mut config = local_custom_resource_config(resources, relay.is_none());
    config.maintenance.exploration_interval_ms = 1_000;
    config.maintenance.contact_timeout_ms = 500;
    node.save_resource_configuration(&config).unwrap();
}

#[derive(Clone, Debug)]
struct ObserveRecoveryDials(Arc<std::sync::Mutex<Vec<std::time::Instant>>>);

impl iroh::endpoint::EndpointHooks for ObserveRecoveryDials {
    async fn before_connect(
        &self,
        _remote: &iroh::EndpointAddr,
        alpn: &[u8],
    ) -> iroh::endpoint::BeforeConnectOutcome {
        if alpn == RECOVERY_REPLICA_ALPN {
            self.0.lock().unwrap().push(std::time::Instant::now());
        }
        iroh::endpoint::BeforeConnectOutcome::Accept
    }
}

#[tokio::test]
async fn startup_automatically_recovers_and_saves_history_without_business() {
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    config.tcp_direct_disabled = true;
    config.maintenance.exploration_interval_ms = 1_000;
    config.maintenance.contact_timeout_ms = 500;
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    a.close().await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    admin.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    for node in [&a, &c] {
        node.save_resource_configuration(&config).unwrap();
    }
    let c_id = c.status().node_id;
    assert!(!a.status().members.iter().any(|(id, _)| *id == c_id));
    let resources = Arc::new(
        c.bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap(),
    );
    resources
        .endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec()]);
    resources.endpoint().online().await;
    let udp = resources
        .endpoint()
        .bound_sockets()
        .into_iter()
        .find(|addr| addr.is_ipv4() && addr.ip().is_loopback())
        .expect("recovery provider has a loopback UDP socket");
    let hint = iroh::EndpointAddr::new(resources.endpoint().id())
        .with_relay_url(url.parse().unwrap())
        .with_ip_addr(udp);
    let serving_resources = resources.clone();
    let serving = tokio::spawn(async move {
        while let Some(incoming) = serving_resources.endpoint().accept().await {
            // Bootstrap history is control-only; ordinary acceptance rejects it.
            let Ok(incoming) = incoming.accept_control() else {
                continue;
            };
            if let Ok(connection) = incoming.await {
                let connection = Arc::new(connection);
                let _ = c
                    .serve_network_recovery(&serving_resources, &connection)
                    .await;
            }
        }
        c.close().await;
    });
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(hint).await.unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == c_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    a.close().await;
    resources.endpoint().close().await;
    serving.await.unwrap();
    let reopened = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    let saved = reopened.status().members.iter().any(|(id, _)| *id == c_id);
    reopened.close().await;
    relay.shutdown().await.unwrap();
    assert!(
        recovered && saved,
        "startup maintenance must recover and durably save the unknown member without a business request"
    );
}

#[tokio::test]
async fn continuous_failure_backs_off_then_an_online_member_recovers_without_dial_storm() {
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    a.close().await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    admin.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    configure(&a, None);
    configure(&c, None);
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hooks = ObserveRecoveryDials(observed.clone());
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a = a
        .maintain_network_with_endpoint(
            Ipv4Addr::LOCALHOST,
            |builder| builder.hooks(hooks),
            |router| router,
        )
        .await
        .unwrap();
    a.offer_contact(
        iroh::EndpointAddr::new(
            iroh::EndpointId::from_bytes(c.status().node_id.as_bytes()).unwrap(),
        )
        .with_ip_addr(silent.local_addr().unwrap()),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(8)).await;
    let times = observed.lock().unwrap().clone();
    let backed_off = times.len() >= 3
        && times[2].duration_since(times[1])
            > times[1].duration_since(times[0]) + Duration::from_millis(500);
    let c_id = c.status().node_id;
    let resources = Arc::new(
        c.bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap(),
    );
    resources
        .endpoint()
        .set_alpns(vec![RECOVERY_REPLICA_ALPN.to_vec()]);
    let hint = iroh::EndpointAddr::new(resources.endpoint().id()).with_ip_addr(
        resources
            .endpoint()
            .bound_sockets()
            .into_iter()
            .find(|addr| addr.is_ipv4() && addr.ip().is_loopback())
            .unwrap(),
    );
    let serving_resources = resources.clone();
    let serving = tokio::spawn(async move {
        while let Some(incoming) = serving_resources.endpoint().accept().await {
            // Bootstrap history is control-only; ordinary acceptance rejects it.
            let Ok(incoming) = incoming.accept_control() else {
                continue;
            };
            if let Ok(connection) = incoming.await {
                let connection = Arc::new(connection);
                let _ = c
                    .serve_network_recovery(&serving_resources, &connection)
                    .await;
            }
        }
        c.close().await;
    });
    a.offer_contact(hint).await.unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(14), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == c_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    a.close().await;
    resources.endpoint().close().await;
    serving.await.unwrap();
    eprintln!(
        "OBSERVED recovery_dials={} first_gaps_ms={:?}",
        times.len(),
        times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect::<Vec<_>>()
    );
    assert!(
        backed_off,
        "repeated real failed recovery dials must slow down instead of dialing at a fixed interval"
    );
    assert!(
        recovered,
        "a later online member must recover without user business traffic"
    );
    assert!(times.len() <= 4, "no background dial storm");
}

#[tokio::test]
async fn a_new_contact_wakes_waiting_maintenance_and_verified_contact_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    a.close().await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    admin.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    for node in [&a, &c] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        node.save_resource_configuration(&config).unwrap();
    }
    let c_id = c.status().node_id;
    let c = c.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!a.node_status().members.iter().any(|(id, _)| *id == c_id));
    for _ in 0..32 {
        a.offer_contact(c.addr()).await.unwrap();
    }
    let recovered = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == c_id)
                && a.maintenance_status().neighbors.len() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    let attempts = a.maintenance_status().contact_attempts;
    eprintln!(
        "OBSERVED duplicate_hints=32 actual_contact_attempts={attempts} live_neighbors={}",
        a.maintenance_status().neighbors.len()
    );
    a.close().await;
    assert!(
        recovered,
        "a new allowed direct hint must wake maintenance without business"
    );
    assert!(
        attempts <= 2,
        "duplicate identical hints must not cause simultaneous or repeated dials"
    );
    let a = NativeNetwork::open(dir.path().join("a"))
        .await
        .unwrap()
        .maintain_network(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let restored = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if a.maintenance_status().neighbors.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    a.close().await;
    c.close().await;
    assert!(
        restored,
        "the verified saved contact must be tried at startup without external discovery"
    );
}

#[tokio::test]
async fn conservative_and_active_nodes_observe_distinct_frequency_and_concurrency_budgets() {
    use miocube_native::network_maintenance::MaintenancePolicy;
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut hints = Vec::new();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut observers = Vec::new();
    for index in 0..4 {
        let peer = join(&mut admin, &dir.path().join(format!("peer{index}"))).await;
        let id = iroh::EndpointId::from_bytes(peer.status().node_id.as_bytes()).unwrap();
        peer.close().await;
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        hints.push(iroh::EndpointAddr::new(id).with_ip_addr(socket.local_addr().unwrap()));
        let observed = observed.clone();
        observers.push(tokio::spawn(async move {
            let mut bytes = [0; 2048];
            while socket.recv_from(&mut bytes).await.is_ok() {
                observed
                    .lock()
                    .unwrap()
                    .push((index, std::time::Instant::now()));
            }
        }));
    }
    let conservative = join(&mut admin, &dir.path().join("conservative")).await;
    let active = join(&mut admin, &dir.path().join("active")).await;
    admin.close().await;
    let mut results = Vec::new();
    for (node, mut policy) in [
        (conservative, MaintenancePolicy::conservative()),
        (active, MaintenancePolicy::active()),
    ] {
        // Measure replica exploration's neighbor budget on these four UDP sinks.
        // Background member standby can independently contact all admitted peers.
        policy.standby_member_limit = Some(0);
        policy.contact_timeout_ms = 500;
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance = policy;
        node.save_resource_configuration(&config).unwrap();
        observed.lock().unwrap().clear();
        let node = node.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
        for hint in &hints {
            node.offer_contact(hint.clone()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let packets = observed.lock().unwrap().clone();
        let peers: BTreeSet<_> = packets.iter().map(|(peer, _)| *peer).collect();
        let status = node.maintenance_status();
        results.push((status.contact_attempts, status.max_in_flight, peers.len()));
        assert!(status.neighbors.is_empty());
        node.close().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for observer in observers {
        observer.abort();
    }
    eprintln!(
        "OBSERVED (attempts,max_in_flight,UDP_targets) conservative={:?} active={:?}",
        results[0], results[1]
    );
    assert_eq!(results[0].0, 1);
    assert_eq!(results[0].1, 1);
    assert_eq!(results[0].2, 1);
    assert!(
        results[1].0 >= 4 && results[1].1 > 1 && results[1].1 <= 4 && results[1].2 == 4,
        "active effort must affect actual packets and parallel attempts"
    );
}

const BUSINESS: &[u8] = b"miocube/maintenance-business/1";

#[cfg(target_os = "linux")]
#[tokio::test]
async fn replica_sync_cadence_follows_only_exploration_interval() {
    use miocube_native::{admission_gate::ProtocolScope, offline_replica::REPLICA_ALPN};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let path = dir.path().join("client");
    let node = join(&mut admin, &path).await;
    node.close().await;
    admin
        .admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    let mut config = admin.resource_configuration().unwrap();
    config.replacement = Some(vec![]);
    admin.save_resource_configuration(&config).unwrap();
    let endpoint = admin
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let address = endpoint.addr();
    let syncs = Arc::new(AtomicUsize::new(0));
    let router = iroh::protocol::RestrictedRouter::builder(endpoint.endpoint().clone())
        .accept(
            REPLICA_ALPN,
            ObserveReplica {
                node: Arc::new(admin),
                syncs: syncs.clone(),
            },
        )
        .spawn();
    for interval in [1_000, 30_000] {
        let client = NativeNetwork::open(&path).await.unwrap();
        config.maintenance.exploration_interval_ms = interval;
        client.save_resource_configuration(&config).unwrap();
        let before = syncs.load(SeqCst);
        let client = client
            .maintain_application_network(Ipv4Addr::LOCALHOST, |b| b)
            .await
            .unwrap();
        client.offer_contact(address.clone()).await.unwrap();
        wait_neighbors(&client, 1).await;
        // The server counts a sync only after its send is acknowledged.
        let first = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let count = syncs.load(SeqCst);
                if count > before {
                    break count;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("server must finish the initial replica sync");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let repeats = syncs.load(SeqCst) - first;
        if interval == 1000 {
            assert!(repeats >= 1);
        } else {
            assert_eq!(repeats, 0);
        }
        client.close().await;
    }
    router.shutdown().await.unwrap();
}

#[derive(Debug)]
struct Echo;
impl iroh::protocol::ProtocolHandler for Echo {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let Ok(bytes) = recv.read_to_end(64 * 1024).await else {
                break;
            };
            if send.write_all(&bytes).await.is_err() {
                break;
            }
            if send.finish().is_err() {
                break;
            }
        }
        Ok(())
    }
}
#[tokio::test]
async fn real_business_has_priority_and_shared_identity_guard_prevents_duplicate_dials() {
    use miocube_native::{
        admission_gate::ProtocolScope, network_maintenance::MaintenanceState,
        resources::ResourceContactError,
    };
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    a.close().await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    admin.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    let mut config = local_custom_resource_config(vec![], true);
    config.maintenance.exploration_interval_ms = 1_000;
    config.maintenance.contact_timeout_ms = 2_000;
    for node in [&a, &c] {
        node.save_resource_configuration(&config).unwrap();
        node.admission_gate()
            .register_protocol(BUSINESS, ProtocolScope::Member);
    }
    let c = c
        .maintain_network_with(Ipv4Addr::LOCALHOST, |router| router.accept(BUSINESS, Echo))
        .await
        .unwrap();
    let c_priority = c.business_activity();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(c.addr()).await.unwrap();
    wait_neighbors(&a, 1).await;
    let original_neighbor = a.maintenance_status().neighbors[0].stable_id;
    let target = c.addr();
    let (first, duplicate) = tokio::join!(
        a.connect(target.clone(), BUSINESS),
        a.connect(target, BUSINESS)
    );
    let (connection, lease) = first.expect("the first foreground business dial must succeed");
    let Err(error) = duplicate else {
        panic!("the identity guard must reject a concurrent dial to the same peer");
    };
    assert!(
        matches!(
            &error,
            ResourceContactError::TemporarilyUnreachable { cause: Some(cause), .. }
                if cause.contains("already in flight")
        ),
        "expected the in-flight identity guard to reject the duplicate dial, got {error:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while a.maintenance_status().state != MaintenanceState::BusinessPriority {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let before = a.maintenance_status().contact_attempts;
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let new_hint = iroh::EndpointAddr::new(iroh::SecretKey::generate().public())
        .with_ip_addr(silent.local_addr().unwrap());
    a.offer_contact(new_hint).await.unwrap();
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    let bytes = vec![0x59; 32 * 1024];
    send.write_all(&bytes).await.unwrap();
    send.finish().unwrap();
    assert_eq!(recv.read_to_end(64 * 1024).await.unwrap(), bytes);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        a.maintenance_status().contact_attempts,
        before,
        "a real business lease defers new background contacts"
    );
    assert_eq!(
        a.maintenance_status().neighbors[0].stable_id,
        original_neighbor
    );
    connection.close(0u32.into(), b"business completed");
    drop(lease);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if a.maintenance_status().contact_attempts > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("maintenance resumes after business");
    drop(c_priority);
    a.close().await;
    c.close().await;
    eprintln!(
        "OBSERVED business_echo_bytes=32768 background_dials_during_business=0 duplicate_in_flight_rejected=true"
    );
}

#[tokio::test]
async fn partial_links_propagate_new_signed_history_on_the_same_neighbor_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    a.close().await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    for node in [&a, &c, &admin] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        node.save_resource_configuration(&config).unwrap();
    }
    let c = c.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(c.addr()).await.unwrap();
    wait_neighbors(&a, 1).await;
    let original = a.maintenance_status().neighbors[0].stable_id;
    let a_priority = a.business_activity();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let d = join(&mut admin, &dir.path().join("d")).await;
    let d_id = d.status().node_id;
    d.close().await;
    let admin = admin.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    c.offer_contact(admin.addr()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if c.node_status().members.iter().any(|(id, _)| *id == d_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("C syncs the original signed D authorization");
    admin.close().await; // Neither original author nor D remains online for A.
    assert!(!a.node_status().members.iter().any(|(id, _)| *id == d_id));
    drop(a_priority);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == d_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("A gets durable D records over partial A-C connectivity");
    let status = a.maintenance_status();
    assert_eq!(status.neighbors.len(), 1);
    assert_eq!(status.neighbors[0].stable_id, original);
    assert_eq!(status.last_sync.as_ref().unwrap().source, c.endpoint().id());
    assert!(status.last_sync.as_ref().unwrap().complete());
    a.close().await;
    c.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    assert!(a.status().members.iter().any(|(id, _)| *id == d_id));
    a.close().await;
    eprintln!(
        "OBSERVED partial_link=A-C-Creator original_author_offline_at_A_sync=true same_neighbor_session=true saved_new_member=true"
    );
}

#[tokio::test]
async fn node_quality_budget_changes_actual_quic_probe_frequency() {
    use miocube_native::network_maintenance::MaintenancePolicy;
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let a = join(&mut admin, &dir.path().join("a")).await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    // A must know C so its first ordinary session can be sampled directly.
    let a = {
        let mut a = a;
        for record in admin.management_history().await.unwrap() {
            a.ingest_management_record(record.header(), record.body())
                .await
                .unwrap();
        }
        a
    };
    for node in [&admin, &a, &c] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        node.save_resource_configuration(&config).unwrap();
    }
    admin.close().await;
    let c = c.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.close().await;
    let mut measured = Vec::new();
    // Reopen exactly the same durable A identity in the same controlled data
    // environment, varying only the maintenance quality interval.
    for interval in [5_000, 1_000] {
        let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
        let mut config = a.resource_configuration().unwrap();
        config.maintenance = MaintenancePolicy {
            exploration_interval_ms: 250,
            quality_interval_ms: interval,
            ..MaintenancePolicy::conservative()
        };
        a.save_resource_configuration(&config).unwrap();
        let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
        a.offer_contact(c.addr()).await.unwrap();
        wait_neighbors(&a, 1).await;
        let id = a.maintenance_status().neighbors[0].stable_id;
        let before = a.maintenance_status().neighbors[0].pings_sent;
        tokio::time::sleep(Duration::from_millis(3_500)).await;
        let status = a.maintenance_status();
        assert_eq!(status.neighbors[0].stable_id, id);
        measured.push(status.neighbors[0].pings_sent.saturating_sub(before));
        a.close().await;
        // C's peer-side connection promptly closes; keep its serving endpoint.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    c.close().await;
    eprintln!(
        "OBSERVED actual_QUIC_ping_delta conservative={} active={} window_ms=3500",
        measured[0], measured[1]
    );
    assert!(
        measured[1] >= 3 && measured[1] > measured[0],
        "quality budget must affect QUIC probes, beyond saved configuration values"
    );
}

#[tokio::test]
async fn active_budget_never_enables_disabled_signaling_or_forbidden_data_carriers() {
    use miocube_native::network_maintenance::{MaintenancePolicy, MaintenanceState};
    let (relay, url, _) = spawn_local_relay_config(false).await;
    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    node.save_resource_configuration(&local_custom_resource_config(vec![], true))
        .unwrap();
    configure(&node, Some(&url));
    let mut config = node.resource_configuration().unwrap();
    config.maintenance = MaintenancePolicy::active();
    config.udp_direct_disabled = true;
    config.tcp_direct_disabled = true;
    config
        .disabled_uses
        .extend([ResourceUse::Signaling, ResourceUse::DataRelay]);
    node.save_resource_configuration(&config).unwrap();
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let id = iroh::SecretKey::generate().public();
    let target = iroh::EndpointAddr::new(id).with_addrs([
        iroh::TransportAddr::Ip(socket.local_addr().unwrap()),
        iroh::TransportAddr::Relay(url.parse().unwrap()),
        iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            miocube_native::member_transport::TRANSPORT_ID,
            &[0; 48],
        )),
        iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            miocube_native::member_transport::DATA_TRANSPORT_ID,
            &[0; 32],
        )),
    ]);
    let node = node.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    for _ in 0..16 {
        node.offer_contact(target.clone()).await.unwrap();
        node.network_changed().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut packet = [0; 2048];
    assert!(
        tokio::time::timeout(Duration::from_millis(100), socket.recv_from(&mut packet))
            .await
            .is_err()
    );
    let status = node.maintenance_status();
    assert_eq!(status.contact_attempts, 0);
    assert_eq!(status.state, MaintenanceState::TemporarilyUnreachable);
    assert!(status.cause.as_ref().unwrap().contains("no permitted"));
    assert!(status.node.members.len() == 1 && status.neighbors.is_empty());
    node.close().await;
    relay.shutdown().await.unwrap();
    eprintln!(
        "OBSERVED active_budget=true disabled_signaling_dials=0 forbidden_data_dials=0 UDP_packets=0 waiting_retains_membership=true"
    );
}

#[tokio::test]
async fn stale_saved_contact_yields_to_a_new_hint_and_recovers_an_unknown_member() {
    use miocube_native::network_maintenance::MaintenanceState;
    let dir = tempfile::tempdir().unwrap();
    let mut b = NativeNetwork::create(dir.path().join("b")).await.unwrap();
    let a = join(&mut b, &dir.path().join("a")).await;
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        config.maintenance.contact_timeout_ms = 500;
        node.save_resource_configuration(&config).unwrap();
    }
    let b = b.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(b.addr()).await.unwrap();
    wait_neighbors(&a, 1).await;
    a.close().await;
    b.close().await;
    let mut b = NativeNetwork::open(dir.path().join("b")).await.unwrap();
    let c = join(&mut b, &dir.path().join("c")).await;
    let c_id = c.status().node_id;
    b.close().await;
    let a = NativeNetwork::open(dir.path().join("a")).await.unwrap();
    assert!(!a.status().members.iter().any(|(id, _)| *id == c_id));
    configure(&a, None);
    let mut config = a.resource_configuration().unwrap();
    config.udp_direct_disabled = false;
    a.save_resource_configuration(&config).unwrap();
    configure(&c, None);
    let c = c.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let c_priority = c.business_activity();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = a.maintenance_status();
            if status.contact_attempts > 0
                && status.state == MaintenanceState::TemporarilyUnreachable
            {
                assert!(status.cause.is_some());
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the saved direct contact fails cleanly before the new hint");
    a.offer_contact(c.addr()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(16), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == c_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the unavailable saved route yields to a newly offered direct hint");
    let status = a.maintenance_status();
    assert!(status.contact_attempts >= 2);
    assert_eq!(status.last_sync.as_ref().unwrap().source, c.endpoint().id());
    assert!(status.last_sync.as_ref().unwrap().complete());
    drop(c_priority);
    a.close().await;
    c.close().await;
    eprintln!(
        "OBSERVED saved_contact_unavailable=true new_hint_accepted=true unknown_source_verified_and_saved=true"
    );
}

#[tokio::test]
async fn expired_first_replica_does_not_publish_a_successful_maintenance_contact() {
    use miocube_native::{
        admission_gate::ProtocolScope, network_maintenance::MaintenanceStatus,
        offline_replica::REPLICA_ALPN,
    };
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    struct HeldFirstReplica {
        node: Arc<NativeNetwork>,
        accepted: mpsc::UnboundedSender<(usize, oneshot::Sender<()>)>,
    }

    impl std::fmt::Debug for HeldFirstReplica {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("HeldFirstReplica")
        }
    }

    impl iroh::protocol::ProtocolHandler for HeldFirstReplica {
        async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
            let (release, held) = oneshot::channel();
            if self
                .accepted
                .send((connection.stable_id(), release))
                .is_err()
                || held.await.is_err()
            {
                return Ok(());
            }
            // This still executes the real Replica exchange. For the expired
            // attempt it cannot make a late acknowledgement count as success.
            while self.node.serve_replica(&connection).await.is_ok() {}
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut receiver = join(&mut admin, &dir.path().join("receiver")).await;
    let provider = join(&mut admin, &dir.path().join("provider")).await;
    for record in admin.management_history().await.unwrap() {
        receiver
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    admin.close().await;
    for node in [&receiver, &provider] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        config.maintenance.contact_timeout_ms = 1000;
        config.maintenance.standby_member_limit = Some(0);
        node.save_resource_configuration(&config).unwrap();
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let resources = provider
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (accepted, mut attempts) = mpsc::unbounded_channel();
    let router = iroh::protocol::RestrictedRouter::builder(resources.endpoint().clone())
        .accept(
            REPLICA_ALPN,
            HeldFirstReplica {
                node: Arc::new(provider),
                accepted,
            },
        )
        .spawn();
    let receiver = receiver
        .maintain_network(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let mut status = receiver.watch_maintenance();
    receiver.offer_contact(resources.addr()).await.unwrap();
    let (first, release_expired) = timeout(Duration::from_secs(3), attempts.recv())
        .await
        .unwrap()
        .unwrap();
    let failed_attempts = {
        let failed = timeout(
            Duration::from_secs(2),
            status.wait_for(|status: &MaintenanceStatus| {
                status.cause.as_deref() == Some("replica transport failed or timed out")
            }),
        )
        .await
        .expect("Replica must respect the one-second contact deadline")
        .unwrap();
        assert!(failed.neighbors.is_empty());
        assert!(failed.last_sync.is_none());
        failed.contact_attempts
    };
    // If the router has already retired the handler, delivering the late
    // release is impossible, which also satisfies the original deadline.
    let _ = release_expired.send(());

    let (second, release_timely) = timeout(Duration::from_secs(5), attempts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first, second);
    assert!(receiver.maintenance_status().neighbors.is_empty());
    assert!(receiver.maintenance_status().last_sync.is_none());
    release_timely.send(()).unwrap();
    {
        let ready = timeout(
            Duration::from_secs(2),
            status.wait_for(|status| {
                status.neighbors.len() == 1
                    && status
                        .last_sync
                        .as_ref()
                        .is_some_and(|sync| sync.complete())
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ready.neighbors[0].id, resources.endpoint().id());
        assert_eq!(
            ready.last_sync.as_ref().unwrap().source,
            resources.endpoint().id()
        );
        assert!(ready.contact_attempts > failed_attempts);
    }

    receiver.close().await;
    router.shutdown().await.unwrap();
    resources.close().await;
}

#[tokio::test]
async fn starting_business_does_not_abort_an_already_admitted_sync_exchange() {
    use miocube_native::{admission_gate::ProtocolScope, offline_replica::REPLICA_ALPN};
    struct HeldReplica {
        node: Arc<NativeNetwork>,
        accepted: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        completed: Arc<tokio::sync::Notify>,
    }
    impl std::fmt::Debug for HeldReplica {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("HeldReplica")
        }
    }
    impl iroh::protocol::ProtocolHandler for HeldReplica {
        async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
            self.accepted.notify_one();
            self.release.notified().await;
            let result = self.node.serve_replica(&connection).await;
            if result.is_ok() {
                self.completed.notify_one();
            }
            while connection.close_reason().is_none() {
                if self.node.serve_replica(&connection).await.is_err() {
                    break;
                }
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut a = join(&mut admin, &dir.path().join("a")).await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    for record in admin.management_history().await.unwrap() {
        a.ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    admin.close().await;
    for node in [&a, &c] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        node.save_resource_configuration(&config).unwrap();
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let resources = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let accepted = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let router = iroh::protocol::RestrictedRouter::builder(resources.endpoint().clone())
        .accept(
            REPLICA_ALPN,
            HeldReplica {
                node: Arc::new(c),
                accepted: accepted.clone(),
                release: release.clone(),
                completed: completed.clone(),
            },
        )
        .spawn();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(resources.addr()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), accepted.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let activity = a.business_activity();
    tokio::time::sleep(Duration::from_millis(100)).await;
    release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(3), completed.notified())
        .await
        .is_ok();
    drop(activity);
    a.close().await;
    router.shutdown().await.unwrap();
    resources.close().await;
    assert!(
        finished,
        "business priority must stop new exploration while allowing the already admitted bounded LogSync exchange to finish"
    );
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn a_full_neighbor_budget_still_explores_a_new_source_without_requiring_full_mesh() {
    use miocube_native::{
        admission_gate::ProtocolScope, management_store::ManagementRecord,
        offline_replica::REPLICA_ALPN,
    };
    struct FrozenSource {
        node: Arc<NativeNetwork>,
        records: Vec<ManagementRecord>,
    }
    impl std::fmt::Debug for FrozenSource {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("FrozenSource")
        }
    }
    impl iroh::protocol::ProtocolHandler for FrozenSource {
        async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
            while connection.close_reason().is_none() {
                if self
                    .node
                    .serve_replica_fixture(&connection, &self.records)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut b = NativeNetwork::create(dir.path().join("b")).await.unwrap();
    let mut a = join(&mut b, &dir.path().join("a")).await;
    let mut c = join(&mut b, &dir.path().join("c")).await;
    let frozen = b.management_history().await.unwrap();
    for record in &frozen {
        a.ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    let d = join(&mut b, &dir.path().join("d")).await;
    let d_id = d.status().node_id;
    d.close().await;
    for record in b.management_history().await.unwrap() {
        c.ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    for node in [&a, &b, &c] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        node.save_resource_configuration(&config).unwrap();
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let b_resources = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let b_router = iroh::protocol::RestrictedRouter::builder(b_resources.endpoint().clone())
        .accept(
            REPLICA_ALPN,
            FrozenSource {
                node: Arc::new(b),
                records: frozen,
            },
        )
        .spawn();
    let c = c.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(b_resources.addr()).await.unwrap();
    wait_neighbors(&a, 1).await;
    let original = a.maintenance_status().neighbors[0].stable_id;
    assert!(!a.node_status().members.iter().any(|(id, _)| *id == d_id));
    a.offer_contact(c.addr()).await.unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if a.node_status().members.iter().any(|(id, _)| *id == d_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_ok();
    let status = a.maintenance_status();
    a.close().await;
    c.close().await;
    b_router.shutdown().await.unwrap();
    b_resources.close().await;
    assert!(
        recovered,
        "a full permanent neighbor view still samples a newly reachable source for better state coverage"
    );
    assert_eq!(status.neighbors.len(), 1);
    assert_eq!(status.neighbors[0].stable_id, original);
}

#[tokio::test]
async fn repeated_authenticated_replica_failures_increment_backoff_and_leave_connected_state() {
    use miocube_native::{
        admission_gate::ProtocolScope, network_maintenance::MaintenanceState,
        offline_replica::REPLICA_ALPN,
    };
    struct FailingReplica {
        node: Arc<NativeNetwork>,
        accepted: Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
        failed: Arc<std::sync::atomic::AtomicBool>,
    }
    impl std::fmt::Debug for FailingReplica {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("FailingReplica")
        }
    }
    impl iroh::protocol::ProtocolHandler for FailingReplica {
        async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
            self.accepted
                .lock()
                .unwrap()
                .push(std::time::Instant::now());
            loop {
                if !self.failed.load(std::sync::atomic::Ordering::Acquire) {
                    if self.node.serve_replica(&connection).await.is_err() {
                        break;
                    }
                    self.failed
                        .store(true, std::sync::atomic::Ordering::Release);
                } else {
                    let Ok((mut send, mut recv)) = connection.accept_bi().await else {
                        break;
                    };
                    let mut request = [0; 4];
                    if recv.read_exact(&mut request).await.is_err() {
                        break;
                    }
                    assert_eq!(&request, b"REPL");
                    // A real authenticated peer sends an invalid manifest, not
                    // a mocked success or a failed TLS handshake.
                    if send.write_all(&[0, 0, 0, 1, 0xff]).await.is_err() {
                        break;
                    }
                    let _ = connection.closed().await;
                    break;
                }
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut admin = NativeNetwork::create(dir.path().join("admin"))
        .await
        .unwrap();
    let mut a = join(&mut admin, &dir.path().join("a")).await;
    let c = join(&mut admin, &dir.path().join("c")).await;
    for record in admin.management_history().await.unwrap() {
        a.ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    admin.close().await;
    for node in [&a, &c] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(Vec::new());
        config.maintenance.exploration_interval_ms = 250;
        node.save_resource_configuration(&config).unwrap();
        node.admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    }
    let accepted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resources = c
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let router = iroh::protocol::RestrictedRouter::builder(resources.endpoint().clone())
        .accept(
            REPLICA_ALPN,
            FailingReplica {
                node: Arc::new(c),
                accepted: accepted.clone(),
                failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        )
        .spawn();
    let a = a.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    a.offer_contact(resources.addr()).await.unwrap();
    wait_neighbors(&a, 1).await; // The source succeeds once, then fails LogSync.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if a.maintenance_status().neighbors.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let no_stale_connected = a.maintenance_status().state != MaintenanceState::Connected;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let times = accepted.lock().unwrap().clone();
    let gaps = times
        .windows(2)
        .map(|window| window[1].duration_since(window[0]))
        .collect::<Vec<_>>();
    a.close().await;
    router.shutdown().await.unwrap();
    resources.close().await;
    eprintln!(
        "OBSERVED authenticated_failed_replica_gaps_ms={:?} stale_connected={}",
        gaps.iter().map(Duration::as_millis).collect::<Vec<_>>(),
        !no_stale_connected
    );
    assert!(
        no_stale_connected,
        "the final failed neighbor must report waiting rather than Connected"
    );
    assert!(
        gaps.len() >= 2 && gaps[1] > gaps[0] + Duration::from_millis(500),
        "successful TLS followed by failed LogSync must not reset consecutive failure backoff"
    );
}

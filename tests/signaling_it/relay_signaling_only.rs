//! Integration tests for iroh-relay auth_token hot-reload, physical isolation
//! of signaling-only relays (0 application data bytes), and ordered
//! `PreferredPeer` relay priority (Wave 1 W2).

use std::{
    io,
    net::Ipv4Addr,
    sync::Arc,
    time::Duration,
};

use futures_util::StreamExt;
use iroh::{
    Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey, TransportAddr, Watcher,
    endpoint::{
        ControlConfirmation, ControlConnection, MemberDialOptions, MemberFusionAdmission,
        MemberFusionEndpoint, RelayResourcePolicy, RelayResourceUse, presets,
        transports::PathSelectionContext,
    },
};
use iroh_relay::{
    RelayConfig, RelayMap,
    server::{
        Access, AccessControl, CertConfig, ClientRequest, RelayConfig as RelayServerConfig,
        RelayUrls, Server, ServerConfig, TlsConfig,
    },
    tls::CaTlsConfig,
};
use miocube_core::{
    path_selection::{PathSelectionPolicy, RelayPriorityEntry, RelayPriorityPolicy},
    shared_member_relay::{MemberRelay, relay_address, sort_member_relay_peers},
};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

const TEST_BUDGET: Duration = Duration::from_secs(10);
const SIGNALING_ONLY_ALPN: &[u8] = b"miocube/relay-signaling-only-test/1";

#[derive(Debug)]
struct TokenAccess {
    expected_token: &'static str,
    denial_reason: &'static str,
}

impl AccessControl for TokenAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        if request.auth_token().as_deref() == Some(self.expected_token) {
            Access::Allow
        } else {
            Access::Deny {
                reason: Some(self.denial_reason.to_string()),
            }
        }
    }
}

async fn spawn_authenticated_relay(
    expected_token: &'static str,
    denial_reason: &'static str,
) -> (RelayUrl, Server) {
    let (_certs, server_config) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let https_listener =
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind HTTPS listener");
    let tls = TlsConfig::from_https_listener(https_listener, CertConfig::Manual { server_config })
        .expect("local TLS address");
    let advertised = format!("https://{}", tls.https_bind_addr);

    let mut relay = RelayServerConfig::new((Ipv4Addr::LOCALHOST, 0));
    relay.tls = Some(tls);
    relay.key_cache_capacity = Some(1024);
    relay.access = Arc::new(TokenAccess {
        expected_token,
        denial_reason,
    });
    relay.relay_urls =
        Some(RelayUrls::new([advertised.parse().expect("valid URL")]).expect("supported URL"));

    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await.expect("spawn auth relay");
    let url: RelayUrl = format!("https://{}", server.https_addr().expect("https addr"))
        .parse()
        .expect("parse relay url");
    (url, server)
}

async fn spawn_plain_relay() -> (RelayUrl, Server) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayServerConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("spawn plain relay");
    let url = server.http_url().expect("relay http url");
    (url, server)
}

#[derive(Debug)]
struct SignalingOnlyAdmission {
    ip_enabled: bool,
}

impl MemberFusionAdmission for SignalingOnlyAdmission {
    async fn authorize(&self, _connection: &ControlConnection) -> io::Result<ControlConfirmation> {
        Ok(ControlConfirmation::new(async { Ok(()) }))
    }

    fn is_current(&self, _connection: &ControlConnection) -> bool {
        true
    }

    fn permits_data_path(&self, remote: &TransportAddr) -> bool {
        self.ip_enabled && matches!(remote, TransportAddr::Ip(_))
    }

    fn ip_data_enabled(&self) -> bool {
        self.ip_enabled
    }
}

async fn bind_signaling_only_member(
    relay_url: RelayUrl,
    ip_enabled: bool,
    admission_timeout: Duration,
) -> MemberFusionEndpoint {
    let relay_map = RelayMap::from_iter([relay_url.clone()]);
    let mut builder = Endpoint::builder(presets::Minimal).clear_ip_transports();
    if ip_enabled {
        builder = builder
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback udp");
    }
    builder
        .relay_mode(RelayMode::Custom(relay_map))
        .relay_resource_policy(RelayResourcePolicy::new(move |url, usage| {
            *url == relay_url && usage == RelayResourceUse::Signaling
        }))
        .member_fusion(SIGNALING_ONLY_ALPN, SignalingOnlyAdmission { ip_enabled })
        .admission_timeout(admission_timeout)
        .bind(Duration::from_secs(30))
        .await
        .expect("bind signaling-only member endpoint")
}

/// (a) Relay `auth_token` accept vs `AuthDenied` status + live hot-reload from
/// bad token to good token without recreating `Endpoint`, verified for BOTH the
/// Home relay and a Non-Home relay via `Endpoint::relay_statuses()`.
#[tokio::test]
async fn relay_auth_token_hot_reload_and_non_home_auth_denied_status() {
    const TOKEN_A: &str = "good-token-alpha";
    const DENY_A: &str = "alpha token rejected";
    const TOKEN_B: &str = "good-token-beta";
    const DENY_B: &str = "beta token rejected";

    let (relay_a, _server_a) = spawn_authenticated_relay(TOKEN_A, DENY_A).await;
    let (relay_b, _server_b) = spawn_authenticated_relay(TOKEN_B, DENY_B).await;

    // Configure home relay A with a bad token and pin observation to relay A so
    // relay A is deterministically the Home relay throughout the test.
    let initial_map = RelayMap::from_iter([
        RelayConfig::new(relay_a.clone(), None).with_auth_token("wrong-token-a"),
    ]);
    let relay_a_obs = relay_a.clone();
    let endpoint = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::Custom(initial_map))
        .observation_servers(RelayMap::from_iter([relay_a.clone()]))
        .relay_resource_policy(RelayResourcePolicy::new(move |url, usage| match usage {
            RelayResourceUse::Observation => *url == relay_a_obs,
            _ => true,
        }))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .bind()
        .await
        .expect("bind endpoint");

    // 1. Observe AuthDenied on the home relay via `relay_statuses()`.
    let mut statuses = endpoint.relay_statuses().stream();
    timeout(TEST_BUDGET, async {
        while let Some(map) = statuses.next().await {
            if let Some(status) = map.get(&relay_a)
                && status.auth_denied_reason() == Some(DENY_A)
            {
                return;
            }
        }
        panic!("relay_statuses stream ended before home AuthDenied");
    })
    .await
    .expect("timed out waiting for home relay AuthDenied");

    // 2. Live hot-reload relay A to the valid token WITHOUT recreating Endpoint.
    let prev = endpoint
        .insert_relay(
            relay_a.clone(),
            Arc::new(RelayConfig::new(relay_a.clone(), None).with_auth_token(TOKEN_A)),
        )
        .await;
    assert!(
        prev.is_some(),
        "hot-reload should replace existing relay config"
    );

    timeout(TEST_BUDGET, async {
        while let Some(map) = statuses.next().await {
            if let Some(status) = map.get(&relay_a)
                && status.is_connected()
                && status.auth_denied_reason().is_none()
            {
                return;
            }
        }
        panic!("relay_statuses stream ended before home relay connected");
    })
    .await
    .expect("timed out waiting for home relay hot-reload recovery");
    timeout(TEST_BUDGET, endpoint.online())
        .await
        .expect("endpoint should be online after home auth_token hot-reload");

    // 3. Insert non-home relay B with a bad token, then trigger its activation
    //    by dialing a peer routed via relay B while relay A stays Home.
    assert!(
        endpoint
            .insert_relay(
                relay_b.clone(),
                Arc::new(RelayConfig::new(relay_b.clone(), None).with_auth_token("wrong-token-b")),
            )
            .await
            .is_none()
    );
    let dummy_peer = SecretKey::generate().public();
    let probe_ep = endpoint.clone();
    let probe_b = relay_b.clone();
    let probe_task = tokio::spawn(async move {
        let target = EndpointAddr::new(dummy_peer).with_relay_url(probe_b);
        let _ = probe_ep.connect(target, b"miocube/non-home-probe/1").await;
    });

    timeout(TEST_BUDGET, async {
        while let Some(map) = statuses.next().await {
            if let Some(status_b) = map.get(&relay_b)
                && status_b.auth_denied_reason() == Some(DENY_B)
            {
                assert!(
                    map.get(&relay_a).is_some_and(|s| s.is_connected()),
                    "home relay A should remain connected while non-home relay B reports AuthDenied"
                );
                let home = endpoint.home_relay_status().get();
                assert!(
                    home.iter().any(|s| s.url() == &relay_a && s.is_connected()),
                    "relay A must remain the active home relay"
                );
                assert!(
                    home.iter().all(|s| s.url() != &relay_b),
                    "relay B must be reported via relay_statuses() as a non-home relay"
                );
                return;
            }
        }
        panic!("relay_statuses stream ended before non-home AuthDenied");
    })
    .await
    .expect("timed out waiting for non-home relay AuthDenied");

    // 4. Live hot-reload non-home relay B to the valid token WITHOUT recreating Endpoint.
    endpoint
        .insert_relay(
            relay_b.clone(),
            Arc::new(RelayConfig::new(relay_b.clone(), None).with_auth_token(TOKEN_B)),
        )
        .await;

    timeout(TEST_BUDGET, async {
        while let Some(map) = statuses.next().await {
            if let Some(status_b) = map.get(&relay_b)
                && status_b.is_connected()
                && status_b.auth_denied_reason().is_none()
            {
                return;
            }
        }
        panic!("relay_statuses stream ended before non-home relay connected");
    })
    .await
    .expect("timed out waiting for non-home relay hot-reload recovery");

    probe_task.abort();
    endpoint.close().await;
}

/// (b) A signaling-only `iroh-relay` (`!allows(DataRelay) && allows(Signaling)`)
/// stays connected to coordinate direct UDP hole-punching, retires the relay
/// path upon direct promotion, and carries **0** application stream bytes.
#[tokio::test]
async fn signaling_only_relay_coordinates_direct_udp_with_zero_application_bytes() {
    let (relay_url, relay_server) = spawn_plain_relay().await;
    let client = bind_signaling_only_member(relay_url.clone(), true, Duration::from_secs(6)).await;
    let server = bind_signaling_only_member(relay_url.clone(), true, Duration::from_secs(6)).await;

    timeout(TEST_BUDGET, async {
        tokio::join!(client.online(), server.online());
    })
    .await
    .expect("signaling-only endpoints should come online");

    // Dial ONLY via the signaling-only relay URL (no direct IP hints provided).
    let target =
        EndpointAddr::new(server.id()).with_addrs([TransportAddr::Relay(relay_url.clone())]);
    let deadline = Instant::now() + TEST_BUDGET;
    let cancel = CancellationToken::new();
    let (client_conn, server_conn) = timeout(TEST_BUDGET, async {
        tokio::try_join!(
            client.connect_with_routes_until(
                target,
                MemberDialOptions::default(),
                deadline,
                &cancel,
            ),
            async {
                server
                    .accept()
                    .await
                    .expect("server accept stream open")
                    .map_err(io::Error::other)
            },
        )
    })
    .await
    .expect("signaling-only direct promotion timed out")
    .expect("signaling-only relay should promote to direct UDP");

    // Wait briefly for the signaling-only relay path to be closed on both sides.
    timeout(Duration::from_secs(3), async {
        loop {
            let client_relay_closed = client_conn.paths().iter().all(|p| !p.is_relay());
            let server_relay_closed = server_conn.paths().iter().all(|p| !p.is_relay());
            if client_relay_closed && server_relay_closed {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("signaling-only relay path must be closed after direct UDP promotion");

    assert!(
        client_conn
            .paths()
            .iter()
            .any(|p| p.is_selected() && p.is_ip()),
        "client must select direct UDP path"
    );
    assert!(
        server_conn
            .paths()
            .iter()
            .any(|p| p.is_selected() && p.is_ip()),
        "server must select direct UDP path"
    );

    // Let any in-flight PATH_ABANDON control frame settle before snapshotting relay counters.
    sleep(Duration::from_millis(50)).await;
    let relay_sent_before = relay_server.metrics().server.bytes_sent.get();
    let relay_recv_before = relay_server.metrics().server.bytes_recv.get();

    // Transfer 256 KiB bidirectionally on an application stream.
    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_payload = payload.clone();
    let reply_payload: Vec<u8> = (0..(64 * 1024)).map(|i| ((i * 7) % 239) as u8).collect();
    let expected_reply = reply_payload.clone();

    timeout(TEST_BUDGET, async {
        tokio::join!(
            async {
                let mut stream = client_conn.open_bi().await.expect("open_bi");
                let (send, recv) = stream.streams();
                send.write_all(&payload).await.expect("write payload");
                send.finish().expect("finish client send");
                let got = recv
                    .read_to_end(expected_reply.len() + 64)
                    .await
                    .expect("read reply");
                assert_eq!(got, expected_reply);
            },
            async {
                let mut stream = server_conn.accept_bi().await.expect("accept_bi");
                let (send, recv) = stream.streams();
                let got = recv
                    .read_to_end(expected_payload.len() + 64)
                    .await
                    .expect("read payload");
                assert_eq!(got, expected_payload);
                send.write_all(&reply_payload).await.expect("write reply");
                send.finish().expect("finish server send");
                let _ = send.stopped().await;
            },
        );
    })
    .await
    .expect("application data exchange over promoted direct UDP timed out");

    // Verify 0 application bytes traversed the signaling-only relay.
    let relay_sent_after = relay_server.metrics().server.bytes_sent.get();
    let relay_recv_after = relay_server.metrics().server.bytes_recv.get();
    assert_eq!(
        relay_sent_after, relay_sent_before,
        "signaling-only relay must carry 0 application bytes (sent delta = {})",
        relay_sent_after - relay_sent_before
    );
    assert_eq!(
        relay_recv_after, relay_recv_before,
        "signaling-only relay must carry 0 application bytes (recv delta = {})",
        relay_recv_after - relay_recv_before
    );

    client_conn.connection().close(0u32.into(), b"done");
    server_conn.connection().close(0u32.into(), b"done");
    tokio::join!(client.close(), server.close());
}

/// (c) When direct UDP is blocked/disabled and no `DataRelay` is enabled, a
/// signaling-only `iroh-relay` refuses to release a data connection.
#[tokio::test]
async fn signaling_only_relay_refuses_data_connection_when_direct_udp_blocked() {
    let (relay_url, _relay_server) = spawn_plain_relay().await;
    let client = bind_signaling_only_member(relay_url.clone(), false, Duration::from_secs(3)).await;
    let server = bind_signaling_only_member(relay_url.clone(), false, Duration::from_secs(3)).await;

    timeout(TEST_BUDGET, async {
        tokio::join!(client.online(), server.online());
    })
    .await
    .expect("signaling-only endpoints should still register with signaling relay");

    let target =
        EndpointAddr::new(server.id()).with_addrs([TransportAddr::Relay(relay_url.clone())]);
    let deadline = Instant::now() + Duration::from_secs(3);
    let cancel = CancellationToken::new();

    let server_accept = tokio::spawn({
        let server = server.clone();
        async move { server.accept().await }
    });

    let dial_result = timeout(
        TEST_BUDGET,
        client.connect_with_routes_until(target, MemberDialOptions::default(), deadline, &cancel),
    )
    .await
    .expect("dial should complete within budget rather than hanging");

    assert!(
        dial_result.is_err(),
        "signaling-only relay must NOT admit a data connection without direct UDP or DataRelay"
    );

    // Ensure the server also never released an admitted MemberConnection.
    let server_got_conn = timeout(Duration::from_millis(250), server_accept).await;
    if let Ok(Ok(Some(Ok(_)))) = server_got_conn {
        panic!("server must not accept a data connection over a signaling-only relay");
    }

    tokio::join!(client.close(), server.close());
}

/// (d) Ordered `PreferredPeer` relay priority is respected in both candidate
/// ordering (`MemberRelay`) and runtime path selection (`PathSelectionPolicy`).
#[test]
fn ordered_preferred_peer_relay_priority_selection() {
    let peer_first = SecretKey::generate().public();
    let peer_second = SecretKey::generate().public();
    let peer_fallback = SecretKey::generate().public();
    let external_low: RelayUrl = "https://external-low.relay.example/".parse().unwrap();
    let external_top: RelayUrl = "https://external-top.relay.example/".parse().unwrap();

    // 1. MemberRelay stores deduplicated preferred peers in exact table order.
    let member_relay = MemberRelay::new_with_preferred_peers(true, vec![peer_first, peer_second]);
    assert_eq!(member_relay.preferred_peer_rank(peer_first), Some(0));
    assert_eq!(member_relay.preferred_peer_rank(peer_second), Some(1));
    assert_eq!(member_relay.preferred_peer_rank(peer_fallback), None);

    let mut peers = vec![peer_fallback, peer_second, peer_first];
    sort_member_relay_peers(&mut peers, &member_relay.preferred_peers());
    assert_eq!(peers, vec![peer_first, peer_second, peer_fallback]);

    // 2. PathSelectionPolicy enforces table order: peer_first > peer_second > external_low > fallback.
    let addr_first = TransportAddr::Custom(relay_address(peer_first, [1; 16]));
    let addr_second = TransportAddr::Custom(relay_address(peer_second, [2; 16]));
    let addr_fallback = TransportAddr::Custom(relay_address(peer_fallback, [3; 16]));
    let addr_external_low = TransportAddr::Relay(external_low.clone());
    let addr_external_top = TransportAddr::Relay(external_top.clone());

    let priority = RelayPriorityPolicy::from_ordered_relays([
        RelayPriorityEntry::PreferredPeer(peer_first),
        RelayPriorityEntry::PreferredPeer(peer_second),
        RelayPriorityEntry::ExternalRelay(external_low),
    ]);
    let selector = PathSelectionPolicy::default()
        .native_selector_with_relay_priority(false, priority)
        .expect("build selector with relay priority");

    // Prefer rank 0 (peer_first) even with higher RTT than fallback or lower-ranked external relay.
    assert_eq!(
        PathSelectionContext::test_observed_selection(
            selector.as_ref(),
            None,
            &[
                (addr_fallback.clone(), Some(Duration::from_millis(4))),
                (addr_external_low.clone(), Some(Duration::from_millis(8))),
                (addr_second.clone(), Some(Duration::from_millis(25))),
                (addr_first.clone(), Some(Duration::from_millis(70))),
            ],
        ),
        Some(3),
    );

    // Without peer_first, prefer rank 1 (peer_second) over rank 2 (external_low) and unranked fallback.
    assert_eq!(
        PathSelectionContext::test_observed_selection(
            selector.as_ref(),
            Some(0),
            &[
                (addr_fallback.clone(), Some(Duration::from_millis(4))),
                (addr_external_low.clone(), Some(Duration::from_millis(8))),
                (addr_second.clone(), Some(Duration::from_millis(65))),
            ],
        ),
        Some(2),
    );

    // If an external relay is explicitly placed above PreferredPeer in the table, honor that order.
    let external_first_policy = RelayPriorityPolicy::from_ordered_relays([
        RelayPriorityEntry::ExternalRelay(external_top),
        RelayPriorityEntry::PreferredPeer(peer_first),
    ]);
    let external_first_selector = PathSelectionPolicy::default()
        .native_selector_with_relay_priority(false, external_first_policy)
        .expect("build external-first selector");
    assert_eq!(
        PathSelectionContext::test_observed_selection(
            external_first_selector.as_ref(),
            None,
            &[
                (addr_first, Some(Duration::from_millis(6))),
                (addr_external_top, Some(Duration::from_millis(80))),
            ],
        ),
        Some(1),
    );
}

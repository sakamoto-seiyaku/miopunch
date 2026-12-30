//! Self-contained local integration tests for dual-IP HTTP/3 + HTTP/1.1 HTTPS observation,
//! RFC 7541 Huffman QPACK header decoding, Cone vs Symmetric NAT classification, and
//! encrypted-first early-stop with zero plaintext STUN fallback.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use iroh::endpoint::transports::CustomTransport;
use miocube_native::{
    https_observation::{
        ObservationAddressFamily, ObservedExternalAddr, ObservedTransport, OrderedObservationConfig,
        classify_observed_nat, decode_qpack_field_section, decode_quic_varint,
        encode_h3_headers_frame, observe_https_tcp_http1, observe_https_udp_h3,
        run_ordered_observation,
    },
    nat_selector::{MappingBehavior, NatType},
    tcp_transport::{TcpTransport, Traffic},
};
use miocube_types::network_policy::{ObservationRule, ObservationTransportKind};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;

const TEST_OBSERVER_HOST: &str = "observe.jasper1024.test";

struct TestCertBundle {
    cert_der: CertificateDer<'static>,
    key_der_bytes: Vec<u8>,
    client_tls: Arc<rustls::ClientConfig>,
}

fn generate_test_certs() -> TestCertBundle {
    let generated = rcgen::generate_simple_self_signed(vec![
        TEST_OBSERVER_HOST.to_owned(),
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "127.0.0.2".to_owned(),
    ])
    .expect("generate self-signed cert");
    let cert_der = generated.cert.der().clone();
    let key_der_bytes = generated.signing_key.serialize_der();

    let mut roots = RootCertStore::empty();
    roots.add(cert_der.clone()).expect("add test root cert");
    let client_tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("safe TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();

    TestCertBundle {
        cert_der,
        key_der_bytes,
        client_tls: Arc::new(client_tls),
    }
}

fn build_server_tls(bundle: &TestCertBundle, alpn: &[u8]) -> rustls::ServerConfig {
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("safe TLS versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![bundle.cert_der.clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bundle.key_der_bytes.clone())),
    )
    .expect("valid server cert");
    cfg.alpn_protocols = vec![alpn.to_vec()];
    cfg
}

struct MockH3Observer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    close_error_codes: Arc<Mutex<Vec<u64>>>,
    endpoint: noq::Endpoint,
    task: JoinHandle<()>,
}

impl MockH3Observer {
    fn spawn(
        bind_ip: Ipv4Addr,
        bundle: &TestCertBundle,
        use_huffman: bool,
        override_observed: Option<SocketAddr>,
        protocol_header: &'static str,
    ) -> Self {
        let server_tls = build_server_tls(bundle, b"h3");
        let quic_server = noq::crypto::rustls::QuicServerConfig::try_from(server_tls)
            .expect("quic server config");
        let server_cfg = noq::ServerConfig::with_crypto(Arc::new(quic_server));
        let endpoint = noq::Endpoint::server(server_cfg, SocketAddr::from((bind_ip, 0)))
            .expect("bind mock H3 server");
        let addr = endpoint.local_addr().expect("mock H3 local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen_paths = Arc::new(Mutex::new(Vec::new()));
        let close_error_codes = Arc::new(Mutex::new(Vec::new()));
        let hits_bg = hits.clone();
        let paths_bg = seen_paths.clone();
        let close_codes_bg = close_error_codes.clone();
        let ep_bg = endpoint.clone();

        let task = tokio::spawn(async move {
            while let Some(incoming) = ep_bg.accept().await {
                let hits = hits_bg.clone();
                let paths = paths_bg.clone();
                let close_codes = close_codes_bg.clone();
                tokio::spawn(async move {
                    let peer = incoming.remote_address();
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    // Send a minimal HTTP/3 server control stream (type 0x00 + empty SETTINGS).
                    if let Ok(mut ctrl) = conn.open_uni().await {
                        let _ = ctrl.write_all(&[0x00, 0x04, 0x00]).await;
                    }
                    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                        return;
                    };
                    let Ok(req_bytes) = recv.read_to_end(16 * 1024).await else {
                        return;
                    };
                    // Validate that the client sent a valid HTTP/3 HEADERS frame (0x01) for GET.
                    if let Ok(Some((0x01, type_len))) = decode_quic_varint(&req_bytes)
                        && let Ok(Some((frame_len, len_len))) =
                            decode_quic_varint(&req_bytes[type_len..])
                    {
                        let start = type_len + len_len;
                        let end = start + (frame_len as usize);
                        if end <= req_bytes.len()
                            && let Ok(headers) = decode_qpack_field_section(&req_bytes[start..end])
                        {
                            let has_get = headers
                                .iter()
                                .any(|(k, v)| k == ":method" && v == "GET");
                            let has_https = headers
                                .iter()
                                .any(|(k, v)| k == ":scheme" && v == "https");
                            if !has_get || !has_https {
                                return;
                            }
                            if let Some((_, path)) = headers.iter().find(|(k, _)| k == ":path") {
                                paths.lock().unwrap().push(path.clone());
                            }
                        }
                    }

                    hits.fetch_add(1, Ordering::SeqCst);
                    let reported = override_observed.unwrap_or(peer);
                    let ip_str = reported.ip().to_string();
                    let port_str = reported.port().to_string();
                    let response_frame = encode_h3_headers_frame(
                        &[
                            (":status", "200"),
                            ("server", "miocube-mock-h3"),
                            ("x-observed-ip", &ip_str),
                            ("x-observed-port", &port_str),
                            ("x-observed-protocol", protocol_header),
                        ],
                        use_huffman,
                    );
                    let _ = send.write_all(&response_frame).await;
                    let _ = send.finish();
                    // Keep the connection alive briefly until the client receives the response and closes.
                    if let Ok(noq::ConnectionError::ApplicationClosed(frame)) =
                        tokio::time::timeout(Duration::from_secs(2), conn.closed()).await
                    {
                        close_codes
                            .lock()
                            .unwrap()
                            .push(frame.error_code.into_inner());
                    }
                });
            }
        });

        Self {
            addr,
            hits,
            seen_paths,
            close_error_codes,
            endpoint,
            task,
        }
    }

    fn shutdown(self) {
        self.endpoint.close(0u32.into(), b"test shutdown");
        self.task.abort();
    }
}

struct MockHttp1Observer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl MockHttp1Observer {
    async fn spawn(
        bind_ip: Ipv4Addr,
        bundle: &TestCertBundle,
        override_observed: Option<SocketAddr>,
    ) -> Self {
        let listener = TcpListener::bind(SocketAddr::from((bind_ip, 0)))
            .await
            .expect("bind mock HTTP/1.1 listener");
        let addr = listener.local_addr().expect("mock HTTP/1.1 local_addr");
        let acceptor = TlsAcceptor::from(Arc::new(build_server_tls(bundle, b"http/1.1")));
        let hits = Arc::new(AtomicUsize::new(0));
        let seen_paths = Arc::new(Mutex::new(Vec::new()));
        let hits_bg = hits.clone();
        let paths_bg = seen_paths.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, peer)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let hits = hits_bg.clone();
                let paths = paths_bg.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = tls.read(&mut req_buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    if !req.starts_with("GET ") {
                        return;
                    }
                    if let Some(first_line) = req.lines().next()
                        && let Some(path) = first_line.split_whitespace().nth(1)
                    {
                        paths.lock().unwrap().push(path.to_owned());
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let reported = override_observed.unwrap_or(peer);
                    // Deliberately use mixed header casing to verify case-insensitive parsing.
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nx-ObSeRvEd-Ip: {}\r\nX-OBSERVED-PORT: {}\r\nX-Observed-Protocol: HTTP/1.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        reported.ip(),
                        reported.port()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        Self {
            addr,
            hits,
            seen_paths,
            task,
        }
    }

    fn shutdown(self) {
        self.task.abort();
    }
}

struct MockStunObserver {
    addr: SocketAddr,
    packets: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockStunObserver {
    async fn spawn(bind_ip: Ipv4Addr, override_observed: Option<SocketAddr>) -> Self {
        let socket = UdpSocket::bind(SocketAddr::from((bind_ip, 0)))
            .await
            .expect("bind mock STUN socket");
        let addr = socket.local_addr().expect("mock STUN local_addr");
        let packets = Arc::new(AtomicUsize::new(0));
        let packets_bg = packets.clone();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
                packets_bg.fetch_add(1, Ordering::SeqCst);
                if len < 20 || buf[0..2] != [0x00, 0x01] || buf[4..8] != [0x21, 0x12, 0xa4, 0x42] {
                    continue;
                }
                let reported = match override_observed.unwrap_or(peer) {
                    SocketAddr::V4(v4) => v4,
                    SocketAddr::V6(_) => continue,
                };
                let mut resp = Vec::with_capacity(32);
                resp.extend_from_slice(&[0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42]);
                resp.extend_from_slice(&buf[8..20]);
                // XOR-MAPPED-ADDRESS (0x0020), len 8
                resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
                resp.extend_from_slice(&(reported.port() ^ 0x2112).to_be_bytes());
                let xip = u32::from(*reported.ip()) ^ 0x2112_a442;
                resp.extend_from_slice(&xip.to_be_bytes());
                let _ = socket.send_to(&resp, peer).await;
            }
        });

        Self {
            addr,
            packets,
            task,
        }
    }

    fn shutdown(self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn http3_dual_anycast_ip_cone_and_symmetric_nat_classification() {
    let bundle = generate_test_certs();

    // 1) Caller-supplied UdpSocket direct H3 observation (plain + Huffman headers)
    let plain_echo = MockH3Observer::spawn(Ipv4Addr::new(127, 0, 0, 1), &bundle, false, None, "HTTP/3");
    let huffman_echo = MockH3Observer::spawn(Ipv4Addr::new(127, 0, 0, 2), &bundle, true, None, "h3");

    let caller_sock = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind caller udp");
    let caller_local = caller_sock.local_addr().expect("caller local_addr");
    let direct_plain = observe_https_udp_h3(
        plain_echo.addr,
        TEST_OBSERVER_HOST,
        "/",
        Some(caller_sock),
        Some(bundle.client_tls.clone()),
        Duration::from_secs(5),
    )
    .await
    .expect("plain H3 observation succeeds");
    assert_eq!(direct_plain.remote_observer, plain_echo.addr);
    assert_eq!(direct_plain.observed_addr, caller_local);
    assert_eq!(direct_plain.protocol, ObservedTransport::UdpHttp3);

    let direct_huffman = observe_https_udp_h3(
        huffman_echo.addr,
        TEST_OBSERVER_HOST,
        "/observe",
        None,
        Some(bundle.client_tls.clone()),
        Duration::from_secs(5),
    )
    .await
    .expect("Huffman H3 observation succeeds");
    assert_eq!(direct_huffman.remote_observer, huffman_echo.addr);
    assert_eq!(direct_huffman.protocol, ObservedTransport::UdpHttp3);
    assert_ne!(direct_huffman.observed_addr.port(), 0);
    assert_eq!(plain_echo.hits.load(Ordering::SeqCst), 1);
    assert_eq!(huffman_echo.hits.load(Ordering::SeqCst), 1);
    plain_echo.shutdown();
    huffman_echo.shutdown();

    // 2) Dual-IP Cone NAT classification (127.0.0.1 plain + 127.0.0.2 Huffman -> same mapping)
    let cone_mapped: SocketAddr = "203.0.113.10:50000".parse().unwrap();
    let cone_1 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        false,
        Some(cone_mapped),
        "HTTP/3",
    );
    let cone_2 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 2),
        &bundle,
        true,
        Some(cone_mapped),
        "h3",
    );
    let (cone_addr_1, cone_addr_2) = (cone_1.addr, cone_2.addr);
    let cone_cfg = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |host, _port, _family| {
            Box::pin(async move {
                assert_eq!(host, TEST_OBSERVER_HOST);
                Ok(vec![cone_addr_1, cone_addr_2])
            })
        })),
        ..OrderedObservationConfig::default()
    };
    let rules = vec![ObservationRule {
        kind: ObservationTransportKind::HttpsObserve,
        url: format!("https://{TEST_OBSERVER_HOST}"),
        enabled: true,
    }];
    let cone_res = run_ordered_observation(&rules, &cone_cfg)
        .await
        .expect("cone H3 run succeeds");
    assert_eq!(cone_res.samples.len(), 2);
    assert!(cone_res.stopped_early);
    let cone_feature = classify_observed_nat(&cone_res.samples, &[]).expect("classify cone NAT");
    assert_eq!(cone_feature.nat_type, NatType::Easy);
    assert_eq!(cone_feature.behavior, MappingBehavior::NoChange);
    cone_1.shutdown();
    cone_2.shutdown();

    // 3) Dual-IP Symmetric NAT classification (127.0.0.1 plain + 127.0.0.2 Huffman -> port delta +3)
    let sym_1 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        false,
        Some("203.0.113.10:50000".parse().unwrap()),
        "HTTP/3",
    );
    let sym_2 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 2),
        &bundle,
        true,
        Some("203.0.113.10:50003".parse().unwrap()),
        "HTTP/3",
    );
    let (sym_addr_1, sym_addr_2) = (sym_1.addr, sym_2.addr);
    let sym_cfg = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |_host, _port, _family| {
            Box::pin(async move { Ok(vec![sym_addr_1, sym_addr_2]) })
        })),
        ..OrderedObservationConfig::default()
    };
    let sym_res = run_ordered_observation(&rules, &sym_cfg)
        .await
        .expect("symmetric H3 run succeeds");
    assert_eq!(sym_res.samples.len(), 2);
    let sym_feature =
        classify_observed_nat(&sym_res.samples, &[]).expect("classify symmetric NAT");
    assert_eq!(sym_feature.nat_type, NatType::Hard);
    assert_eq!(sym_feature.behavior, MappingBehavior::PortChanged);
    assert_eq!(sym_feature.ports_difference, 3);
    assert!(sym_feature.regular_ports_change);
    sym_1.shutdown();
    sym_2.shutdown();
}

#[tokio::test]
async fn http1_tcp_dual_ip_observation_and_case_insensitive_headers() {
    let bundle = generate_test_certs();
    let srv_1 = MockHttp1Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        Some("198.51.100.7:42000".parse().unwrap()),
    )
    .await;
    let srv_2 = MockHttp1Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 2),
        &bundle,
        Some("198.51.100.7:42002".parse().unwrap()),
    )
    .await;

    // Direct TCP HTTP/1.1 probe with explicit local bind reuseaddr/reuseport.
    let direct = observe_https_tcp_http1(
        srv_1.addr,
        TEST_OBSERVER_HOST,
        "/ip",
        Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        Some(bundle.client_tls.clone()),
        Duration::from_secs(5),
    )
    .await
    .expect("HTTP/1.1 direct probe succeeds");
    assert_eq!(direct.remote_observer, srv_1.addr);
    assert_eq!(
        direct.observed_addr,
        "198.51.100.7:42000".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(direct.protocol, ObservedTransport::TcpHttp1);

    let (addr_1, addr_2) = (srv_1.addr, srv_2.addr);
    let rules = vec![ObservationRule {
        kind: ObservationTransportKind::HttpsObserve,
        url: format!("https://{TEST_OBSERVER_HOST}"),
        enabled: true,
    }];
    let cfg = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: false,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |_host, _port, _family| {
            Box::pin(async move { Ok(vec![addr_1, addr_2]) })
        })),
        ..OrderedObservationConfig::default()
    };
    let result = run_ordered_observation(&rules, &cfg)
        .await
        .expect("HTTP/1.1 ordered run succeeds");
    assert_eq!(result.samples.len(), 2);
    assert!(result.stopped_early);
    assert_eq!(
        result.samples[0].remote_observer.ip(),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
    );
    assert_eq!(
        result.samples[1].remote_observer.ip(),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))
    );
    let nat = classify_observed_nat(&result.samples, &[]).expect("TCP NAT classified");
    assert_eq!(nat.nat_type, NatType::Hard);
    assert_eq!(nat.ports_difference, 2);
    assert!(srv_1.hits.load(Ordering::SeqCst) >= 2);
    assert_eq!(srv_2.hits.load(Ordering::SeqCst), 1);

    srv_1.shutdown();
    srv_2.shutdown();
}

#[tokio::test]
async fn ordered_runner_stops_early_with_zero_stun_packets_and_falls_back_on_failure() {
    let bundle = generate_test_certs();

    let h3_1 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        false,
        Some("203.0.113.55:44000".parse().unwrap()),
        "HTTP/3",
    );
    let h3_2 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 2),
        &bundle,
        true,
        Some("203.0.113.55:44000".parse().unwrap()),
        "h3",
    );
    let stun_1 =
        MockStunObserver::spawn(Ipv4Addr::new(127, 0, 0, 1), Some("203.0.113.55:44100".parse().unwrap()))
            .await;
    let stun_2 =
        MockStunObserver::spawn(Ipv4Addr::new(127, 0, 0, 2), Some("203.0.113.55:44100".parse().unwrap()))
            .await;

    let qad_calls = Arc::new(AtomicUsize::new(0));
    let rules = vec![
        ObservationRule {
            kind: ObservationTransportKind::HttpsObserve,
            url: format!("https://{TEST_OBSERVER_HOST}"),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::IrohQad,
            url: "https://relay.qad.test".to_owned(),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://stun.fallback.test:3478".to_owned(),
            enabled: true,
        },
    ];

    // Phase 1: Priority #1 HTTPS Observation succeeds across 2 distinct loopback IPs.
    // Priority #2 QAD and Priority #3 plaintext STUN MUST receive 0 probes / 0 packets!
    let (h3_addr_1, h3_addr_2) = (h3_1.addr, h3_2.addr);
    let (stun_addr_1, stun_addr_2) = (stun_1.addr, stun_2.addr);
    let qad_counter = qad_calls.clone();
    let cfg_encrypted_first = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |host, _port, _family| {
            Box::pin(async move {
                if host == TEST_OBSERVER_HOST {
                    Ok(vec![h3_addr_1, h3_addr_2])
                } else if host == "stun.fallback.test" {
                    Ok(vec![stun_addr_1, stun_addr_2])
                } else {
                    Ok(vec![stun_addr_1])
                }
            })
        })),
        qad_probe: Some(Arc::new(move |_url, remote| {
            let qad_counter = qad_counter.clone();
            Box::pin(async move {
                qad_counter.fetch_add(1, Ordering::SeqCst);
                Ok(ObservedExternalAddr {
                    remote_observer: remote,
                    observed_addr: "203.0.113.55:44050".parse().unwrap(),
                    protocol: ObservedTransport::IrohQad,
                })
            })
        })),
        ..OrderedObservationConfig::default()
    };

    let encrypted_result = run_ordered_observation(&rules, &cfg_encrypted_first)
        .await
        .expect("encrypted-first observation succeeds");
    assert_eq!(encrypted_result.samples.len(), 2);
    assert!(encrypted_result.stopped_early);
    assert_eq!(encrypted_result.rules_attempted, 1);
    assert!(encrypted_result
        .samples
        .iter()
        .all(|s| s.protocol == ObservedTransport::UdpHttp3));
    assert_eq!(
        qad_calls.load(Ordering::SeqCst),
        0,
        "QAD at priority #2 must not be contacted when HTTPS Observation yields 2 distinct IPs"
    );
    assert_eq!(
        stun_1.packets.load(Ordering::SeqCst),
        0,
        "plaintext STUN #1 must receive 0 packets when encrypted HTTPS Observation succeeds"
    );
    assert_eq!(
        stun_2.packets.load(Ordering::SeqCst),
        0,
        "plaintext STUN #2 must receive 0 packets when encrypted HTTPS Observation succeeds"
    );

    // Phase 2: Same-IP deduplication guard — if HTTPS Observation only resolves to 2 ports
    // on the exact same remote IP (127.0.0.1), it yields only 1 sample and falls through to
    // the next rule for a 2nd distinct remote IP (127.0.0.2).
    let h3_1_dup = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        false,
        Some("203.0.113.55:44000".parse().unwrap()),
        "HTTP/3",
    );
    let h3_1_dup_addr = h3_1_dup.addr;
    let cfg_same_ip_dedup = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |host, _port, _family| {
            Box::pin(async move {
                if host == TEST_OBSERVER_HOST {
                    // Both resolved targets share 127.0.0.1!
                    Ok(vec![h3_addr_1, h3_1_dup_addr])
                } else {
                    Ok(vec![stun_addr_1, stun_addr_2])
                }
            })
        })),
        ..OrderedObservationConfig::default()
    };
    let dedup_rules = vec![
        ObservationRule {
            kind: ObservationTransportKind::HttpsObserve,
            url: format!("https://{TEST_OBSERVER_HOST}"),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://stun.fallback.test:3478".to_owned(),
            enabled: true,
        },
    ];
    let dedup_res = run_ordered_observation(&dedup_rules, &cfg_same_ip_dedup)
        .await
        .expect("same-IP dedup falls through for second distinct IP");
    assert_eq!(dedup_res.samples.len(), 2);
    assert_eq!(dedup_res.samples[0].protocol, ObservedTransport::UdpHttp3);
    assert_eq!(dedup_res.samples[1].protocol, ObservedTransport::Stun);
    assert_ne!(
        dedup_res.samples[0].remote_observer.ip(),
        dedup_res.samples[1].remote_observer.ip()
    );
    assert_eq!(
        h3_1_dup.hits.load(Ordering::SeqCst),
        0,
        "second port on already-sampled remote IP must not be probed"
    );
    h3_1_dup.shutdown();

    // Phase 3: HTTPS Observation fails (blackhole UDP socket + short timeout), automatically
    // falling back to STUN at priority #3 across 2 distinct loopback IPs.
    let blackhole = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind blackhole udp");
    let blackhole_addr = blackhole.local_addr().expect("blackhole local_addr");
    let stun_before_1 = stun_1.packets.load(Ordering::SeqCst);
    let stun_before_2 = stun_2.packets.load(Ordering::SeqCst);

    let cfg_fallback = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        probe_timeout: Duration::from_millis(400),
        resolver: Some(Arc::new(move |host, _port, _family| {
            Box::pin(async move {
                if host == TEST_OBSERVER_HOST {
                    Ok(vec![blackhole_addr])
                } else {
                    Ok(vec![stun_addr_1, stun_addr_2])
                }
            })
        })),
        ..OrderedObservationConfig::default()
    };
    let fallback_res = run_ordered_observation(&rules, &cfg_fallback)
        .await
        .expect("STUN fallback succeeds when HTTPS Observation fails");
    assert_eq!(fallback_res.samples.len(), 2);
    assert!(fallback_res.stopped_early);
    assert!(fallback_res
        .samples
        .iter()
        .all(|s| s.protocol == ObservedTransport::Stun));
    assert!(stun_1.packets.load(Ordering::SeqCst) > stun_before_1);
    assert!(stun_2.packets.load(Ordering::SeqCst) > stun_before_2);

    h3_1.shutdown();
    h3_2.shutdown();
    stun_1.shutdown();
    stun_2.shutdown();
}

#[tokio::test]
async fn main_socket_h3_iroh_endpoint_serial_dual_target_and_path_normalization() {
    let bundle = generate_test_certs();
    let h3_1 =
        MockH3Observer::spawn(Ipv4Addr::new(127, 0, 0, 1), &bundle, false, None, "HTTP/3");
    let h3_2 =
        MockH3Observer::spawn(Ipv4Addr::new(127, 0, 0, 2), &bundle, true, None, "h3");

    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("bind loopback ipv4")
        .bind()
        .await
        .expect("bind iroh endpoint");

    let bound_sockets = endpoint.bound_sockets();
    assert_eq!(bound_sockets.len(), 1);
    let primary_udp = bound_sockets[0];

    let (addr_1, addr_2) = (h3_1.addr, h3_2.addr);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let probe_order = Arc::new(Mutex::new(Vec::new()));

    let ep_for_probe = endpoint.clone();
    let in_flight_cb = in_flight.clone();
    let max_in_flight_cb = max_in_flight.clone();
    let probe_order_cb = probe_order.clone();

    let cfg = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |host, _port, _family| {
            Box::pin(async move {
                assert_eq!(host, TEST_OBSERVER_HOST);
                Ok(vec![addr_1, addr_2])
            })
        })),
        main_socket_h3: Some(Arc::new(
            move |remote, server_name, request_frame, tls_config, timeout| {
                let ep = ep_for_probe.clone();
                let in_flight = in_flight_cb.clone();
                let max_in_flight = max_in_flight_cb.clone();
                let probe_order = probe_order_cb.clone();
                Box::pin(async move {
                    let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(active, Ordering::SeqCst);
                    probe_order.lock().unwrap().push(remote);
                    let res = ep
                        .exchange_main_socket_h3(
                            remote,
                            &server_name,
                            &request_frame,
                            tls_config,
                            timeout,
                        )
                        .await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    let resp = res?;
                    assert_eq!(resp.local_addr.port(), primary_udp.port());
                    assert_eq!(resp.remote_addr, remote);
                    Ok(resp.raw_h3_stream)
                })
            },
        )),
        ..OrderedObservationConfig::default()
    };

    let rules = vec![ObservationRule {
        kind: ObservationTransportKind::HttpsObserve,
        // Trailing slash exercises `/` -> `/observe.txt` normalization end-to-end.
        url: format!("https://{TEST_OBSERVER_HOST}/"),
        enabled: true,
    }];

    let result = run_ordered_observation(&rules, &cfg)
        .await
        .expect("main-socket H3 dual-target observation succeeds");

    assert_eq!(result.samples.len(), 2);
    assert!(result.stopped_early);
    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "main-socket H3 probes must execute strictly serially"
    );
    assert_eq!(
        *probe_order.lock().unwrap(),
        vec![addr_1, addr_2],
        "main-socket H3 probes must preserve dual-target order"
    );
    for sample in &result.samples {
        assert_eq!(sample.protocol, ObservedTransport::UdpHttp3);
        assert_eq!(
            sample.observed_addr.port(),
            primary_udp.port(),
            "observed external port must match endpoint.bound_sockets() primary UDP port"
        );
    }
    assert_eq!(
        h3_1.seen_paths.lock().unwrap().as_slice(),
        ["/observe.txt"],
        "server #1 must receive normalized /observe.txt path"
    );
    assert_eq!(
        h3_2.seen_paths.lock().unwrap().as_slice(),
        ["/observe.txt"],
        "server #2 must receive normalized /observe.txt path"
    );

    // Allow peer CONNECTION_CLOSE frames to settle, then verify zero 0x103 / 0x104 H3 errors.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for codes in [
        h3_1.close_error_codes.lock().unwrap().clone(),
        h3_2.close_error_codes.lock().unwrap().clone(),
    ] {
        assert!(
            !codes.contains(&0x0103) && !codes.contains(&0x0104),
            "unexpected H3 frame error close code (0x103/0x104): {codes:?}"
        );
    }

    endpoint.close().await;
    h3_1.shutdown();
    h3_2.shutdown();
}

#[tokio::test]
async fn tcp_transport_reuses_listener_port_for_https_observation_without_breaking_accept() {
    let bundle = generate_test_certs();
    let observer = MockHttp1Observer::spawn(Ipv4Addr::new(127, 0, 0, 2), &bundle, None).await;

    let transport = TcpTransport::new(Ipv4Addr::LOCALHOST, Arc::new(Traffic::default()))
        .with_port_reuse_for_test();
    let custom_endpoint = transport.bind().expect("bind TcpTransport listener");
    let listener_addr = transport
        .bound_socket_addr()
        .expect("bound TCP listener socket addr");

    let (observed, _obs_stream) = transport
        .observe_https_from(
            observer.addr,
            TEST_OBSERVER_HOST,
            "/",
            listener_addr,
            Some(bundle.client_tls.clone()),
            Duration::from_secs(5),
        )
        .await
        .expect("TcpTransport SO_REUSEADDR HTTPS observation succeeds");

    assert_eq!(
        observed, listener_addr,
        "observed TCP external address must match the reused TcpTransport listener port"
    );
    assert_eq!(observer.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        observer.seen_paths.lock().unwrap().as_slice(),
        ["/observe.txt"],
        "root path must normalize to /observe.txt"
    );

    // Verify the live TcpTransport listener continues accepting inbound peers cleanly
    // and emits its 6-byte IPv4 carrier preface advertising `listener_addr`.
    let mut inbound_peer = tokio::net::TcpStream::connect(listener_addr)
        .await
        .expect("connect to TcpTransport listener after HTTPS observation");
    let mut preface = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(3), inbound_peer.read_exact(&mut preface))
        .await
        .expect("listener accept + preface timed out")
        .expect("read listener preface");
    let advertised_ip = Ipv4Addr::new(preface[0], preface[1], preface[2], preface[3]);
    let advertised_port = u16::from_be_bytes([preface[4], preface[5]]);
    assert_eq!(
        SocketAddr::from((advertised_ip, advertised_port)),
        listener_addr
    );

    drop(inbound_peer);
    if let Some(shutdown) = custom_endpoint.shutdown_handler() {
        shutdown.close().await;
    }
    observer.shutdown();
}

#[tokio::test]
async fn publish_main_socket_observation_updates_udp_observation_and_preserves_other_family() {
    use iroh::Watcher as _;
    use iroh::endpoint::UdpObservation;

    let bundle = generate_test_certs();
    let v4_first: std::net::SocketAddrV4 = "93.184.216.34:50000".parse().unwrap();
    let v4_second: std::net::SocketAddrV4 = "93.184.216.34:50003".parse().unwrap();
    let v6_existing: std::net::SocketAddrV6 = "[2606:2800:220:1::1]:54321".parse().unwrap();

    let h3_1 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 1),
        &bundle,
        false,
        Some(SocketAddr::V4(v4_first)),
        "HTTP/3",
    );
    let h3_2 = MockH3Observer::spawn(
        Ipv4Addr::new(127, 0, 0, 2),
        &bundle,
        true,
        Some(SocketAddr::V4(v4_second)),
        "h3",
    );

    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("bind loopback ipv4")
        .bind()
        .await
        .expect("bind iroh endpoint");

    assert!(
        !endpoint
            .publish_main_socket_observation(None, None, None, None)
            .await,
        "empty observation must return false"
    );
    assert!(
        endpoint
            .publish_main_socket_observation(None, Some(v6_existing), None, Some(false))
            .await,
        "publishing initial IPv6 observation must succeed"
    );

    let (addr_1, addr_2) = (h3_1.addr, h3_2.addr);
    let ep_for_probe = endpoint.clone();
    let cfg = OrderedObservationConfig {
        family: ObservationAddressFamily::Ipv4,
        use_udp_http3: true,
        tls_config: Some(bundle.client_tls.clone()),
        resolver: Some(Arc::new(move |_host, _port, _family| {
            Box::pin(async move { Ok(vec![addr_1, addr_2]) })
        })),
        main_socket_h3: Some(Arc::new(
            move |remote, server_name, request_frame, tls_config, timeout| {
                let ep = ep_for_probe.clone();
                Box::pin(async move {
                    let resp = ep
                        .exchange_main_socket_h3(
                            remote,
                            &server_name,
                            &request_frame,
                            tls_config,
                            timeout,
                        )
                        .await?;
                    Ok(resp.raw_h3_stream)
                })
            },
        )),
        ..OrderedObservationConfig::default()
    };
    let rules = vec![ObservationRule {
        kind: ObservationTransportKind::HttpsObserve,
        url: format!("https://{TEST_OBSERVER_HOST}/"),
        enabled: true,
    }];
    let res = run_ordered_observation(&rules, &cfg)
        .await
        .expect("main-socket H3 observation succeeds");
    assert_eq!(res.samples.len(), 2);
    let now = std::time::Instant::now();
    let mapping_samples: Vec<_> = res
        .samples
        .iter()
        .map(|s| miocube_native::nat_mapping::MappingSample {
            observer: s.remote_observer.to_string(),
            destination: s.remote_observer,
            mapped: s.observed_addr,
            observed_at: now,
        })
        .collect();
    let varies_v4 = miocube_native::netcheck::mapping_varies_by_dest_ip(&mapping_samples);
    assert_eq!(varies_v4, Some(true));
    let observed_v4 = match res.samples[0].observed_addr {
        SocketAddr::V4(v4) => v4,
        SocketAddr::V6(_) => panic!("expected IPv4 H3 observation"),
    };

    assert!(
        endpoint
            .publish_main_socket_observation(Some(observed_v4), None, varies_v4, None)
            .await,
        "publishing IPv4 H3 observation must succeed"
    );

    let snapshot = endpoint.udp_observation().get();
    assert!(snapshot.is_fresh(), "published H3 observation must be fresh");
    match snapshot {
        UdpObservation::Fresh {
            addresses,
            mapping_varies_by_dest,
            ..
        } => {
            assert!(
                addresses.contains(&SocketAddr::V4(v4_first)),
                "udp_observation must contain exact published IPv4 address: {addresses:?}"
            );
            assert!(
                addresses.contains(&SocketAddr::V6(v6_existing)),
                "udp_observation must retain existing IPv6 observation: {addresses:?}"
            );
            assert_eq!(mapping_varies_by_dest, Some(true));
        }
        other => panic!("expected Fresh UdpObservation, got {other:?}"),
    }

    // ActorMessage::DirectAddrRefresh asynchronously updates direct_addrs.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let addr = endpoint.addr();
            if addr.ip_addrs().any(|ip| *ip == SocketAddr::V4(v4_first))
                && addr.ip_addrs().any(|ip| *ip == SocketAddr::V6(v6_existing))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DirectAddrRefresh must advertise both published IPv4 and retained IPv6 addrs");

    endpoint.close().await;
    h3_1.shutdown();
    h3_2.shutdown();
}

#[test]
fn resource_config_tcp_observation_prefers_https_observers_and_isolates_qad_relay_map() {
    use miocube_native::resources::{ResourceConfig, ResourceUse};

    let mut cfg = ResourceConfig::default();
    cfg.https_observers = vec![
        "https://observe.jasper1024.com".to_owned(),
        "https://observe.jasper1024.com/".to_owned(),
        "https://relay.not-an-observer.example/".to_owned(),
    ];

    let https_only = cfg.https_observer_resources();
    assert_eq!(https_only.len(), 1);
    assert_eq!(https_only[0].as_str(), "https://observe.jasper1024.com/");

    let tcp_obs = cfg.tcp_observation_resources();
    assert!(
        tcp_obs.len() >= 2,
        "expected HTTPS observer + stun+tcp fallback, got {tcp_obs:?}"
    );
    assert_eq!(
        tcp_obs[0].as_str(),
        "https://observe.jasper1024.com/",
        "HTTPS observer must rank ahead of plaintext stun+tcp"
    );
    assert!(
        tcp_obs[1..]
            .iter()
            .any(|url| url.as_str() == "stun+tcp://turn.cloudflare.com:3478/"),
        "plaintext stun+tcp must remain available as fallback: {tcp_obs:?}"
    );

    let qad_map = cfg
        .relay_map(ResourceUse::Observation)
        .expect("QAD observation relay map");
    let qad_urls: Vec<String> = qad_map
        .urls::<Vec<_>>()
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    assert!(
        qad_urls
            .iter()
            .all(|url| !url.contains("observe.jasper1024.com")),
        "HTTPS observer must never enter QAD relay_map(Observation): {qad_urls:?}"
    );
}

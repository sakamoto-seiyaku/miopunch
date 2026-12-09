//! Formal SDK seam: durable member material, protected release, real streams.
use iroh::{
    Endpoint,
    endpoint::{
        AdmissionOutcome, Connection, ControlConfirmation, ControlConnection, ControlMessageFormat,
        EndpointAdmission, EndpointHooks, RestrictedEndpoint,
    },
};
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    connection_coordinator::{AttemptContext, ConnectError, MEMBER_ALPN, SessionPurpose},
    manual_admission::ManualExchange,
    native_network::NativeNetwork,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Debug)]
struct FrequentQualitySelector;

impl iroh::endpoint::transports::ConnectionPathSelector for FrequentQualitySelector {
    fn reevaluation_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(250))
    }

    fn select(
        &self,
        context: &iroh::endpoint::transports::PathSelectionContext<'_>,
    ) -> iroh::endpoint::transports::PathSelection {
        let mut selection = iroh::endpoint::transports::PathSelection::none();
        if let Some(path) = context.paths().next() {
            selection.set(&path);
        }
        selection
    }
}

async fn quality_pings(restricted: bool) -> u64 {
    use miopunch_native_probe::tcp_transport::{TcpTransport, Traffic};
    const ALPN: &[u8] = b"mio88/quality-boundary/1";
    let client_carrier = Arc::new(TcpTransport::new(
        Ipv4Addr::LOCALHOST,
        Arc::new(Traffic::default()),
    ));
    let server_carrier = Arc::new(TcpTransport::new(
        Ipv4Addr::LOCALHOST,
        Arc::new(Traffic::default()),
    ));
    let builder = |carrier: Arc<TcpTransport>| {
        let builder = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
            .add_custom_transport(carrier)
            .alpns(vec![ALPN.to_vec()])
            .connection_path_selector(Arc::new(FrequentQualitySelector));
        builder
    };
    if restricted {
        #[derive(Debug)]
        struct ControlOnly;
        impl EndpointAdmission for ControlOnly {
            async fn admit(&self, _: &ControlConnection) -> std::io::Result<AdmissionOutcome> {
                Ok(AdmissionOutcome::ControlOnlyWithConfirmation(
                    ControlConfirmation::new(async { Ok(()) }),
                ))
            }
            fn is_current(&self, c: &ControlConnection) -> bool {
                c.close_reason().is_none()
            }
        }
        let client = builder(client_carrier)
            .restricted_application(ControlOnly)
            .bind()
            .await
            .unwrap();
        let server = builder(server_carrier.clone())
            .restricted_application(ControlOnly)
            .bind()
            .await
            .unwrap();
        let address =
            iroh::EndpointAddr::new(server.id()).with_addrs([iroh::TransportAddr::Custom(
                TcpTransport::address(server_carrier.bound_socket_addr().unwrap()),
            )]);
        let (outgoing, incoming) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.connect_control(address, ALPN), async {
                server
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            })
        })
        .await
        .unwrap();
        let (outgoing, incoming) = (outgoing.unwrap(), incoming.unwrap());
        let format = ControlMessageFormat::EndTerminated { maximum: 1024 };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    let exchange = outgoing.open_control_exchange().await.unwrap();
                    exchange
                        .send_message(format, b"durable native member request")
                        .await
                        .unwrap();
                    assert_eq!(
                        exchange.recv_message(format).await.unwrap(),
                        b"durable native member response"
                    );
                },
                async {
                    let exchange = incoming.accept_control_exchange().await.unwrap();
                    assert_eq!(
                        exchange.recv_message(format).await.unwrap(),
                        b"durable native member request"
                    );
                    exchange
                        .send_message(format, b"durable native member response")
                        .await
                        .unwrap();
                }
            );
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = outgoing.stats().frame_tx.ping;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let pings = outgoing.stats().frame_tx.ping - before;
        outgoing.close(0u32.into(), b"quality boundary tested");
        incoming.close(0u32.into(), b"quality boundary tested");
        tokio::join!(client.close(), server.close());
        return pings;
    }
    let client = builder(client_carrier).bind().await.unwrap();
    let server = builder(server_carrier.clone()).bind().await.unwrap();
    let address = iroh::EndpointAddr::new(server.id()).with_addrs([iroh::TransportAddr::Custom(
        TcpTransport::address(server_carrier.bound_socket_addr().unwrap()),
    )]);
    let (outgoing, incoming) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(client.connect(address, ALPN), async {
            server.accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let outgoing = outgoing.unwrap();
    let incoming = incoming.unwrap();
    streams(&outgoing, &incoming).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = outgoing.stats().frame_tx.ping;
    // Shorter than QUIC's own five-second heartbeat: isolate selector traffic.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let pings = outgoing.stats().frame_tx.ping - before;
    outgoing.close(0u32.into(), b"quality boundary tested");
    incoming.close(0u32.into(), b"quality boundary tested");
    tokio::join!(client.close(), server.close());
    pings
}

#[tokio::test]
async fn restricted_control_excludes_periodic_quality_pings() {
    assert_eq!(
        quality_pings(true).await,
        0,
        "control bootstrap is not a scored data path"
    );
}

#[tokio::test]
async fn ordinary_data_retains_periodic_quality_pings() {
    assert!(
        quality_pings(false).await >= 3,
        "ordinary paths still refresh quality"
    );
}

async fn admitted_pair() -> (tempfile::TempDir, NativeNetwork, NativeNetwork) {
    let dir = tempfile::tempdir().unwrap();
    let a_path = dir.path().join("a");
    let b_path = dir.path().join("b");
    let mut a = NativeNetwork::create(&a_path).await.unwrap();
    let mut b = NativeNetwork::join(&b_path, a.manual_invitation().unwrap())
        .await
        .unwrap();
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.lan_discovery = miopunch_native_probe::resources::LanDiscovery::Disabled;
        config.port_mapping = miopunch_native_probe::resources::PortMapping::Disabled;
        config.tcp_listen = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        node.save_resource_configuration(&config).unwrap();
    }
    let ae = a.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let be = b.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let ae_addr = iroh::EndpointAddr::from_parts(
        ae.id(),
        ae.addr()
            .addrs
            .into_iter()
            .filter(|addr| matches!(addr, iroh::TransportAddr::Ip(ip) if ip.is_ipv4())),
    );
    // Both sides consume the same original setup caller context required by
    // the unified restricted admission protocol; no stage restarts this clock.
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(5);
    let options = iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline);
    let (client, server) = tokio::join!(
        async {
            be.connect_control_with_opts(ae_addr, ADMISSION_REQUEST_ALPN, options)
                .await
                .unwrap()
                .await
        },
        async {
            ae.accept()
                .await
                .unwrap()
                .with_caller_deadline(deadline)
                .accept_control()
                .unwrap()
                .await
        }
    );
    let (client, server) = (Arc::new(client.unwrap()), Arc::new(server.unwrap()));
    let (request, served) = tokio::join!(
        b.request_manual_admission(&client),
        a.serve_manual_admission(&server)
    );
    assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
    served.unwrap();
    let request = a.manual_requests().await.unwrap().pop().unwrap();
    a.approve_manual_admission(&request).await.unwrap();
    let receiver = async {
        let ManualExchange::Materials(material) =
            b.request_manual_admission(&client).await.unwrap()
        else {
            panic!("approved materials")
        };
        b.complete_manual_admission(material).await.unwrap();
    };
    let (_, delivered) = tokio::join!(receiver, a.serve_manual_admission(&server));
    delivered.unwrap();
    client.close(0u32.into(), b"admission done");
    server.close(0u32.into(), b"admission done");
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
    let a = NativeNetwork::open(&a_path).await.unwrap();
    let b = NativeNetwork::open(&b_path).await.unwrap();
    (dir, a, b)
}

fn attempt() -> AttemptContext {
    AttemptContext::new(
        n0_future::time::Instant::now() + Duration::from_secs(5),
        tokio_util::sync::CancellationToken::new(),
    )
}

async fn streams(a: &Connection, b: &Connection) {
    let send = async {
        let (mut tx, mut rx) = a.open_bi().await.unwrap();
        tx.write_all(b"durable native member request")
            .await
            .unwrap();
        tx.finish().unwrap();
        assert_eq!(
            rx.read_to_end(1024).await.unwrap(),
            b"durable native member response"
        );
    };
    let receive = async {
        let (mut tx, mut rx) = b.accept_bi().await.unwrap();
        assert_eq!(
            rx.read_to_end(1024).await.unwrap(),
            b"durable native member request"
        );
        tx.write_all(b"durable native member response")
            .await
            .unwrap();
        tx.finish().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(send, receive);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reopened_members_use_common_sdk_without_selecting_platform_or_carrier() {
    let (_dir, a, b) = admitted_pair().await;
    // This fixture asserts UDP selection and socket release. Leave UDP as
    // the only available carrier while the caller uses the ordinary entry.
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.tcp_direct_disabled = true;
        config.tcp_listen = None;
        node.save_resource_configuration(&config).unwrap();
    }
    let ae = a
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (ac, bc) = (ae.coordinator(), be.coordinator());
    let sockets: Vec<SocketAddr> = ae
        .endpoint()
        .addr()
        .ip_addrs()
        .chain(be.endpoint().addr().ip_addrs())
        .copied()
        .collect();
    let started = std::time::Instant::now();
    let (out, incoming) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (out, incoming) = (out.unwrap(), incoming.unwrap());
    assert_eq!(out.remote_id(), be.endpoint().id());
    assert_eq!(incoming.remote_id(), ae.endpoint().id());
    assert!(a.admission_gate().allows(&out, ProtocolScope::Member));
    assert!(b.admission_gate().allows(&incoming, ProtocolScope::Member));
    assert!(out.paths().iter().any(|p| p.is_ip() && p.is_selected()));
    streams(&out, &incoming).await;
    println!(
        "{}",
        serde_json::json!({"event":"unified-native-success","roles":["initiator","responder"],"identityMatched":[true,true],"callerMs":started.elapsed().as_millis(),"path":"native-udp","paths":out.paths().iter().map(|p|serde_json::json!({"route":p.remote_addr().to_string(),"selected":p.is_selected()})).collect::<Vec<_>>() })
    );
    out.close(0u32.into(), b"done");
    incoming.close(0u32.into(), b"done");
    drop((out, incoming, ac, bc));
    let cleanup = std::time::Instant::now();
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
    let immediate = socket_release(&sockets);
    let cleanup_ms = cleanup.elapsed().as_millis();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let late = socket_release(&sockets);
    assert!(
        late.iter().all(|released| *released),
        "owned UDP sockets must eventually be released"
    );
    println!(
        "{}",
        serde_json::json!({"event":"unified-cleanup","cleanupMs":cleanup_ms,"lateObservationMs":cleanup.elapsed().as_millis(),"graceful":true,"socketReleasedImmediately":immediate,"socketReleasedLate":late})
    );
}

fn socket_release(sockets: &[SocketAddr]) -> Vec<bool> {
    sockets
        .iter()
        .map(|address| std::net::UdpSocket::bind(address).is_ok())
        .collect()
}

trait WireFixture: std::fmt::Debug + Send + Sync {
    fn run(
        &self,
        connection: &ControlConnection,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
}
#[derive(Debug)]
struct FaultAdmission<F> {
    gate: miopunch_native_probe::admission_gate::AdmissionGate,
    fixture: F,
}
impl<F: WireFixture> EndpointAdmission for FaultAdmission<F> {
    async fn admit(&self, connection: &ControlConnection) -> std::io::Result<AdmissionOutcome> {
        let _authenticated = self.gate.admit(connection).await?;
        self.fixture.run(connection).await?;
        Err(std::io::Error::other(
            "adversarial control ended without business admission",
        ))
    }
    fn is_current(&self, connection: &ControlConnection) -> bool {
        self.gate.is_current(connection)
    }
}
async fn fault_endpoint(
    node: &NativeNetwork,
    directory: &std::path::Path,
    builder: iroh::endpoint::Builder,
    fixture: impl WireFixture + 'static,
) -> RestrictedEndpoint {
    let key: [u8; 32] = std::fs::read(directory.join("node.key"))
        .unwrap()
        .try_into()
        .unwrap();
    node.resource_configuration()
        .unwrap()
        .configure(builder)
        .unwrap()
        .secret_key(iroh_base::SecretKey::from_bytes(&key))
        .alpns(vec![MEMBER_ALPN.to_vec()])
        .restricted_application(FaultAdmission {
            gate: node.admission_gate(),
            fixture,
        })
        .bind()
        .await
        .unwrap()
}

/// Adversarial wire at the protected control boundary, not a mocked gate or
/// transport. The independent member still uses its durable key/secret.
#[derive(Clone, Debug)]
struct ControlEnvelopeFixture(u8);
impl WireFixture for ControlEnvelopeFixture {
    async fn run(&self, connection: &ControlConnection) -> std::io::Result<()> {
        if connection.alpn() != MEMBER_ALPN {
            return Ok(());
        }
        let exchange = connection.open_control_exchange().await?;
        let mut bytes = vec![0; 28];
        bytes[..4].copy_from_slice(b"MUC1");
        bytes[4..10].copy_from_slice(&[1, 1, 1, 1, 1, 1]);
        bytes[12..].copy_from_slice(&[7; 16]);
        match self.0 {
            0 => bytes[4] = 99,
            1 => bytes[9] = 128,
            2 => bytes[7] = 2,
            3 => bytes.resize(29, 0),
            // A well-formed browser initiator supports/permits only RTC.
            // This wire-only negative fixture makes no RTC connectivity claim.
            4 | 5 => {
                bytes[6] = 2;
                bytes[8] = 8;
                bytes[9] = 8;
                bytes[10] = 1;
            }
            _ => unreachable!(),
        }
        exchange
            .send_message(
                ControlMessageFormat::LengthPrefixed16 { maximum: 65535 },
                &bytes,
            )
            .await?;
        exchange.finish_send().await?;
        if self.0 == 5 {
            // Read the real common capability envelope, then send a stale
            // candidate attempt over another protected stream on this M.
            let mut hello = [0; 30];
            hello.copy_from_slice(
                &exchange
                    .recv_message(ControlMessageFormat::Fixed { length: 30 })
                    .await?,
            );
            let candidate = connection.open_control_exchange().await?;
            let invalid = serde_json::to_vec(&serde_json::json!({
                "remainingMs":1000,"attempt":hex::encode([0;16])
            }))
            .unwrap();
            candidate
                .send_message(
                    ControlMessageFormat::LengthPrefixed32 { maximum: 65536 },
                    &invalid,
                )
                .await?;
            candidate.finish_send().await?;
        }
        let _ = exchange
            .recv_message(ControlMessageFormat::EndTerminated { maximum: 64 })
            .await;
        connection.closed().await;
        Err(std::io::Error::other("adversarial member attempt ended"))
    }
}

#[tokio::test]
async fn strict_protocol_refuses_bad_versions_capabilities_roles_and_lengths_without_harming_healthy_m()
 {
    let (_dir, a, b) = admitted_pair().await;
    let ae = a
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (ac, bc) = (ae.coordinator(), be.coordinator());
    let (healthy, healthy_peer) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (healthy, healthy_peer) = (healthy.unwrap(), healthy_peer.unwrap());
    for fault in 0..4 {
        let evil = fault_endpoint(
            &b,
            &_dir.path().join("b"),
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap(),
            ControlEnvelopeFixture(fault),
        )
        .await;
        let started = std::time::Instant::now();
        let (bad, rejected) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(evil.connect(ae.addr(), MEMBER_ALPN), async {
                ac.accept(
                    ae.endpoint().accept().await.unwrap(),
                    SessionPurpose::MemberBusiness,
                    attempt(),
                )
                .await
            })
        })
        .await
        .unwrap();
        assert!(bad.is_err());
        assert!(
            match (&rejected, fault) {
                (Err(ConnectError::ProtocolUnsupported), 0) => true,
                (Err(ConnectError::InvalidControl), 1..=3) => true,
                _ => false,
            },
            "explicit strict rejection: {rejected:?}"
        );
        let caller_ms = started.elapsed().as_millis();
        let sockets: Vec<_> = evil.addr().ip_addrs().copied().collect();
        let cleanup = std::time::Instant::now();
        evil.close().await;
        drop(evil);
        let immediate = socket_release(&sockets);
        let cleanup_ms = cleanup.elapsed().as_millis();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let late = socket_release(&sockets);
        assert!(late.iter().all(|released| *released));
        println!(
            "{}",
            serde_json::json!({"event":"unified-invalid-control","fault":fault,"error":rejected.unwrap_err().to_string(),"ordinaryHandleReturned":false,"callerMs":caller_ms,"cleanupMs":cleanup_ms,"socketReleasedImmediately":immediate,"socketReleasedLate":late})
        );
        streams(&healthy, &healthy_peer).await;
        assert!(a.admission_gate().allows(&healthy, ProtocolScope::Member));
    }
    healthy.close(0u32.into(), b"done");
    healthy_peer.close(0u32.into(), b"done");
    drop((healthy, healthy_peer, ac, bc));
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
}

#[derive(Clone, Debug)]
struct PendingControl {
    entered:
        Arc<Mutex<Option<tokio::sync::oneshot::Sender<iroh::endpoint::WeakControlConnection>>>>,
}

#[tokio::test]
async fn retired_member_alpns_cannot_negotiate_or_disrupt_a_healthy_common_m() {
    let (_dir, a, b) = admitted_pair().await;
    let ae = a
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (ac, bc) = (ae.coordinator(), be.coordinator());
    let (healthy, peer) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (healthy, peer) = (healthy.unwrap(), peer.unwrap());
    for alpn in [
        b"miopunch/browser-member/1".as_slice(),
        b"miopunch/browser-member/rtc-path/3".as_slice(),
    ] {
        // ALPN rejection may happen before Endpoint::accept publishes Incoming.
        // Requiring an Incoming for rejected TLS would leave the observer waiting.
        let old = tokio::time::timeout(
            Duration::from_secs(3),
            ae.endpoint().connect(be.addr(), alpn),
        )
        .await
        .unwrap();
        assert!(old.is_err(), "retired wire returned a handle");
        streams(&healthy, &peer).await;
        assert!(a.admission_gate().allows(&healthy, ProtocolScope::Member));
    }
    healthy.close(0u32.into(), b"done");
    peer.close(0u32.into(), b"done");
    drop((healthy, peer, ac, bc));
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
}
impl WireFixture for PendingControl {
    async fn run(&self, connection: &ControlConnection) -> std::io::Result<()> {
        if connection.alpn() != MEMBER_ALPN {
            return Ok(());
        }
        let exchange = connection.accept_control_exchange().await?;
        let _hello = exchange
            .recv_message(ControlMessageFormat::Fixed { length: 30 })
            .await?;
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(connection.weak_handle())
            .unwrap();
        connection.closed().await;
        Err(std::io::Error::other("pending protected control closed"))
    }
}

#[tokio::test]
async fn cancel_and_deadline_close_only_the_pending_original_m_and_preserve_healthy_member_streams()
{
    let (_dir, a, b) = admitted_pair().await;
    let ae = a
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (ac, bc) = (ae.coordinator(), be.coordinator());
    let (healthy, healthy_peer) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (healthy, healthy_peer) = (healthy.unwrap(), healthy_peer.unwrap());
    for cancel in [true, false] {
        let (entered, receiver) = tokio::sync::oneshot::channel();
        let pending = fault_endpoint(
            &b,
            &_dir.path().join("b"),
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap(),
            PendingControl {
                entered: Arc::new(Mutex::new(Some(entered))),
            },
        )
        .await;
        // A fresh endpoint prevents the healthy session's peer address cache
        // from selecting its existing socket instead of this controlled route.
        let pending_client = a
            .bind_configured_endpoint_with(
                Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr((Ipv4Addr::LOCALHOST, 0))
                    .unwrap(),
            )
            .await
            .unwrap();
        let caller = pending_client.coordinator();
        let address = iroh::EndpointAddr::new(pending.id()).with_ip_addr(
            *pending.addr().ip_addrs().next().expect("pending IPv4 socket"),
        );
        let token = tokio_util::sync::CancellationToken::new();
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(2);
        let ctx = AttemptContext::new(deadline, token.clone());
        let started = std::time::Instant::now();
        let out = tokio::spawn(async move {
            caller
                .connect(address, SessionPurpose::MemberBusiness, ctx)
                .await
        });
        let responder = pending.clone();
        let server = tokio::spawn(async move { responder.accept().await.unwrap().await });
        let weak = tokio::time::timeout(Duration::from_secs(2), receiver)
            .await
            .unwrap()
            .unwrap();
        if cancel {
            token.cancel();
        }
        let result = tokio::time::timeout(Duration::from_secs(3), out)
            .await
            .unwrap()
            .unwrap();
        assert!(
            if cancel {
                matches!(result, Err(ConnectError::Cancelled))
            } else {
                matches!(result, Err(ConnectError::DeadlineExceeded))
            },
            "{result:?}"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(!weak.is_open());
        assert!(ae.endpoint().id() != pending.id());
        streams(&healthy, &healthy_peer).await;
        let caller_ms = started.elapsed().as_millis();
        let sockets: Vec<_> = pending
            .addr()
            .ip_addrs()
            .chain(pending_client.addr().ip_addrs())
            .copied()
            .collect();
        let cleanup = std::time::Instant::now();
        tokio::join!(pending.close(), pending_client.close());
        drop(pending);
        let immediate = socket_release(&sockets);
        let cleanup_ms = cleanup.elapsed().as_millis();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let late = socket_release(&sockets);
        assert!(late.iter().all(|released| *released));
        println!(
            "{}",
            serde_json::json!({"event":"unified-cancel-deadline","cancel":cancel,"error":result.unwrap_err().to_string(),"ordinaryHandleReturned":false,"originalClosed":!weak.is_open(),"healthyStreamMatched":true,"callerMs":caller_ms,"deadlineMs":2000,"cleanupMs":cleanup_ms,"socketReleasedImmediately":immediate,"socketReleasedLate":late})
        );
    }
    healthy.close(0u32.into(), b"done");
    healthy_peer.close(0u32.into(), b"done");
    drop((healthy, healthy_peer, ac, bc));
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn no_permitted_data_or_signaling_only_hints_never_return_an_ordinary_sdk_handle() {
    let (_dir, a, b) = admitted_pair().await;
    let ae = a
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let ac = ae.coordinator();
    // A contact address is not a data grant; this slice has no qualified
    // custom adapter, even when its peer identity is a current member.
    let signaling =
        iroh::EndpointAddr::new(be.endpoint().id()).with_addrs([iroh::TransportAddr::Custom(
            iroh_base::CustomAddr::from_parts(
                miopunch_native_probe::mqtt_transport::TRANSPORT_ID,
                b"signaling-only",
            ),
        )]);
    assert!(matches!(
        ac.connect(signaling, SessionPurpose::MemberBusiness, attempt())
            .await,
        Err(ConnectError::DataPathUnavailable)
    ));
    let mut config = b.resource_configuration().unwrap();
    config.udp_direct_disabled = true;
    config.tcp_direct_disabled = true;
    b.save_resource_configuration(&config).unwrap();
    let denied = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    assert!(matches!(
        denied
            .coordinator()
            .connect(ae.addr(), SessionPurpose::MemberBusiness, attempt())
            .await,
        Err(ConnectError::DataPathUnavailable)
    ));
    // Cancellation wins even a planning refusal, without touching the node.
    let cancelled = attempt();
    cancelled.cancellation.cancel();
    assert!(matches!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, cancelled)
            .await,
        Err(ConnectError::Cancelled)
    ));
    let bc = be.coordinator();
    let (out, accepted) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (out, accepted) = (out.unwrap(), accepted.unwrap());
    streams(&out, &accepted).await;
    let caller_ms = started.elapsed().as_millis();
    let sockets: Vec<_> = ae
        .addr()
        .ip_addrs()
        .chain(be.addr().ip_addrs())
        .copied()
        .collect();
    out.close(0u32.into(), b"done");
    accepted.close(0u32.into(), b"done");
    drop((out, accepted, ac, bc));
    let cleanup = std::time::Instant::now();
    tokio::join!(ae.close(), be.close(), denied.close());
    tokio::join!(a.close(), b.close());
    let immediate = socket_release(&sockets);
    let cleanup_ms = cleanup.elapsed().as_millis();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let late = socket_release(&sockets);
    assert!(late.iter().all(|released| *released));
    println!(
        "{}",
        serde_json::json!({"event":"unified-data-denied","ordinaryHandleReturned":false,"signalingPromoted":false,"disabledUdpRejected":true,"healthyStreamMatched":true,"callerMs":caller_ms,"cleanupMs":cleanup_ms,"socketReleasedImmediately":immediate,"socketReleasedLate":late})
    );
}

#[derive(Clone, Debug)]
struct CaptureRestrictedConnection(Arc<Mutex<Option<iroh::endpoint::WeakConnectionHandle>>>);
impl EndpointHooks for CaptureRestrictedConnection {
    async fn after_handshake(
        &self,
        connection: &Connection,
    ) -> iroh::endpoint::AfterHandshakeOutcome {
        if connection.alpn() == MEMBER_ALPN {
            *self.0.lock().unwrap() = Some(connection.weak_handle());
        }
        iroh::endpoint::AfterHandshakeOutcome::Accept
    }
}

/// Hold the real member gate's freshly qualified permit before final delivery.
/// The test retains only the restricted control capability while it retires the
/// exact path named by that permit.
#[derive(Debug)]
struct PausedQualifiedPath {
    gate: miopunch_native_probe::admission_gate::AdmissionGate,
    qualified: Mutex<
        Option<
            tokio::sync::oneshot::Sender<(iroh::endpoint::ControlHandle, iroh::endpoint::PathId)>,
        >,
    >,
    resume: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl EndpointAdmission for PausedQualifiedPath {
    async fn admit(&self, control: &ControlConnection) -> std::io::Result<AdmissionOutcome> {
        let outcome = self.gate.admit(control).await?;
        let AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation,
        } = outcome
        else {
            return Err(std::io::Error::other(
                "member gate did not qualify a business path",
            ));
        };
        let paths: Vec<_> = control
            .paths()
            .iter()
            .filter(|path| path.is_ip())
            .map(|path| path.id())
            .collect();
        let [path] = paths.as_slice() else {
            return Err(std::io::Error::other("expected one qualified native path"));
        };
        self.qualified
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send((control.control_handle(), *path))
            .map_err(|_| std::io::Error::other("qualification observer dropped"))?;
        let resume = self.resume.lock().unwrap().take().unwrap();
        resume
            .await
            .map_err(|_| std::io::Error::other("qualification fixture canceled"))?;
        Ok(AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation,
        })
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        self.gate.is_current(control)
    }
}

async fn paused_native_endpoint(
    node: &NativeNetwork,
    directory: &std::path::Path,
    carrier: miopunch_native_probe::tcp_transport::TcpTransport,
    qualified: tokio::sync::oneshot::Sender<(
        iroh::endpoint::ControlHandle,
        iroh::endpoint::PathId,
    )>,
    resume: tokio::sync::oneshot::Receiver<()>,
) -> RestrictedEndpoint {
    let key: [u8; 32] = std::fs::read(directory.join("node.key"))
        .unwrap()
        .try_into()
        .unwrap();
    Endpoint::builder(iroh::endpoint::presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .clear_relay_transports()
        .add_custom_transport(Arc::new(carrier))
        .secret_key(iroh_base::SecretKey::from_bytes(&key))
        .alpns(vec![MEMBER_ALPN.to_vec()])
        .restricted_application(PausedQualifiedPath {
            gate: node.admission_gate(),
            qualified: Mutex::new(Some(qualified)),
            resume: Mutex::new(Some(resume)),
        })
        .bind()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_retired_native_probe_cannot_release_an_ordinary_handle_through_live_private_control() {
    use miocube_core::connection_coordinator::{ConnectionCoordinator, UDP};
    use miopunch_native_probe::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport, Traffic};

    let (dir, a, b) = admitted_pair().await;
    let at = Arc::new(Traffic::default());
    let bt = Arc::new(Traffic::default());
    let (a_qualified, a_control) = tokio::sync::oneshot::channel();
    let (b_qualified, b_control) = tokio::sync::oneshot::channel();
    let (a_resume, a_wait) = tokio::sync::oneshot::channel();
    let (b_resume, b_wait) = tokio::sync::oneshot::channel();
    let ae = paused_native_endpoint(
        &a,
        &dir.path().join("a"),
        TcpTransport::new(Ipv4Addr::LOCALHOST, at.clone()),
        a_qualified,
        a_wait,
    )
    .await;
    let be = paused_native_endpoint(
        &b,
        &dir.path().join("b"),
        TcpTransport::new(Ipv4Addr::LOCALHOST, bt.clone()),
        b_qualified,
        b_wait,
    )
    .await;
    let custom_address = |endpoint: &RestrictedEndpoint| {
        endpoint
            .custom_addrs()
            .into_iter()
            .find(|address| address.id() == DATA_TRANSPORT_ID)
            .unwrap()
    };
    let a_tcp = custom_address(&ae);
    let b_tcp = custom_address(&be);
    let target = iroh::EndpointAddr::new(be.id()).with_ip_addr(
        *be.addr()
            .ip_addrs()
            .find(|address| address.is_ipv4())
            .unwrap(),
    );
    let ac = ConnectionCoordinator::new_restricted(ae.clone(), UDP, vec![]);
    let bc = ConnectionCoordinator::new_restricted(be.clone(), UDP, vec![]);
    let deadline = n0_future::time::Instant::now() + Duration::from_secs(8);
    let context = || AttemptContext::new(deadline, tokio_util::sync::CancellationToken::new());
    let started = std::time::Instant::now();
    let (out, rejected, (a_weak, b_weak)) = tokio::time::timeout_at(deadline, async {
        tokio::join!(
            ac.connect(target, SessionPurpose::MemberBusiness, context()),
            async {
                bc.accept(
                    be.accept().await.unwrap(),
                    SessionPurpose::MemberBusiness,
                    context(),
                )
                .await
            },
            async {
                // Both notifications follow genuine fresh-ACK qualification,
                // before either admission outcome can enter final confirmation.
                let (left, left_ip) = a_control.await.unwrap();
                let (right, right_ip) = b_control.await.unwrap();
                left.open_control_path(b_tcp.clone()).await.unwrap();
                let (left_tcp, right_tcp) = tokio::time::timeout(Duration::from_secs(3), async {
                    let mut left_probe = None;
                    let mut right_probe = None;
                    loop {
                        if left_probe.is_none() {
                            left_probe = left
                                .paths()
                                .iter()
                                .find(|path| {
                                    path.remote_addr()
                                        == &iroh::TransportAddr::Custom(b_tcp.clone())
                                })
                                .and_then(|path| {
                                    path.start_probe().ok().map(|probe| (path.id(), probe))
                                });
                        }
                        if right_probe.is_none() {
                            right_probe = right
                                .paths()
                                .iter()
                                .find(|path| {
                                    path.remote_addr()
                                        == &iroh::TransportAddr::Custom(a_tcp.clone())
                                })
                                .and_then(|path| {
                                    path.start_probe().ok().map(|probe| (path.id(), probe))
                                });
                        }
                        if left_probe
                            .as_ref()
                            .is_some_and(|(_, probe)| probe.is_acknowledged() == Ok(true))
                            && right_probe
                                .as_ref()
                                .is_some_and(|(_, probe)| probe.is_acknowledged() == Ok(true))
                        {
                            break (left_probe.unwrap().0, right_probe.unwrap().0);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("alternate private control has fresh ACKs on both sides");
                assert!(left.qualify_data_path(left_tcp, vec![]).await.is_err());
                assert!(right.qualify_data_path(right_tcp, vec![]).await.is_err());

                for (control, id) in [(&left, left_ip), (&right, right_ip)] {
                    if let Some(path) = control.paths().get(id) {
                        path.close().unwrap();
                    }
                    assert!(control.paths().get(id).is_none());
                    assert!(control.close_reason().is_none());
                }
                // Prove the same restricted M still carries private control;
                // no test-only path mask or ordinary connection hook is needed.
                let exchange = left.open_control_exchange().await.unwrap();
                let format = ControlMessageFormat::Fixed { length: 4 };
                exchange.send_message(format, b"ping").await.unwrap();
                let peer = right.accept_control_exchange().await.unwrap();
                assert_eq!(peer.recv_message(format).await.unwrap(), b"ping");
                peer.send_message(format, b"pong").await.unwrap();
                assert_eq!(exchange.recv_message(format).await.unwrap(), b"pong");
                let weak = (left.weak_handle(), right.weak_handle());
                a_resume.send(()).unwrap();
                b_resume.send(()).unwrap();
                weak
            }
        )
    })
    .await
    .expect("bounded retirement and final admission");
    assert!(
        out.is_err(),
        "retired native permit returned an ordinary handle"
    );
    assert!(
        matches!(rejected, Err(ConnectError::DataPathUnavailable)),
        "retired exact native route must refuse ordinary SDK handle: {rejected:?}"
    );
    assert!(!a_weak.is_open() && !b_weak.is_open());
    let sockets: Vec<_> = ae
        .addr()
        .ip_addrs()
        .chain(be.addr().ip_addrs())
        .copied()
        .collect();
    let tcp_sockets: Vec<_> = [a_tcp, b_tcp]
        .into_iter()
        .map(|address| TcpTransport::socket_addr(&address).unwrap())
        .collect();
    let caller_ms = started.elapsed().as_millis();
    drop((out, rejected, ac, bc));
    let cleanup = std::time::Instant::now();
    tokio::join!(ae.close(), be.close());
    drop((ae, be));
    tokio::join!(a.close(), b.close());
    let tcp_listener_closed = |addrs: &[SocketAddr]| -> Vec<bool> {
        addrs
            .iter()
            .map(|address| {
                matches!(
                    std::net::TcpStream::connect_timeout(address, Duration::from_millis(100)),
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused
                )
            })
            .collect()
    };
    let immediate = socket_release(&sockets);
    let tcp_immediate = tcp_listener_closed(&tcp_sockets);
    let cleanup_ms = cleanup.elapsed().as_millis();
    let (late, tcp_late) = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let late = socket_release(&sockets);
            let tcp_late = tcp_listener_closed(&tcp_sockets);
            if late.iter().all(|released| *released)
                && tcp_late.iter().all(|released| *released)
            {
                break (late, tcp_late);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| (socket_release(&sockets), tcp_listener_closed(&tcp_sockets)));
    assert!(late.iter().all(|released| *released));
    assert!(tcp_late.iter().all(|released| *released));
    use std::sync::atomic::Ordering;
    let outstanding: Vec<_> = [&at, &bt]
        .into_iter()
        .map(|traffic| {
            (
                traffic.outbound_outstanding.load(Ordering::Acquire),
                traffic.inbound_outstanding.load(Ordering::Acquire),
            )
        })
        .collect();
    assert!(outstanding.iter().all(|counts| *counts == (0, 0)));
    println!(
        "{}",
        serde_json::json!({"event":"unified-retirement-refused", "ordinaryHandleReturned":false,
        "callerMs":caller_ms,"cleanupMs":cleanup_ms,"socketReleasedImmediately":immediate,
        "socketReleasedLate":late,"tcpListenerReleasedImmediately":tcp_immediate,
        "tcpListenerReleasedLate":tcp_late,"controlQueuesOutstanding":outstanding})
    );
}

#[tokio::test]
async fn valid_browser_capabilities_without_mutual_data_are_unavailable_not_invalid_control() {
    let (_directory, native, browser_identity_fixture) = admitted_pair().await;
    let native_endpoint = native
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let browser_wire = fault_endpoint(
        &browser_identity_fixture,
        &_directory.path().join("b"),
        Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .unwrap(),
        ControlEnvelopeFixture(4),
    )
    .await;
    let coordinator = native_endpoint.coordinator();
    let started = std::time::Instant::now();
    let (client, server) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            browser_wire.connect(native_endpoint.addr(), MEMBER_ALPN),
            async {
                coordinator
                    .accept(
                        native_endpoint.endpoint().accept().await.unwrap(),
                        SessionPurpose::MemberBusiness,
                        attempt(),
                    )
                    .await
            }
        )
    })
    .await
    .unwrap();
    assert!(client.is_err());
    let unavailable = matches!(&server, Err(ConnectError::DataPathUnavailable));
    println!(
        "{}",
        serde_json::json!({"event":"unified-browser-capabilities-negative",
        "scope":"real protected member wire; no browser or RTC runtime qualification",
        "ordinaryHandleReturned":server.is_ok(),"dataPathUnavailable":unavailable,
        "failure":server.as_ref().err().map(ToString::to_string),"callerMs":started.elapsed().as_millis()})
    );
    drop(coordinator);
    tokio::join!(browser_wire.close(), native_endpoint.close());
    tokio::join!(native.close(), browser_identity_fixture.close());
    assert!(
        unavailable,
        "well-formed browser capabilities require stable DataPathUnavailable: {server:?}"
    );
}

#[derive(Clone, Debug)]
struct PeerClosesPendingMember {
    gate: miopunch_native_probe::admission_gate::AdmissionGate,
    close_self: bool,
    close: Arc<tokio::sync::Notify>,
    entered: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>,
}
impl EndpointHooks for PeerClosesPendingMember {
    async fn after_handshake(
        &self,
        connection: &Connection,
    ) -> iroh::endpoint::AfterHandshakeOutcome {
        if connection.alpn() != MEMBER_ALPN {
            return iroh::endpoint::AfterHandshakeOutcome::Accept;
        }
        if self.close_self {
            self.close.notified().await;
            connection.close(0u32.into(), b"controlled pending peer ended");
            return iroh::endpoint::AfterHandshakeOutcome::Reject {
                error_code: 0u32.into(),
                reason: b"controlled pending peer ended".to_vec(),
            };
        }
        let initially_allowed = self.gate.allows(connection, ProtocolScope::Member);
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(initially_allowed)
            .unwrap();
        connection.closed().await;
        iroh::endpoint::AfterHandshakeOutcome::Reject {
            error_code: 0u32.into(),
            reason: b"controlled pending peer ended".to_vec(),
        }
    }
}

#[tokio::test]
async fn proved_pending_peer_close_is_data_unavailable_not_identity_rejection() {
    let (_directory, a, b) = admitted_pair().await;
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.tcp_direct_disabled = true;
        config.tcp_listen = None;
        node.save_resource_configuration(&config).unwrap();
    }
    let close = Arc::new(tokio::sync::Notify::new());
    let (entered, receiver) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let server = a
        .bind_configured_endpoint_with(
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap()
                .hooks(PeerClosesPendingMember {
                    gate: a.admission_gate(),
                    close_self: false,
                    close: close.clone(),
                    entered: entered.clone(),
                }),
        )
        .await
        .unwrap();
    let client = b
        .bind_configured_endpoint_with(
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap()
                .hooks(PeerClosesPendingMember {
                    gate: b.admission_gate(),
                    close_self: true,
                    close: close.clone(),
                    entered,
                }),
        )
        .await
        .unwrap();
    let dialer = client.coordinator();
    let listener = server.coordinator();
    let address = server.addr();
    let result = async {
        let dialing = dialer.connect(address, SessionPurpose::MemberBusiness, attempt());
        let listening = async {
            listener
                .accept(
                    server.endpoint().accept().await.unwrap(),
                    SessionPurpose::MemberBusiness,
                    attempt(),
                )
                .await
        };
        let cancellation = async {
            assert!(
                receiver.await.unwrap(),
                "existing TLS/member proof must be valid before the close"
            );
            close.notify_one();
        };
        let (client, server, _) = tokio::join!(dialing, listening, cancellation);
        (client, server)
    };
    let (client_result, server_result) = tokio::time::timeout(Duration::from_secs(6), result)
        .await
        .unwrap();
    let correctly_unavailable = matches!(&server_result, Err(ConnectError::DataPathUnavailable));
    assert!(client_result.is_err());
    println!(
        "{}",
        serde_json::json!({"event":"unified-peer-close-negative","initialMemberGate":true,
        "peerClosedPendingM":true,"dataPathUnavailable":correctly_unavailable,"ordinaryHandleReturned":server_result.is_ok(),
        "failure":server_result.as_ref().err().map(ToString::to_string)})
    );
    drop((dialer, listener));
    tokio::join!(client.close(), server.close());
    tokio::join!(a.close(), b.close());
    assert!(
        correctly_unavailable,
        "closed proved M is not an identity violation: {server_result:?}"
    );
}

#[cfg(feature = "rtc-probe")]
#[tokio::test]
async fn stale_rtc_candidate_attempt_on_protected_member_m_is_rejected_before_allocation() {
    let (_directory, native, peer) = admitted_pair().await;
    let rtc = miopunch_native_probe::rtc_transport::RtcTransport::new();
    let native_endpoint = native
        .bind_configured_endpoint_with_rtc(
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap(),
            rtc.clone(),
        )
        .await
        .unwrap();
    let peer_endpoint = fault_endpoint(
        &peer,
        &_directory.path().join("b"),
        Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .unwrap(),
        ControlEnvelopeFixture(5),
    )
    .await;
    let coordinator = native_endpoint.coordinator();
    let started = std::time::Instant::now();
    let (dialing, accepted) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            peer_endpoint.connect(native_endpoint.addr(), MEMBER_ALPN),
            async {
                coordinator
                    .accept(
                        native_endpoint.endpoint().accept().await.unwrap(),
                        SessionPurpose::MemberBusiness,
                        attempt(),
                    )
                    .await
            }
        )
    })
    .await
    .unwrap();
    let correctly_invalid = matches!(&accepted, Err(ConnectError::InvalidControl));
    assert!(dialing.is_err());
    println!(
        "{}",
        serde_json::json!({"event":"unified-stale-rtc-attempt",
        "scope":"real protected member M and native RTC preparation; no browser connectivity claim",
        "ordinaryHandleReturned":accepted.is_ok(),"invalidControl":correctly_invalid,
        "activeRtcAssociations":rtc.active_associations(),"activeRtcPumps":rtc.active_pumps(),
        "callerMs":started.elapsed().as_millis()})
    );
    drop(coordinator);
    tokio::join!(native_endpoint.close(), peer_endpoint.close());
    tokio::join!(native.close(), peer.close());
    assert!(
        correctly_invalid,
        "stale protected attempt must be InvalidControl: {accepted:?}"
    );
    assert_eq!(rtc.active_associations(), 0);
    assert_eq!(rtc.active_pumps(), 0);
}

#[cfg(feature = "rtc-probe")]
#[derive(Debug)]
struct Gathered(tokio::sync::mpsc::Sender<()>);
#[cfg(feature = "rtc-probe")]
#[async_trait::async_trait]
impl webrtc::peer_connection::PeerConnectionEventHandler for Gathered {
    async fn on_ice_gathering_state_change(
        &self,
        state: webrtc::peer_connection::RTCIceGatheringState,
    ) {
        if state == webrtc::peer_connection::RTCIceGatheringState::Complete {
            let _ = self.0.try_send(());
        }
    }
}

/// A controlled authenticated peer answers the SDK's real RTC offer, but
/// withholds the answer on that same protected exchange until after retirement.
#[cfg(feature = "rtc-probe")]
struct DeferredRtcAnswer {
    gate: miopunch_native_probe::admission_gate::AdmissionGate,
    pc: Arc<dyn webrtc::peer_connection::PeerConnection>,
    gathered: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<()>>,
    entered: Mutex<
        Option<tokio::sync::oneshot::Sender<(iroh::endpoint::ControlExchange, serde_json::Value)>>,
    >,
}
#[cfg(feature = "rtc-probe")]
impl std::fmt::Debug for DeferredRtcAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DeferredRtcAnswer")
    }
}
#[cfg(feature = "rtc-probe")]
impl WireFixture for DeferredRtcAnswer {
    async fn run(&self, connection: &ControlConnection) -> std::io::Result<()> {
        use miopunch_native_probe::{rtc_association as protocol, rtc_transport, rtc_wire};
        if connection.alpn() != MEMBER_ALPN {
            return Ok(());
        }
        // The SDK is the QUIC initiator/RTC offerer; reply as a browser-like
        // responder that supports only the RTC data carrier.
        let exchange = connection.accept_control_exchange().await?;
        let nonce = [7; 16];
        let mut frame = [0; 28];
        frame[..4].copy_from_slice(b"MUC1");
        frame[4..11].copy_from_slice(&[1, 1, 2, 2, 8, 8, 2]);
        frame[12..].copy_from_slice(&nonce);
        exchange
            .send_message(
                ControlMessageFormat::LengthPrefixed16 { maximum: 28 },
                &frame,
            )
            .await?;
        let peer = exchange
            .recv_message(ControlMessageFormat::Fixed { length: 30 })
            .await?;
        assert_eq!(&peer[..6], b"\0\x1cMUC1");
        assert_eq!(peer[9], 1, "SDK is the attempt initiator");
        assert_eq!(peer[12], 1, "SDK is the RTC offerer");
        assert_ne!(peer[11] & 8, 0, "SDK permits RTC");
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"miopunch/unified-attempt/1");
        hasher.update(&peer[14..]);
        hasher.update(&nonce);
        let attempt = hex::encode(&hasher.finalize().as_bytes()[..16]);
        let proof = self
            .gate
            .proof_for(connection)
            .ok_or_else(|| std::io::Error::other("fixture member proof absent"))?;
        let context = protocol::attempt_context(
            &attempt,
            proof.scope().network_id(),
            proof.scope().secret_generation(),
            &connection.remote_id().to_string(),
            &connection.id().to_string(),
        );
        let binding = miopunch_native_probe::rtc_probe::binding(connection, context.as_bytes())
            .map_err(std::io::Error::other)?;
        let candidate = connection.accept_control_exchange().await?;
        let request = rtc_wire::read_control(&candidate).await?;
        assert_eq!(request["protocol"], protocol::UNIFIED_RTC_PROTOCOL);
        assert_eq!(request["attempt"], attempt);
        assert_eq!(request["context"], context);
        assert_eq!(request["binding"], binding);
        assert_eq!(request["channel"], protocol::datagram_channel_parameters());
        assert_eq!(request["quicDialer"], connection.remote_id().to_string());
        assert_eq!(request["rtcOfferer"], connection.remote_id().to_string());
        assert_eq!(request["rtcAnswerer"], connection.id().to_string());
        assert_eq!(request["description"]["type"], "offer");
        let peer_rtc = rtc_transport::RtcTransport::new();
        let original = connection.weak_handle();
        let route = peer_rtc.reserve(connection, move || original.is_open())?;
        let remote_route = request["route"]
            .as_str()
            .ok_or_else(|| std::io::Error::other("SDK RTC route absent"))?;
        let remote_route = hex::decode(remote_route).map_err(std::io::Error::other)?;
        route.set_remote(iroh_base::CustomAddr::from_parts(
            rtc_transport::TRANSPORT_ID,
            &remote_route,
        ))?;
        let offer = serde_json::from_value(request["description"].clone())
            .map_err(std::io::Error::other)?;
        self.pc
            .set_remote_description(offer)
            .await
            .map_err(std::io::Error::other)?;
        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(std::io::Error::other)?;
        self.pc
            .set_local_description(answer)
            .await
            .map_err(std::io::Error::other)?;
        self.gathered
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| std::io::Error::other("answer ICE gathering ended"))?;
        let answer = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| std::io::Error::other("real RTC answer absent"))?;
        let response = serde_json::json!({
            "kind":"answer", "attempt":attempt, "binding":binding,
            "channel":protocol::datagram_channel_parameters(), "description":answer,
            "route":hex::encode(route.local_addr().data()), "authorizationRevision":0, "resourceRevision":0,
        });
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send((candidate, response))
            .map_err(|_| std::io::Error::other("answer observer dropped"))?;
        connection.closed().await;
        drop(route);
        assert_eq!(peer_rtc.active_associations(), 0);
        assert_eq!(peer_rtc.active_pumps(), 0);
        Err(std::io::Error::other("controlled late RTC answer retired"))
    }
}

#[cfg(feature = "rtc-probe")]
async fn exchange_healthy_stream(
    send: &mut iroh::endpoint::SendStream,
    recv: &mut iroh::endpoint::RecvStream,
    reply: &mut iroh::endpoint::SendStream,
    request: &mut iroh::endpoint::RecvStream,
    message: &[u8],
) {
    tokio::time::timeout(Duration::from_secs(2), async {
        send.write_all(message).await.unwrap();
        let mut received = vec![0; message.len()];
        request.read_exact(&mut received).await.unwrap();
        assert_eq!(received, message);
        reply.write_all(message).await.unwrap();
        recv.read_exact(&mut received).await.unwrap();
        assert_eq!(received, message);
    })
    .await
    .expect("bounded healthy stream exchange");
}

#[cfg(feature = "rtc-probe")]
#[tokio::test]
async fn cancel_or_timeout_after_real_rtc_answer_retires_candidate_and_late_answer_cannot_revive_it()
 {
    use miopunch_native_probe::{rtc_association as protocol, rtc_wire};
    use webrtc::{
        data_channel::RTCDataChannelInit,
        peer_connection::{PeerConnection, PeerConnectionBuilder},
    };
    let (directory, a, b) = admitted_pair().await;
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.tcp_direct_disabled = true;
        config.tcp_listen = None;
        node.save_resource_configuration(&config).unwrap();
    }
    // Register the RTC carrier before opening the healthy member session.
    let ae = a
        .bind_configured_endpoint_with_rtc(
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap(),
            miopunch_native_probe::rtc_transport::RtcTransport::new(),
        )
        .await
        .unwrap();
    let be = b
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let (ac, bc) = (ae.coordinator(), be.coordinator());
    let (healthy, healthy_peer) = tokio::join!(
        ac.connect(be.addr(), SessionPurpose::MemberBusiness, attempt()),
        async {
            bc.accept(
                be.endpoint().accept().await.unwrap(),
                SessionPurpose::MemberBusiness,
                attempt(),
            )
            .await
        }
    );
    let (healthy, healthy_peer) = (healthy.unwrap(), healthy_peer.unwrap());
    let stable = (healthy.stable_id(), healthy_peer.stable_id());
    let (mut send, mut recv, mut reply, mut request) =
        tokio::time::timeout(Duration::from_secs(2), async {
            let (mut send, recv) = healthy.open_bi().await.unwrap();
            send.write_all(b"open").await.unwrap();
            let (reply, mut request) = healthy_peer.accept_bi().await.unwrap();
            let mut opening = [0; 4];
            request.read_exact(&mut opening).await.unwrap();
            assert_eq!(&opening, b"open");
            (send, recv, reply, request)
        })
        .await
        .expect("bounded healthy stream setup");
    for cancel in [true, false] {
        exchange_healthy_stream(&mut send, &mut recv, &mut reply, &mut request, b"before").await;
        let (gathered, gathered_rx) = tokio::sync::mpsc::channel(1);
        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<SocketAddr>().unwrap()])
                .with_handler(Arc::new(Gathered(gathered)))
                .build()
                .await
                .unwrap(),
        );
        let channel = pc
            .create_data_channel(
                protocol::DATAGRAM_CHANNEL_LABEL,
                Some(RTCDataChannelInit {
                    ordered: false,
                    max_retransmits: Some(0),
                    negotiated: Some(0),
                    protocol: protocol::DATAGRAM_CHANNEL_PROTOCOL.into(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let (entered, receiver) = tokio::sync::oneshot::channel();
        let rtc = miopunch_native_probe::rtc_transport::RtcTransport::new();
        let server = a
            .bind_configured_endpoint_with_rtc(
                Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                    .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                    .unwrap(),
                rtc.clone(),
            )
            .await
            .unwrap();
        let peer = fault_endpoint(
            &b,
            &directory.path().join("b"),
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap(),
            DeferredRtcAnswer {
                gate: b.admission_gate(),
                pc: pc.clone(),
                gathered: tokio::sync::Mutex::new(gathered_rx),
                entered: Mutex::new(Some(entered)),
            },
        )
        .await;
        let address = iroh::EndpointAddr::from_parts(
            peer.id(),
            peer.addr()
                .addrs
                .into_iter()
                .filter(|addr| matches!(addr, iroh::TransportAddr::Ip(ip) if ip.is_ipv4())),
        );
        let token = tokio_util::sync::CancellationToken::new();
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(16);
        let coordinator = server.coordinator().with_member_contacts(None);
        let cancellation = token.clone();
        let dialing = tokio::spawn(async move {
            coordinator
                .connect(
                    address,
                    SessionPurpose::MemberBusiness,
                    AttemptContext::new(deadline, cancellation),
                )
                .await
        });
        let peer_endpoint = peer.clone();
        let accepting = tokio::spawn(async move { peer_endpoint.accept().await.unwrap().await });
        let (late_exchange, late_answer) = tokio::time::timeout(Duration::from_secs(14), receiver)
            .await
            .expect("real answer generated before the caller deadline")
            .unwrap();
        assert_eq!(
            rtc.active_associations(),
            1,
            "SDK owns a real pending RTC route"
        );
        assert_eq!(rtc.active_pumps(), 0, "withheld answer cannot open a pump");
        let started = std::time::Instant::now();
        if cancel {
            token.cancel();
        }
        let result = tokio::time::timeout(Duration::from_secs(18), dialing)
            .await
            .unwrap()
            .unwrap();
        if cancel {
            assert!(
                matches!(result, Err(ConnectError::Cancelled)),
                "SDK caller must observe cancellation: {result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(ConnectError::DeadlineExceeded)),
                "SDK caller must observe its deadline: {result:?}"
            );
        }
        let peer_result = tokio::time::timeout(Duration::from_secs(2), accepting)
            .await
            .unwrap()
            .unwrap();
        assert!(
            peer_result.is_err(),
            "peer cannot receive an ordinary handle either"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while rtc.active_associations() != 0 || rtc.active_pumps() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("canceled RTC association and pump are retired");
        assert!(
            rtc_wire::write_control(&late_exchange, &late_answer)
                .await
                .is_err(),
            "late answer must not enter the retired protected exchange"
        );
        assert_eq!(rtc.active_associations(), 0);
        assert_eq!(rtc.active_pumps(), 0);
        exchange_healthy_stream(&mut send, &mut recv, &mut reply, &mut request, b"after").await;
        assert_eq!((healthy.stable_id(), healthy_peer.stable_id()), stable);
        println!(
            "{}",
            serde_json::json!({"event":"unified-rtc-abort-after-answer", "cancel":cancel,
            "answerBoundToCurrentAttempt":true, "ordinaryHandlesReturned":false, "lateAnswerRejected":true,
            "activeRtcAssociations":rtc.active_associations(), "activeRtcPumps":rtc.active_pumps(),
            "healthyOriginalStreamMatched":true, "afterAnswerMs":started.elapsed().as_millis()})
        );
        drop((late_exchange, channel));
        pc.close().await.unwrap();
        tokio::join!(server.close(), peer.close());
    }
    drop((send, recv, reply, request));
    healthy.close(0u32.into(), b"done");
    healthy_peer.close(0u32.into(), b"done");
    drop((healthy, healthy_peer, ac, bc));
    tokio::join!(ae.close(), be.close());
    tokio::join!(a.close(), b.close());
}

#[path = "../support/contact_broker.rs"]
#[allow(dead_code)]
mod contact_override_broker;

#[tokio::test]
async fn contact_override_cannot_borrow_another_facility_permission_at_same_native_url() {
    use miopunch_native_probe::{
        mqtt_datagram::MqttFacility,
        mqtt_transport::{MqttTransport, Traffic},
        resources::{Resource, ResourceUse},
    };
    use std::{collections::BTreeSet, sync::atomic::Ordering};

    let dir = tempfile::tempdir().unwrap();
    let node = NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    let broker = contact_override_broker::Broker::new().await;
    let native_url = format!("mqtt://{}/", broker.address);
    let a = MqttFacility::new(
        "facility-a".into(),
        native_url.clone(),
        "wss://a.invalid/mqtt".into(),
    )
    .unwrap();
    let b = MqttFacility::new(
        "facility-b".into(),
        native_url.clone(),
        "wss://b.invalid/mqtt".into(),
    )
    .unwrap();
    let unknown = MqttFacility::new(
        "facility-c".into(),
        native_url.clone(),
        "wss://c.invalid/mqtt".into(),
    )
    .unwrap();
    let remapped_b = MqttFacility::new(
        b.logical_id.clone(),
        native_url.clone(),
        "wss://changed-b.invalid/mqtt".into(),
    )
    .unwrap();
    let mut config = node.resource_configuration().unwrap();
    config.replacement = Some(vec![Resource {
        url: native_url,
        uses: BTreeSet::from([ResourceUse::Signaling]),
        limitation: "owned loopback permission regression".into(),
    }]);
    config.mqtt_facilities = vec![a.clone(), b.clone()];
    let reserve = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let udp_address = reserve.local_addr().unwrap();
    drop(reserve);
    let builder = || {
        Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr(udp_address)
            .unwrap()
    };
    let mut denied_cases = Vec::new();
    for (name, disabled, facility) in [
        ("wss-disabled", a.wss_url.clone(), Some(&a)),
        ("logical-id-disabled", a.logical_id.clone(), Some(&a)),
        ("unsaved-descriptor", a.wss_url.clone(), Some(&unknown)),
        (
            "same-id-changed-wss-descriptor",
            a.wss_url.clone(),
            Some(&remapped_b),
        ),
        (
            "raw-cannot-borrow-mapped-permission",
            a.wss_url.clone(),
            None,
        ),
    ] {
        config.disabled = BTreeSet::from([(disabled, ResourceUse::Signaling)]);
        node.save_resource_configuration(&config).unwrap();
        let traffic = Arc::new(Traffic::default());
        // Empty constructor policy deliberately defers consent to the actual
        // saved-policy SDK bind entrance rather than testing constructor refusal.
        let contact = Arc::new(match facility {
            Some(facility) => {
                MqttTransport::from_facility(facility, &[], traffic.clone(), None).unwrap()
            }
            None => MqttTransport::new(broker.address, traffic.clone()),
        });
        let before = broker.connections.load(Ordering::SeqCst);
        let result = node
            .bind_configured_endpoint_with_contact(builder(), contact.clone())
            .await;
        let denied = result.as_ref().err().is_some_and(|error| {
            matches!(error, miopunch_native_probe::native_network::NodeError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
        });
        let no_driver_started = traffic.snapshot()["driver_active"] == 0;
        if let Ok(endpoint) = result {
            // Retire the incorrectly accepted red path before any assertion.
            let _ = tokio::time::timeout(Duration::from_secs(1), contact.wait_ready()).await;
            endpoint.close().await;
            contact.wait_driver_closed().await.unwrap();
        }
        let sockets = broker.no_sockets().await;
        let no_broker_socket = broker.connections.load(Ordering::SeqCst) == before;
        let udp_released = std::net::UdpSocket::bind(udp_address).is_ok();
        println!(
            "{}",
            serde_json::json!({"event":"contact-override-permission","case":name,"denied":denied,"noDriverStarted":no_driver_started,"noBrokerSocket":no_broker_socket,"brokerImmediateEmpty":sockets.immediate_empty,"brokerLateEmpty":sockets.late_empty,"udpReleased":udp_released})
        );
        denied_cases.push((
            name,
            denied && no_driver_started && no_broker_socket && udp_released,
        ));
    }
    config.disabled = BTreeSet::from([(a.wss_url.clone(), ResourceUse::Signaling)]);
    node.save_resource_configuration(&config).unwrap();
    let permitted = Arc::new(
        MqttTransport::from_facility(&b, &[], Arc::new(Traffic::default()), None).unwrap(),
    );
    let endpoint = node
        .bind_configured_endpoint_with_contact(builder(), permitted.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), permitted.wait_ready())
        .await
        .unwrap()
        .unwrap();
    let allowed_b_ready = permitted.route().is_ok();
    endpoint.close().await;
    permitted.wait_driver_closed().await.unwrap();
    let b_retired = broker.no_sockets().await;
    let udp_released_after_b = std::net::UdpSocket::bind(udp_address).is_ok();

    // Preserve the explicit URL-policy legacy path when there is no facility
    // mapping to borrow, and still reject that raw resource once disabled.
    config.mqtt_facilities.clear();
    config.disabled.clear();
    node.save_resource_configuration(&config).unwrap();
    let raw = Arc::new(MqttTransport::new(
        broker.address,
        Arc::new(Traffic::default()),
    ));
    let endpoint = node
        .bind_configured_endpoint_with_contact(builder(), raw.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), raw.wait_ready())
        .await
        .unwrap()
        .unwrap();
    let unmapped_raw_ready = raw.route().is_ok();
    endpoint.close().await;
    raw.wait_driver_closed().await.unwrap();
    let raw_retired = broker.no_sockets().await;
    config.disabled = BTreeSet::from([(
        format!("mqtt://{}/", broker.address),
        ResourceUse::Signaling,
    )]);
    node.save_resource_configuration(&config).unwrap();
    let raw_denied = node
        .bind_configured_endpoint_with_contact(
            builder(),
            Arc::new(MqttTransport::new(
                broker.address,
                Arc::new(Traffic::default()),
            )),
        )
        .await
        .is_err();
    node.close().await;
    broker.close().await;
    println!(
        "{}",
        serde_json::json!({"event":"contact-override-neighbor-policy","allowedBReady":allowed_b_ready,"allowedBRetiredLate":b_retired.late_empty,"udpReleasedAfterB":udp_released_after_b,"unmappedRawReady":unmapped_raw_ready,"unmappedRawRetiredLate":raw_retired.late_empty,"disabledRawDenied":raw_denied})
    );
    assert!(
        denied_cases.iter().all(|(_, passed)| *passed),
        "saved policy bypass: {denied_cases:?}"
    );
    assert!(allowed_b_ready && b_retired.late_empty && udp_released_after_b);
    assert!(unmapped_raw_ready && raw_retired.late_empty && raw_denied);
}

#[path = "../support/relay_contact_broker.rs"]
mod relay_contact_broker;

#[test]
fn first_member_admission_preserves_nat_budget_deferral_across_a_rebind() {
    crate::common::run_with_large_stack("rtc-first-member-admission", || async {
        use miopunch_native_probe::{
            control_session::ControlSession,
            mqtt_transport::{MqttTransport, Traffic},
            resources::{Resource, ResourceContactError, ResourceUse},
        };
        let (_directory, a, b) = admitted_pair().await;
        for node in [&a, &b] {
            let mut config = node.resource_configuration().unwrap();
            config.tcp_direct_disabled = true;
            config.tcp_listen = None;
            node.save_resource_configuration(&config).unwrap();
        }
        let old_a = a
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let old_b = b
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (client, server) = tokio::join!(old_a.connect(old_b.addr(), MEMBER_ALPN), async {
            old_b
                .coordinator()
                .accept(
                    old_b.endpoint().accept().await.unwrap(),
                    SessionPurpose::MemberBusiness,
                    attempt(),
                )
                .await
        },);
        let (client, server) = (client.unwrap(), server.unwrap());
        let control =
            ControlSession::with_data_handoff(old_b.endpoint().control_handle(&server), |_| async {
                panic!("holding observation evidence never releases business");
            });
        let held = b
            .control_udp()
            .observe(&control, &b.admission_gate())
            .await
            .unwrap();

        let broker = relay_contact_broker::Broker::new().await;
        for node in [&a, &b] {
            let mut config = node.resource_configuration().unwrap();
            config.replacement = Some(vec![Resource {
                url: format!("mqtt://{}/", broker.address),
                uses: [ResourceUse::Signaling].into(),
                limitation: "owned control-only broker".into(),
            }]);
            config.tcp_direct_disabled = true;
            config.member_data_relay_disabled = true;
            node.save_resource_configuration(&config).unwrap();
        }
        let builder = || {
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .clear_ip_transports()
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        };
        let contact = || {
            Arc::new(MqttTransport::new(
                broker.address,
                Arc::new(Traffic::default()),
            ))
        };
        let (at, bt) = (contact(), contact());
        let a_endpoint = a
            .bind_configured_endpoint_with_contact(builder(), at.clone())
            .await
            .unwrap();
        let b_endpoint = b
            .bind_configured_endpoint_with_contact(builder(), bt.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(at.wait_ready(), bt.wait_ready()).unwrap();
        })
        .await
        .unwrap();
        let target = iroh::EndpointAddr::new(b_endpoint.endpoint().id()).with_addrs([
            iroh::TransportAddr::Custom(MqttTransport::address(&bt.route().unwrap()).unwrap()),
        ]);
        for peer_deferred in [true, false] {
            let (result, accepted) =
                tokio::join!(a_endpoint.connect(target.clone(), MEMBER_ALPN), async {
                    b_endpoint
                        .coordinator()
                        .accept(
                            tokio::time::timeout(
                                Duration::from_secs(4),
                                b_endpoint.endpoint().accept(),
                            )
                            .await
                            .unwrap()
                            .unwrap(),
                            SessionPurpose::MemberBusiness,
                            attempt(),
                        )
                        .await
                },);
            assert!(
                matches!(result, Err(ResourceContactError::PathBudget(ConnectError::PathDeferred { remote })) if remote == peer_deferred),
                "{result:?}"
            );
            // The first outward Remote is only emitted after reading the peer's
            // scoped deferral. Its failed restricted connection can close before
            // the listener's pending admission future finishes settling.
            assert!(
                matches!(
                    accepted,
                    Err(ConnectError::PathDeferred { remote: false }
                        | ConnectError::DataPathUnavailable)
                ),
                "{accepted:?}"
            );
        }
        assert!(held.is_current());
        streams(&client, &server).await;
        drop(held);
        drop(control);
        tokio::join!(
            old_a.close(),
            old_b.close(),
            a_endpoint.close(),
            b_endpoint.close()
        );
        tokio::join!(a.close(), b.close());
        broker.close().await;
    });
}

#[tokio::test]
async fn late_home_relay_connection_after_mqtt_ready_preserves_the_same_sdk_member() {
    use miopunch_native_probe::{
        mqtt_transport::{MqttTransport, Traffic},
        resources::{Resource, ResourceUse},
    };
    use n0_watcher::Watcher;
    use std::collections::BTreeSet;
    let mut outcomes = Vec::new();
    for cold in [false, true] {
        let (_directory, a, b) = admitted_pair().await;
    for node in [&a, &b] {
        let mut config = node.resource_configuration().unwrap();
        config.tcp_direct_disabled = true;
        config.tcp_listen = None;
        node.save_resource_configuration(&config).unwrap();
    }
        let broker = relay_contact_broker::Broker::new().await;
        let mut relay_config = iroh_relay::server::ServerConfig::default();
        relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let relay = iroh_relay::server::Server::spawn(relay_config)
            .await
            .unwrap();
        let backend = relay.http_url().unwrap();
        let gate = relay_contact_broker::RelayGate::new(
            (Ipv4Addr::LOCALHOST, backend.port().unwrap()).into(),
        )
        .await;
        let relay_url: iroh::RelayUrl = format!("http://{}/", gate.address).parse().unwrap();
        for node in [&a, &b] {
            let mut config = node.resource_configuration().unwrap();
            config.replacement = Some(vec![
                Resource {
                    url: format!("mqtt://{}/", broker.address),
                    uses: BTreeSet::from([ResourceUse::Signaling]),
                    limitation: "owned routed MQTT SDK fault fixture".into(),
                },
                Resource {
                    url: relay_url.to_string(),
                    uses: BTreeSet::from([ResourceUse::DataRelay]),
                    limitation: "owned actual Iroh relay timing fixture".into(),
                },
            ]);
            config.udp_direct_disabled = true;
            config.tcp_direct_disabled = true;
            config.member_data_relay_disabled = true;
            config.disabled_uses.insert(ResourceUse::Observation);
            node.save_resource_configuration(&config).unwrap();
        }
        let bt = Arc::new(MqttTransport::new(
            broker.address,
            Arc::new(Traffic::default()),
        ));
        let capture = Arc::new(Mutex::new(None));
        let be = b
            .bind_configured_endpoint_with_contact(
                Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                    .hooks(CaptureRestrictedConnection(capture.clone())),
                bt.clone(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), bt.wait_ready())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), be.endpoint().online())
            .await
            .unwrap();
        if cold {
            gate.hold_new();
        }
        let at = Arc::new(MqttTransport::new(
            broker.address,
            Arc::new(Traffic::default()),
        ));
        let ae = a
            .bind_configured_endpoint_with_contact(
                Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled),
                at.clone(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), at.wait_ready())
            .await
            .unwrap()
            .unwrap();
        if !cold {
            tokio::time::timeout(Duration::from_secs(2), ae.endpoint().online())
                .await
                .unwrap();
        }
        let a_initial = ae.endpoint().addr().relay_urls().count();
        let b_initial = be.endpoint().addr().relay_urls().count();
        let initial_connected = [ae.endpoint(), be.endpoint()].map(|endpoint| {
            endpoint
                .home_relay_status()
                .get()
                .iter()
                .any(|status| status.is_connected())
        });
        let no_ip_sockets =
            ae.endpoint().bound_sockets().is_empty() && be.endpoint().bound_sockets().is_empty();
        let fixture_matched =
            a_initial == 1 && b_initial == 1 && initial_connected == [!cold, true] && no_ip_sockets;
        let target =
            iroh::EndpointAddr::new(be.endpoint().id()).with_addrs([iroh::TransportAddr::Custom(
                MqttTransport::address(&bt.route().unwrap()).unwrap(),
            )]);
        let started = std::time::Instant::now();
        let deadline = n0_future::time::Instant::now() + Duration::from_secs(2);
        let release = async {
            if cold {
                let _ = tokio::time::timeout(Duration::from_secs(1), async {
                    while capture.lock().unwrap().is_none() {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                gate.release();
            }
        };
        let coordinator_a = ae.coordinator();
        let coordinator_b = be.coordinator();
        let (outgoing, incoming, _) = tokio::join!(
            coordinator_a.connect(
                target,
                SessionPurpose::MemberBusiness,
                AttemptContext::new(deadline, tokio_util::sync::CancellationToken::new())
            ),
            async {
                let incoming = tokio::time::timeout(Duration::from_secs(2), be.endpoint().accept())
                    .await
                    .map_err(|_| ConnectError::DeadlineExceeded)?
                    .ok_or(ConnectError::DataPathUnavailable)?;
                coordinator_b
                    .accept(
                        incoming,
                        SessionPurpose::MemberBusiness,
                        AttemptContext::new(deadline, tokio_util::sync::CancellationToken::new()),
                    )
                    .await
            },
            release,
        );
        let caller_ms = started.elapsed().as_millis();
        let success = outgoing.is_ok() && incoming.is_ok();
        let mut matched = false;
        let mut selected_relay = false;
        let mut gate_checked = false;
        if let (Ok(outgoing), Ok(incoming)) = (&outgoing, &incoming) {
            streams(outgoing, incoming).await;
            matched = outgoing.remote_id().as_bytes() == b.status().node_id.as_bytes()
                && incoming.remote_id().as_bytes() == a.status().node_id.as_bytes();
            selected_relay = [outgoing, incoming].iter().all(|connection| {
                connection
                    .paths()
                    .iter()
                    .any(|path| path.is_selected() && path.is_relay())
            });
            gate_checked = a.admission_gate().allows(outgoing, ProtocolScope::Member)
                && b.admission_gate().allows(incoming, ProtocolScope::Member);
            outgoing.close(0u32.into(), b"owned relay regression finished");
            incoming.close(0u32.into(), b"owned relay regression finished");
        }
        println!(
            "{}",
            serde_json::json!({"event":"cold-relay-sdk-result","scope":"two reopened native SDK members with owned MQTT and actual Iroh relay; no browser/public claim","coldHome":cold,"initialHomeCounts":[a_initial,b_initial],"initialHomeConnected":initial_connected,"noIpObservationSockets":no_ip_sockets,"fixtureMatched":fixture_matched,"endHomeCounts":[ae.endpoint().addr().relay_urls().count(),be.endpoint().addr().relay_urls().count()],"memberHandlesReturned":success,"identityMatched":matched,"gateChecked":gate_checked,"selectedRelay":selected_relay,"callerMs":caller_ms,"callerBudgetMs":2000,"clientError":outgoing.as_ref().err().map(ToString::to_string),"serverError":incoming.as_ref().err().map(ToString::to_string)})
        );
        drop((outgoing, incoming));
        capture.lock().unwrap().take();
        let cleanup = std::time::Instant::now();
        tokio::join!(ae.close(), be.close());
        let (driver_a, driver_b) = tokio::join!(at.wait_driver_closed(), bt.wait_driver_closed());
        driver_a.unwrap();
        driver_b.unwrap();
        tokio::join!(a.close(), b.close());
        let retirement = relay_contact_broker::retired(&broker, &gate).await;
        let driver_zero = at.traffic().snapshot()["driver_active"] == 0
            && bt.traffic().snapshot()["driver_active"] == 0;
        println!(
            "{}",
            serde_json::json!({"event":"cold-relay-sdk-cleanup","coldHome":cold,"cleanupMs":cleanup.elapsed().as_millis(),"socketsImmediateEmpty":retirement.0,"socketSettleMs":retirement.1,"socketsLateEmpty":retirement.2,"driversZero":driver_zero,"forced":false})
        );
        gate.close().await;
        broker.close().await;
        relay.shutdown().await.unwrap();
        outcomes.push((
            cold,
            success
                && matched
                && selected_relay
                && gate_checked
                && retirement.2
                && driver_zero
                && fixture_matched,
        ));
    }
    assert!(
        outcomes.iter().all(|(_, passed)| *passed),
        "a relay becoming available within the original caller budget must retain the original SDK member: {outcomes:?}"
    );
}

#[tokio::test]
async fn incoming_receipt_clock_survives_alpn_classification_and_reaches_admission_hook() {
    #[derive(Debug)]
    struct ClockHook(Arc<Mutex<Option<n0_future::time::Instant>>>);
    impl EndpointHooks for ClockHook {
        async fn after_handshake(
            &self,
            connection: &Connection,
        ) -> iroh::endpoint::AfterHandshakeOutcome {
            *self.0.lock().unwrap() = connection.caller_deadline();
            iroh::endpoint::AfterHandshakeOutcome::Accept
        }
    }
    const ALPN: &[u8] = b"mio77/incoming-clock-unit/1";
    let observed = Arc::new(Mutex::new(None));
    let client = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .clear_relay_transports()
        .bind()
        .await
        .unwrap();
    let server = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .clear_relay_transports()
        .alpns(vec![ALPN.to_vec()])
        .hooks(ClockHook(observed.clone()))
        .bind()
        .await
        .unwrap();
    let expected = Arc::new(Mutex::new(None));
    let captured = expected.clone();
    let (outgoing, incoming) = tokio::join!(client.connect(server.addr(), ALPN), async {
        let incoming = server.accept().await.unwrap();
        let received = incoming.received_at();
        let deadline = received + Duration::from_secs(5);
        *captured.lock().unwrap() = Some(deadline);
        let mut accepting = incoming.with_caller_deadline(deadline).accept().unwrap();
        assert_eq!(accepting.received_at(), received);
        assert_eq!(accepting.alpn().await.unwrap(), ALPN);
        assert_eq!(accepting.received_at(), received);
        let connection = accepting.await.unwrap();
        assert_eq!(connection.caller_deadline(), Some(deadline));
        connection
    });
    let outgoing = outgoing.unwrap();
    assert_eq!(*observed.lock().unwrap(), *expected.lock().unwrap());
    outgoing.close(0u32.into(), b"clock fixture ended");
    incoming.close(0u32.into(), b"clock fixture ended");
    tokio::join!(client.close(), server.close());
}

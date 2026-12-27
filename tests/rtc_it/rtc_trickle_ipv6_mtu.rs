//! Integration tests for WebRTC 0.21.5 stabilization:
//! (a) Dual-stack IPv6 ICE candidates & domain STUN URLs in `rtc_ice_profile`,
//! (b) Incremental Trickle ICE fast establishment & pre-SRD candidate buffering,
//! (c) Per-path `miortc` 1160B inner `noq` PLPMTU cap vs native UDP >= 1200B,
//! (d) >= 4 MiB high-throughput stream burst over the 512 KiB SCTP window without deadlocks.

use bytes::BytesMut;
use futures_util::future::poll_fn;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{
        AdmissionOutcome, ControlConfirmation, ControlConnection, ControlMessageFormat,
        EndpointAdmission, RestrictedEndpoint, presets,
    },
};
use iroh_base::CustomAddr;
use miocube_native::{
    rtc_association::{
        CHANNEL_ID, DATAGRAM_CHANNEL_LABEL, DATAGRAM_CHANNEL_PROTOCOL, MIORTC_PLPMTU_CAP,
        QUEUE_BYTES,
    },
    rtc_ice_profile::{RtcIceProfile, ice_servers_from_observation_rules},
    rtc_probe::{LocalIceSignal, PINNED_DTLS_CIPHER_SUITES, peer_with_trickle_and_loopback},
    rtc_transport::{RtcDatagramIo, RtcRouteLease, RtcTransport, TRANSPORT_ID},
    rtc_wire::{
        RtcTrickleFrame, TrickleCandidateBuffer, end_of_candidates_value, parse_trickle_frame,
        trickle_candidate_value,
    },
};
use miocube_types::network_policy::{
    CustomNodeCapability, CustomNodeSpec, ObservationRule, ObservationTransportKind,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit},
    peer_connection::{CipherSuiteId, PeerConnection, RTCIceCandidateInit},
};

const MTU_TEST_ALPN: &[u8] = b"miocube/rtc-trickle-ipv6-mtu-test/1";
const BURST_TEST_ALPN: &[u8] = b"miocube/rtc-4mib-burst-test/1";

// ---------------------------------------------------------------------------
// (a) Dual-stack IPv6 host/srflx/relay candidates & domain STUN URLs
// ---------------------------------------------------------------------------

#[test]
fn ipv6_candidates_and_domain_stun_urls_accepted_by_rtc_ice_profile() {
    let profile = RtcIceProfile {
        stun_servers: vec![
            "stun:stun.cloudflare.com:3478".into(),
            "stun:stun.l.google.com:19302".into(),
            "stun:[2001:db8::10]:3478".into(),
        ],
        candidate_addresses: vec![],
        local_bind_addresses: vec![],
    };
    profile.validate().expect("domain and IPv6 STUN servers must validate");

    // Default native bind addresses must cover dual-stack IPv4 + IPv6 wildcards.
    assert_eq!(
        profile.native_bind_addresses(),
        vec![
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        ]
    );

    // Normalized observation resources preserve domain and bracketed IPv6 syntax.
    assert_eq!(
        profile.observation_resources().unwrap(),
        vec![
            "stun://stun.cloudflare.com:3478/",
            "stun://stun.l.google.com:19302/",
            "stun://[2001:db8::10]:3478/",
        ]
    );
    assert!(
        profile
            .check_allowed(&["stun://STUN.CLOUDFLARE.COM:3478/".into()])
            .is_err(),
        "disabled domain STUN rule must be enforced case-insensitively"
    );

    // Global unicast IPv6, ULA IPv6, IPv4 host/srflx/relay candidates pass;
    // link-local, unspecified, multicast, and IPv4-mapped IPv6 are filtered/rejected.
    let mixed_sdp = concat!(
        "v=0\r\n",
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
        "a=candidate:1 1 udp 2122260223 2001:db8::42 50001 typ host\r\n",
        "a=candidate:2 1 udp 2122194687 fd12:3456:789a::1 50002 typ host\r\n",
        "a=candidate:3 1 udp 1686052607 2400:3200::1 50003 typ srflx raddr 2001:db8::42 rport 50001\r\n",
        "a=candidate:4 1 udp 2122129151 198.51.100.7 50004 typ host\r\n",
        "a=candidate:5 1 udp 2122063615 fe80::1 50005 typ host\r\n",
        "a=candidate:6 1 udp 2121998079 :: 50006 typ host\r\n",
        "a=candidate:7 1 udp 2121932543 ff02::1 50007 typ host\r\n",
        "a=candidate:8 1 udp 2121867007 ::ffff:192.0.2.1 50008 typ host\r\n",
    );
    let filtered = profile.local_sdp(mixed_sdp).expect("local_sdp must succeed");
    assert!(filtered.contains("2001:db8::42"));
    assert!(filtered.contains("fd12:3456:789a::1"));
    assert!(filtered.contains("2400:3200::1"));
    assert!(filtered.contains("198.51.100.7"));
    assert!(!filtered.contains("fe80::1"));
    assert!(!filtered.contains(" :: 50006"));
    assert!(!filtered.contains("ff02::1"));
    assert!(!filtered.contains("::ffff:192.0.2.1"));
    profile
        .check_remote_sdp(&filtered)
        .expect("filtered dual-stack SDP must pass remote check");

    // Direct candidate-level trickle validation.
    assert!(
        profile
            .allow_local_candidate("candidate:1 1 udp 2122260223 2001:db8::42 50001 typ host")
            .unwrap()
    );
    assert!(
        profile
            .allow_local_candidate(
                "candidate:3 1 udp 1686052607 2400:3200::1 50003 typ srflx raddr 2001:db8::42 rport 50001"
            )
            .unwrap()
    );
    assert!(
        !profile
            .allow_local_candidate("candidate:5 1 udp 2122063615 fe80::1 50005 typ host")
            .unwrap()
    );
    assert!(
        profile
            .check_remote_candidate("candidate:2 1 udp 2122194687 fd12:3456:789a::1 50002 typ host")
            .is_ok()
    );
    assert!(
        profile
            .check_remote_candidate("candidate:5 1 udp 2122063615 fe80::1 50005 typ host")
            .is_err()
    );
    assert!(
        profile
            .check_remote_candidate("candidate:8 1 udp 2121867007 ::ffff:192.0.2.1 50008 typ host")
            .is_err()
    );

    // ObservationRule -> STUN ICE server list in user priority order.
    let custom_nodes = vec![CustomNodeSpec {
        id: "corp-stun".into(),
        label: Some("Corp STUN".into()),
        url: "stun://stun.corp.example:3478/".into(),
        auth_token: None,
        capabilities: [CustomNodeCapability::Observation].into_iter().collect(),
    }];
    let rules = vec![
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://stun.cloudflare.com:3478".into(),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://stun.l.google.com:19302".into(),
            enabled: false,
        },
        ObservationRule {
            kind: ObservationTransportKind::HttpsObserve,
            url: "https://checkip.example/".into(),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://stun.corp.example:3478/".into(),
            enabled: true,
        },
        ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun://[2001:db8::20]:3478".into(),
            enabled: true,
        },
    ];
    let extracted = ice_servers_from_observation_rules(&rules, &custom_nodes);
    assert_eq!(
        extracted,
        vec![
            "stun:stun.cloudflare.com:3478",
            "stun:stun.corp.example:3478",
            "stun:[2001:db8::20]:3478",
        ]
    );
    let from_rules = RtcIceProfile::from_observation_rules(&rules, &custom_nodes);
    from_rules
        .validate()
        .expect("profile built from observation rules must validate");
    assert_eq!(from_rules.stun_servers, extracted);

    // Explicit allowlist accepts IPv6 addresses too.
    let pinned_v6 = RtcIceProfile {
        stun_servers: vec!["stun:[2001:db8::20]:3478".into()],
        candidate_addresses: vec![IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42))],
        local_bind_addresses: vec![IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42))],
    };
    pinned_v6.validate().expect("explicit IPv6 allowlist must validate");
    assert!(
        pinned_v6
            .allow_local_candidate("candidate:1 1 udp 2122260223 2001:db8::42 50001 typ host")
            .unwrap()
    );
    assert!(
        !pinned_v6
            .allow_local_candidate("candidate:2 1 udp 2122194687 fd12:3456:789a::1 50002 typ host")
            .unwrap()
    );
}

// ---------------------------------------------------------------------------
// Shared helper: open a negotiated unordered WebRTC DataChannel pair via Trickle ICE
// ---------------------------------------------------------------------------

fn datagram_channel_init() -> RTCDataChannelInit {
    RTCDataChannelInit {
        ordered: false,
        max_retransmits: Some(0),
        protocol: DATAGRAM_CHANNEL_PROTOCOL.into(),
        negotiated: Some(CHANNEL_ID),
        ..Default::default()
    }
}

async fn establish_trickle_webrtc_pair(
    profile: &RtcIceProfile,
    simulate_early_pre_answer_candidate: bool,
) -> (
    Arc<dyn PeerConnection>,
    Arc<dyn DataChannel>,
    Arc<dyn PeerConnection>,
    Arc<dyn DataChannel>,
    Duration,
    usize,
) {
    let started = Instant::now();
    let (off_tx, mut off_rx) = mpsc::channel(128);
    let (ans_tx, mut ans_rx) = mpsc::channel(128);
    let off_events = Arc::new(Mutex::new(Vec::new()));
    let ans_events = Arc::new(Mutex::new(Vec::new()));

    let offerer = peer_with_trickle_and_loopback(off_tx, off_events, profile, true)
        .await
        .expect("offerer peer creation failed");
    let answerer = peer_with_trickle_and_loopback(ans_tx, ans_events, profile, true)
        .await
        .expect("answerer peer creation failed");

    let off_dc = offerer
        .create_data_channel(DATAGRAM_CHANNEL_LABEL, Some(datagram_channel_init()))
        .await
        .expect("offerer create_data_channel failed");
    let ans_dc = answerer
        .create_data_channel(DATAGRAM_CHANNEL_LABEL, Some(datagram_channel_init()))
        .await
        .expect("answerer create_data_channel failed");

    // 1. Offerer creates and sets local description, emitting Offer IMMEDIATELY
    //    without waiting for ICE gathering to finish.
    let offer = offerer.create_offer(None).await.expect("create_offer failed");
    offerer
        .set_local_description(offer)
        .await
        .expect("offerer set_local_description failed");
    let offer_desc = offerer
        .local_description()
        .await
        .expect("offerer local_description absent");

    // 2. Answerer receives Offer, sets remote + local descriptions, emits Answer IMMEDIATELY.
    answerer
        .set_remote_description(offer_desc)
        .await
        .expect("answerer set_remote_description failed");
    let answer = answerer
        .create_answer(None)
        .await
        .expect("create_answer failed");
    answerer
        .set_local_description(answer)
        .await
        .expect("answerer set_local_description failed");
    let answer_desc = answerer
        .local_description()
        .await
        .expect("answerer local_description absent");

    // 3. Optionally buffer early answerer trickle candidates BEFORE offerer calls
    //    `set_remote_description`, exercising the wire frame encoding/parsing and
    //    `TrickleCandidateBuffer` flush contract.
    let mut pre_srd_buffer = TrickleCandidateBuffer::default();
    let attempt = "00112233445566778899aabbccddeeff";
    let binding = "test-binding-hash";
    if simulate_early_pre_answer_candidate {
        let early_init = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(sig) = ans_rx.recv().await {
                if let LocalIceSignal::Candidate(init) = sig
                    && !init.candidate.is_empty()
                    && profile.allow_local_candidate(&init.candidate).unwrap_or(false)
                {
                    return init;
                }
            }
            panic!("answerer trickle channel closed without an allowed host candidate");
        })
        .await
        .expect("expected at least one fast allowed host trickle candidate from answerer");
        let wire_frame = trickle_candidate_value(
            attempt,
            binding,
            early_init.candidate,
            early_init.sdp_mid,
            early_init.sdp_mline_index,
        );
        let parsed = parse_trickle_frame(&wire_frame, attempt, binding)
            .expect("valid trickle frame")
            .expect("frame must parse as trickle");
        if let RtcTrickleFrame::TrickleCandidate { ref candidate, .. } = parsed {
            profile
                .check_remote_candidate(candidate)
                .expect("early host candidate must pass profile check");
        }
        pre_srd_buffer
            .push_frame(parsed)
            .expect("buffering early trickle candidate must succeed");
    }
    let buffered_count = pre_srd_buffer.len();

    // 4. Offerer applies Answer and immediately flushes pre-SRD buffered candidates.
    offerer
        .set_remote_description(answer_desc)
        .await
        .expect("offerer set_remote_description failed");
    for (candidate, sdp_mid, sdp_mline_index) in pre_srd_buffer.drain() {
        offerer
            .add_ice_candidate(RTCIceCandidateInit {
                candidate,
                sdp_mid,
                sdp_mline_index,
                username_fragment: None,
                url: None,
            })
            .await
            .expect("flushing buffered pre-SRD candidate must succeed");
    }

    // 5. Stream remaining local trickle candidates bidirectionally while waiting for OnOpen.
    let ans_for_off = answerer.clone();
    let off_profile = profile.clone();
    let off_pump = tokio::spawn(async move {
        while let Some(sig) = off_rx.recv().await {
            if let LocalIceSignal::Candidate(init) = sig
                && !init.candidate.is_empty()
                && off_profile.allow_local_candidate(&init.candidate).unwrap_or(false)
            {
                let _ = ans_for_off.add_ice_candidate(init).await;
            }
        }
    });
    let off_for_ans = offerer.clone();
    let ans_profile = profile.clone();
    let ans_pump = tokio::spawn(async move {
        while let Some(sig) = ans_rx.recv().await {
            if let LocalIceSignal::Candidate(init) = sig
                && !init.candidate.is_empty()
                && ans_profile.allow_local_candidate(&init.candidate).unwrap_or(false)
            {
                let _ = off_for_ans.add_ice_candidate(init).await;
            }
        }
    });

    let wait_open = |dc: Arc<dyn DataChannel>| async move {
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => return Ok::<(), &'static str>(()),
                DataChannelEvent::OnClose | DataChannelEvent::OnError => {
                    return Err("DataChannel closed before open");
                }
                _ => {}
            }
        }
        Err("DataChannel poll ended before open")
    };

    let (off_open, ans_open) = tokio::join!(wait_open(off_dc.clone()), wait_open(ans_dc.clone()));
    off_open.expect("offerer DataChannel must open");
    ans_open.expect("answerer DataChannel must open");
    let elapsed = started.elapsed();

    off_pump.abort();
    ans_pump.abort();

    (offerer, off_dc, answerer, ans_dc, elapsed, buffered_count)
}

// ---------------------------------------------------------------------------
// (b) Trickle ICE fast establishment with slow/blackhole STUN & early candidates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn trickle_ice_establishes_datachannel_fast_with_unreachable_stun_and_early_candidates() {
    // Verify pinned DTLS cipher suites contain only ECDHE_ECDSA suites (no RSA).
    assert!(!PINNED_DTLS_CIPHER_SUITES.is_empty());
    for suite in PINNED_DTLS_CIPHER_SUITES {
        assert!(
            matches!(
                suite,
                CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256
                    | CipherSuiteId::Tls_Ecdhe_Ecdsa_With_ChaCha20_Poly1305_Sha256
            ),
            "unexpected non-ECDHE_ECDSA cipher suite pinned: {suite:?}"
        );
    }

    // Bind a blackhole local UDP socket that NEVER replies to STUN binding requests.
    // Blocking on ICE gathering completion would stall for the full STUN transaction timeout;
    // Trickle ICE must establish the DataChannel immediately via host candidates.
    let blackhole_stun = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .expect("bind blackhole STUN socket");
    let blackhole_port = blackhole_stun.local_addr().unwrap().port();
    let profile = RtcIceProfile {
        stun_servers: vec![format!("stun:127.0.0.1:{blackhole_port}")],
        candidate_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        local_bind_addresses: vec![],
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        let (offerer, off_dc, answerer, ans_dc, elapsed, buffered_count) =
            establish_trickle_webrtc_pair(&profile, true).await;

        assert!(
            buffered_count >= 1,
            "expected >= 1 early pre-SRD trickle candidate buffered and flushed"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "Trickle ICE took {elapsed:?}, indicating it stalled on blackhole STUN gathering"
        );

        // Verify bidirectional DataChannel message exchange over ECDHE_ECDSA DTLS/SCTP.
        off_dc
            .send(BytesMut::from(&b"trickle-ping"[..]))
            .await
            .expect("offerer send failed");
        let got_ping = loop {
            match ans_dc.poll().await {
                Some(DataChannelEvent::OnMessage(msg)) => break msg.data.to_vec(),
                Some(_) => continue,
                None => panic!("answerer DataChannel closed before receiving ping"),
            }
        };
        assert_eq!(got_ping, b"trickle-ping");

        ans_dc
            .send(BytesMut::from(&b"trickle-pong"[..]))
            .await
            .expect("answerer send failed");
        let got_pong = loop {
            match off_dc.poll().await {
                Some(DataChannelEvent::OnMessage(msg)) => break msg.data.to_vec(),
                Some(_) => continue,
                None => panic!("offerer DataChannel closed before receiving pong"),
            }
        };
        assert_eq!(got_pong, b"trickle-pong");

        let _ = offerer.close().await;
        let _ = answerer.close().await;
    })
    .await
    .expect("Trickle ICE DataChannel establishment timed out");
    drop(blackhole_stun);
}

#[tokio::test]
async fn ipv6_loopback_webrtc_datachannel_establishes_over_real_v6_socket() {
    // Skip cleanly only if the host kernel has IPv6 loopback disabled.
    let Ok(blackhole_stun_v6) =
        tokio::net::UdpSocket::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))).await
    else {
        return;
    };
    let stun_v6_addr = blackhole_stun_v6.local_addr().unwrap();

    // Restrict candidate publication strictly to IPv6 loopback so `rtc_probe`
    // binds ONLY `[::1]:0` (no IPv4 socket) and proves real IPv6 WebRTC
    // ICE + DTLS + SCTP DataChannel connectivity.
    let profile = RtcIceProfile {
        stun_servers: vec![format!("stun:[{}]:{}", stun_v6_addr.ip(), stun_v6_addr.port())],
        candidate_addresses: vec![IpAddr::V6(Ipv6Addr::LOCALHOST)],
        local_bind_addresses: vec![],
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        let (offerer, off_dc, answerer, ans_dc, _elapsed, _buffered) =
            establish_trickle_webrtc_pair(&profile, false).await;

        off_dc
            .send(BytesMut::from(&b"ipv6-ping"[..]))
            .await
            .expect("IPv6 offerer send failed");
        let got_ping = loop {
            match ans_dc.poll().await {
                Some(DataChannelEvent::OnMessage(msg)) => break msg.data.to_vec(),
                Some(_) => continue,
                None => panic!("IPv6 answerer DataChannel closed before receiving ping"),
            }
        };
        assert_eq!(got_ping, b"ipv6-ping");

        ans_dc
            .send(BytesMut::from(&b"ipv6-pong"[..]))
            .await
            .expect("IPv6 answerer send failed");
        let got_pong = loop {
            match off_dc.poll().await {
                Some(DataChannelEvent::OnMessage(msg)) => break msg.data.to_vec(),
                Some(_) => continue,
                None => panic!("IPv6 offerer DataChannel closed before receiving pong"),
            }
        };
        assert_eq!(got_pong, b"ipv6-pong");

        let _ = offerer.close().await;
        let _ = answerer.close().await;
    })
    .await
    .expect("IPv6 loopback WebRTC DataChannel establishment timed out");
}

// ---------------------------------------------------------------------------
// Shared helper: restricted iroh endpoint pair bridged over `miortc`
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InMemoryRtcBridge {
    halves: Mutex<[Option<RtcDatagramIo>; 2]>,
    notify: tokio::sync::Notify,
    pumps: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    max_packet_bytes: AtomicUsize,
    packet_count: AtomicUsize,
}

#[derive(Clone)]
struct InMemoryRtcGate {
    side: usize,
    transport: RtcTransport,
    bridge: Arc<InMemoryRtcBridge>,
    owner: Arc<Mutex<Option<RtcRouteLease>>>,
}

impl std::fmt::Debug for InMemoryRtcGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryRtcGate")
            .field("side", &self.side)
            .finish()
    }
}

impl EndpointAdmission for InMemoryRtcGate {
    async fn admit(&self, original: &ControlConnection) -> io::Result<AdmissionOutcome> {
        let exchange = if original.side().is_client() {
            original.open_control_exchange().await?
        } else {
            original.accept_control_exchange().await?
        };
        let lease = self.transport.reserve(original, || true)?;
        exchange
            .send_message(
                ControlMessageFormat::Fixed { length: 16 },
                lease.local_addr().data(),
            )
            .await?;
        let mut address = [0u8; 16];
        address.copy_from_slice(
            &exchange
                .recv_message(ControlMessageFormat::Fixed { length: 16 })
                .await?,
        );
        let remote = CustomAddr::from_parts(TRANSPORT_ID, &address);
        lease.set_remote(remote.clone())?;
        lease.activate()?;

        self.bridge.halves.lock().unwrap()[self.side] = Some(lease.io());
        self.bridge.notify.notify_waiters();
        let destination = loop {
            let notified = self.bridge.notify.notified();
            if let Some(peer) = self.bridge.halves.lock().unwrap()[1 - self.side].clone() {
                break peer;
            }
            notified.await;
        };

        let source = lease.io();
        let bridge = self.bridge.clone();
        self.bridge
            .pumps
            .lock()
            .unwrap()
            .push(tokio::spawn(async move {
                while let Ok(packet) = poll_fn(|cx| source.poll_outbound(cx)).await {
                    bridge.max_packet_bytes.fetch_max(packet.len(), Ordering::AcqRel);
                    bridge.packet_count.fetch_add(1, Ordering::Relaxed);
                    if destination.receive(packet).is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }));

        if original.side().is_client() {
            original.open_control_path(remote.clone()).await?;
        }
        let probe = loop {
            match lease.start_probe(original) {
                Ok(probe) => break probe,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        };
        while !probe.is_acknowledged()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lease.retain(original, &probe)?;
        exchange
            .send_message(ControlMessageFormat::Fixed { length: 3 }, b"ack")
            .await?;
        let mut ack = [0u8; 3];
        ack.copy_from_slice(
            &exchange
                .recv_message(ControlMessageFormat::Fixed { length: 3 })
                .await?,
        );
        assert_eq!(&ack, b"ack");
        original
            .retain_control_data_transport_path(remote.clone())
            .await?;
        original
            .test_limit_transport_paths(vec![TransportAddr::Custom(remote.clone())])
            .await?;
        for path in original.paths().iter().filter(|path| path.is_ip()) {
            let _ = path.close();
        }
        exchange.finish_send().await?;
        *self.owner.lock().unwrap() = Some(lease);

        let path_id = original
            .paths()
            .iter()
            .find(|path| path.remote_addr() == &TransportAddr::Custom(remote.clone()))
            .expect("miortc path must exist")
            .id();
        let permit = original.qualify_data_path(path_id, vec![]).await?;
        Ok(AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation: ControlConfirmation::new(async { Ok(()) }),
        })
    }

    fn is_current(&self, original: &ControlConnection) -> bool {
        original.close_reason().is_none()
    }
}

async fn restricted_endpoint(gate: InMemoryRtcGate, alpn: &[u8]) -> RestrictedEndpoint {
    Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .clear_relay_transports()
        .add_custom_transport(Arc::new(gate.transport.clone()))
        .alpns(vec![alpn.to_vec()])
        .restricted_application(gate)
        .bind()
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// (c) Per-path `miortc` 1160B PLPMTU cap vs native UDP >= 1200B
// ---------------------------------------------------------------------------

#[tokio::test]
async fn miortc_inner_quic_packets_never_exceed_1160_bytes_while_native_udp_stays_ge_1200() {
    assert_eq!(MIORTC_PLPMTU_CAP, 1160);

    tokio::time::timeout(Duration::from_secs(15), async {
        // Part 1: Native UDP path keeps standard QUIC MTU >= 1200 bytes.
        let udp_a = Endpoint::builder(presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap()
            .clear_relay_transports()
            .alpns(vec![MTU_TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let udp_b = Endpoint::builder(presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap()
            .clear_relay_transports()
            .alpns(vec![MTU_TEST_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let (udp_local, udp_remote) = tokio::join!(udp_a.connect(udp_b.addr(), MTU_TEST_ALPN), async {
            udp_b.accept().await.unwrap().await
        });
        let (udp_local, udp_remote) = (udp_local.unwrap(), udp_remote.unwrap());
        let udp_payload = vec![0x42u8; 64 * 1024];
        let (udp_tx, udp_rx) = tokio::join!(
            async {
                let (mut send, mut recv) = udp_local.open_bi().await.unwrap();
                send.write_all(&udp_payload).await.unwrap();
                send.finish().unwrap();
                recv.read_to_end(64).await.unwrap()
            },
            async {
                let (mut send, mut recv) = udp_remote.accept_bi().await.unwrap();
                let data = recv.read_to_end(128 * 1024).await.unwrap();
                assert_eq!(data.len(), udp_payload.len());
                send.write_all(b"ok").await.unwrap();
                send.finish().unwrap();
            }
        );
        assert_eq!(udp_tx, b"ok");
        let _ = udp_rx;
        let udp_paths = udp_local.paths();
        let ip_path = udp_paths
            .iter()
            .find(|path| path.is_ip())
            .expect("native UDP path must exist");
        assert!(
            ip_path.stats().current_mtu >= 1200,
            "native UDP path MTU must remain >= 1200, got {}",
            ip_path.stats().current_mtu
        );
        udp_local.close(0u32.into(), b"udp baseline done");
        udp_remote.close(0u32.into(), b"udp baseline done");
        tokio::join!(udp_a.close(), udp_b.close());

        // Part 2: `miortc` custom transport path caps inner `noq` PLPMTU at 1160B and
        //         never emits packets > 1160B or upward PLPMTUD probes.
        let bridge = Arc::new(InMemoryRtcBridge::default());
        let left = InMemoryRtcGate {
            side: 0,
            transport: RtcTransport::new(),
            bridge: bridge.clone(),
            owner: Arc::new(Mutex::new(None)),
        };
        let right = InMemoryRtcGate {
            side: 1,
            transport: RtcTransport::new(),
            bridge: bridge.clone(),
            owner: Arc::new(Mutex::new(None)),
        };
        let a = restricted_endpoint(left.clone(), MTU_TEST_ALPN).await;
        let b = restricted_endpoint(right.clone(), MTU_TEST_ALPN).await;
        let (local, remote) = tokio::join!(a.connect(b.addr(), MTU_TEST_ALPN), async {
            b.accept().await.unwrap().await
        });
        let (local, remote) = (local.unwrap(), remote.unwrap());

        let payload = vec![0xab_u8; 128 * 1024];
        let expected_hash = blake3::hash(&payload);
        let (echo_hash, ()) = tokio::join!(
            async {
                let (mut send, mut recv) = local.open_bi().await.unwrap();
                send.write_all(&payload).await.unwrap();
                send.finish().unwrap();
                recv.read_to_end(64).await.unwrap()
            },
            async {
                let (mut send, mut recv) = remote.accept_bi().await.unwrap();
                let data = recv.read_to_end(256 * 1024).await.unwrap();
                assert_eq!(data.len(), payload.len());
                let digest = blake3::hash(&data);
                send.write_all(digest.as_bytes()).await.unwrap();
                send.finish().unwrap();
            }
        );
        assert_eq!(echo_hash.as_slice(), expected_hash.as_bytes());

        let max_packet = bridge.max_packet_bytes.load(Ordering::Acquire);
        let packet_count = bridge.packet_count.load(Ordering::Acquire);
        assert!(
            packet_count > 80,
            "expected substantial inner QUIC packets over miortc, got {packet_count}"
        );
        assert!(
            max_packet <= MIORTC_PLPMTU_CAP as usize,
            "inner noq packet over miortc exceeded 1160B cap: {max_packet}B"
        );
        assert!(
            max_packet >= 1000,
            "expected full-sized coalesced packets near 1160B cap, got {max_packet}B"
        );

        let local_paths = local.paths();
        let miortc_path = local_paths
            .iter()
            .find(|path| path.remote_addr().is_custom())
            .expect("miortc custom path must exist");
        assert_eq!(
            miortc_path.stats().current_mtu,
            MIORTC_PLPMTU_CAP,
            "miortc path current_mtu must stay capped at 1160B"
        );
        assert_eq!(
            miortc_path.stats().sent_plpmtud_probes,
            0,
            "miortc path must not send upward PLPMTUD probes above 1160B"
        );

        local.close(0u32.into(), b"miortc mtu test done");
        remote.close(0u32.into(), b"miortc mtu test done");
        left.owner.lock().unwrap().take();
        right.owner.lock().unwrap().take();
        for task in bridge.pumps.lock().unwrap().drain(..) {
            task.abort();
        }
        tokio::join!(a.close(), b.close());
    })
    .await
    .expect("miortc MTU cap test timed out");
}

// ---------------------------------------------------------------------------
// (d) >= 4 MiB high-throughput burst over real WebRTC 0.21.5 512 KiB window
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RealWebRtcGate {
    side: usize,
    transport: RtcTransport,
    dc: Arc<dyn DataChannel>,
    pumps: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    max_datagram_bytes: Arc<AtomicUsize>,
    owner: Arc<Mutex<Option<RtcRouteLease>>>,
}

impl std::fmt::Debug for RealWebRtcGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealWebRtcGate")
            .field("side", &self.side)
            .finish()
    }
}

impl EndpointAdmission for RealWebRtcGate {
    async fn admit(&self, original: &ControlConnection) -> io::Result<AdmissionOutcome> {
        let exchange = if original.side().is_client() {
            original.open_control_exchange().await?
        } else {
            original.accept_control_exchange().await?
        };
        let lease = self.transport.reserve(original, || true)?;
        exchange
            .send_message(
                ControlMessageFormat::Fixed { length: 16 },
                lease.local_addr().data(),
            )
            .await?;
        let mut address = [0u8; 16];
        address.copy_from_slice(
            &exchange
                .recv_message(ControlMessageFormat::Fixed { length: 16 })
                .await?,
        );
        let remote = CustomAddr::from_parts(TRANSPORT_ID, &address);
        lease.set_remote(remote.clone())?;
        lease.activate()?;

        // Unified backpressure-aware pump matching production `src/rtc_member.rs::pump`
        // over the 512 KiB `QUEUE_BYTES` DataChannel window.
        self.dc
            .set_buffered_amount_low_threshold((QUEUE_BYTES - 1500) as u32)
            .await
            .map_err(io::Error::other)?;
        let pump_io = lease.io();
        let pump_dc = self.dc.clone();
        let max_len = self.max_datagram_bytes.clone();
        let pump_task = tokio::spawn(async move {
            let mut pending: Option<Vec<u8>> = None;
            let mut blocked = false;
            loop {
                let Ok(outstanding) = pump_dc.outstanding_bytes().await else {
                    break;
                };
                let writable = !blocked
                    && pending
                        .as_ref()
                        .is_some_and(|pkt| outstanding + pkt.len() <= QUEUE_BYTES);
                tokio::select! { biased;
                    event = pump_dc.poll() => match event {
                        Some(DataChannelEvent::OnMessage(msg)) => {
                            if !pump_io.is_active() {
                                break;
                            }
                            let _ = pump_io.receive(msg.data.to_vec());
                        }
                        Some(DataChannelEvent::OnBufferedAmountLow) => {
                            blocked = false;
                        }
                        Some(DataChannelEvent::OnClose | DataChannelEvent::OnClosing | DataChannelEvent::OnError) | None => break,
                        _ => {}
                    },
                    pkt = poll_fn(|cx| pump_io.poll_outbound(cx)), if pending.is_none() => match pkt {
                        Ok(packet) => {
                            max_len.fetch_max(packet.len(), Ordering::AcqRel);
                            pending = Some(packet);
                        }
                        Err(_) => break,
                    },
                    res = async {
                        pump_dc.try_send(BytesMut::from(pending.as_ref().unwrap().as_slice())).await
                    }, if writable => match res {
                        Ok(()) => {
                            pending = None;
                        }
                        Err(webrtc::error::Error::ErrSendBufferFull) => {
                            blocked = true;
                        }
                        Err(_) => break,
                    },
                }
            }
        });
        {
            let mut pumps = self.pumps.lock().unwrap();
            pumps.push(pump_task);
        }

        if original.side().is_client() {
            original.open_control_path(remote.clone()).await?;
        }
        let probe = loop {
            match lease.start_probe(original) {
                Ok(probe) => break probe,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        };
        while !probe.is_acknowledged()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lease.retain(original, &probe)?;
        exchange
            .send_message(ControlMessageFormat::Fixed { length: 3 }, b"ack")
            .await?;
        let mut ack = [0u8; 3];
        ack.copy_from_slice(
            &exchange
                .recv_message(ControlMessageFormat::Fixed { length: 3 })
                .await?,
        );
        assert_eq!(&ack, b"ack");
        original
            .retain_control_data_transport_path(remote.clone())
            .await?;
        original
            .test_limit_transport_paths(vec![TransportAddr::Custom(remote.clone())])
            .await?;
        for path in original.paths().iter().filter(|path| path.is_ip()) {
            let _ = path.close();
        }
        exchange.finish_send().await?;
        *self.owner.lock().unwrap() = Some(lease);

        let path_id = original
            .paths()
            .iter()
            .find(|path| path.remote_addr() == &TransportAddr::Custom(remote.clone()))
            .expect("miortc path must exist")
            .id();
        let permit = original.qualify_data_path(path_id, vec![]).await?;
        Ok(AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation: ControlConfirmation::new(async { Ok(()) }),
        })
    }

    fn is_current(&self, original: &ControlConnection) -> bool {
        original.close_reason().is_none()
    }
}

async fn real_webrtc_endpoint(gate: RealWebRtcGate, alpn: &[u8]) -> RestrictedEndpoint {
    Endpoint::builder(presets::Minimal)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap()
        .clear_relay_transports()
        .add_custom_transport(Arc::new(gate.transport.clone()))
        .alpns(vec![alpn.to_vec()])
        .restricted_application(gate)
        .bind()
        .await
        .unwrap()
}

#[tokio::test]
async fn high_throughput_4mib_stream_burst_completes_over_512kib_window_without_deadlock() {
    assert_eq!(QUEUE_BYTES, 512 * 1024);

    tokio::time::timeout(Duration::from_secs(30), async {
        let profile = RtcIceProfile {
            stun_servers: vec!["stun:192.0.2.1:3478".into()],
            candidate_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            local_bind_addresses: vec![],
        };
        let (offerer, off_dc, answerer, ans_dc, _elapsed, _) =
            establish_trickle_webrtc_pair(&profile, false).await;

        let pumps = Arc::new(Mutex::new(Vec::new()));
        let max_datagram_bytes = Arc::new(AtomicUsize::new(0));
        let left = RealWebRtcGate {
            side: 0,
            transport: RtcTransport::new(),
            dc: off_dc,
            pumps: pumps.clone(),
            max_datagram_bytes: max_datagram_bytes.clone(),
            owner: Arc::new(Mutex::new(None)),
        };
        let right = RealWebRtcGate {
            side: 1,
            transport: RtcTransport::new(),
            dc: ans_dc,
            pumps: pumps.clone(),
            max_datagram_bytes: max_datagram_bytes.clone(),
            owner: Arc::new(Mutex::new(None)),
        };

        let a = real_webrtc_endpoint(left.clone(), BURST_TEST_ALPN).await;
        let b = real_webrtc_endpoint(right.clone(), BURST_TEST_ALPN).await;
        let (local, remote) = tokio::join!(a.connect(b.addr(), BURST_TEST_ALPN), async {
            b.accept().await.unwrap().await
        });
        let (local, remote) = (local.unwrap(), remote.unwrap());

        const BURST_LEN: usize = 4 * 1024 * 1024;
        let payload: Vec<u8> = (0..BURST_LEN)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(i >> 8)) & 0xff) as u8)
            .collect();
        let expected_hash = blake3::hash(&payload);

        let (reply_digest, ()) = tokio::join!(
            async {
                let (mut send, mut recv) = local.open_bi().await.unwrap();
                send.write_all(&payload).await.unwrap();
                send.finish().unwrap();
                recv.read_to_end(64).await.unwrap()
            },
            async {
                let (mut send, mut recv) = remote.accept_bi().await.unwrap();
                let mut hasher = blake3::Hasher::new();
                let mut total = 0usize;
                let mut buf = vec![0u8; 64 * 1024];
                while let Some(n) = recv.read(&mut buf).await.unwrap() {
                    hasher.update(&buf[..n]);
                    total += n;
                }
                assert_eq!(total, BURST_LEN);
                let digest = hasher.finalize();
                send.write_all(digest.as_bytes()).await.unwrap();
                send.finish().unwrap();
            }
        );

        assert_eq!(
            reply_digest.as_slice(),
            expected_hash.as_bytes(),
            "4 MiB stream burst hash mismatch over WebRTC 0.21.5 512 KiB window"
        );
        let peak_packet = max_datagram_bytes.load(Ordering::Acquire);
        assert!(
            peak_packet <= MIORTC_PLPMTU_CAP as usize,
            "inner QUIC packet over real WebRTC DataChannel exceeded 1160B cap: {peak_packet}B"
        );

        local.close(0u32.into(), b"burst test done");
        remote.close(0u32.into(), b"burst test done");
        left.owner.lock().unwrap().take();
        right.owner.lock().unwrap().take();
        for task in pumps.lock().unwrap().drain(..) {
            task.abort();
        }
        tokio::join!(a.close(), b.close());
        let _ = offerer.close().await;
        let _ = answerer.close().await;
    })
    .await
    .expect("4 MiB high-throughput WebRTC stream burst deadlocked or timed out");
}

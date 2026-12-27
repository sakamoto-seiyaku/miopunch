//! Test-only fixed native RTC endpoint. Signaling stays inside an admitted relay M.
use crate::{
    admission_gate::{AdmissionGate, ProtocolScope},
    rtc_association::{
        CHANNEL_ID, CHANNEL_LABEL, CHANNEL_PROTOCOL, DATAGRAM_BYTES, DatagramQueue, EXPORTER_LABEL,
        QUEUE_BYTES, attempt_context, channel_parameters,
    },
    rtc_wire::{RtcTrickleFrame, end_of_candidates_value, parse_trickle_frame, trickle_candidate_value},
};
use bytes::BytesMut;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde_json::{Value, json};
use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit},
    peer_connection::{
        CipherSuiteId, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceConnectionState, RTCIceGatheringState,
        RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription,
        SettingEngineBuilder,
    },
};
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[cfg(test)]
#[path = "rtc_stun_tests.rs"]
mod stun_tests;

/// Explicit ECDHE_ECDSA AEAD DTLS cipher suites matching our generated ECDSA
/// P-256 certificate so `rtc-dtls` 0.21.5 can never mis-negotiate an ECDHE_RSA
/// suite with browsers or remote peers.
pub const PINNED_DTLS_CIPHER_SUITES: [CipherSuiteId; 2] = [
    CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256,
    CipherSuiteId::Tls_Ecdhe_Ecdsa_With_ChaCha20_Poly1305_Sha256,
];

/// Local incremental Trickle ICE event emitted by the WebRTC driver.
#[derive(Clone, Debug)]
pub enum LocalIceSignal {
    Candidate(RTCIceCandidateInit),
    EndOfCandidates,
}

struct Handler {
    started: Instant,
    gathered: Option<mpsc::Sender<()>>,
    trickle: Option<mpsc::Sender<LocalIceSignal>>,
    eoc_emitted: AtomicBool,
    events: Arc<Mutex<Vec<Value>>>,
}
impl Handler {
    fn event(&self, kind: &str, state: impl std::fmt::Display) {
        let mut events = self.events.lock().unwrap();
        if events.len() < 128 {
            events.push(json!({"kind":kind,"state":state.to_string(),"elapsedMs":self.started.elapsed().as_millis()}));
        }
    }
}
#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        // This profile has one explicitly agreed out-of-band channel only.
        let _ = channel.close().await;
    }
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Some(trickle) = &self.trickle
            && let Ok(init) = event.candidate.to_json()
            && !init.candidate.is_empty()
        {
            let _ = trickle.try_send(LocalIceSignal::Candidate(init));
        }
    }
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.event("gathering", state);
        if state == RTCIceGatheringState::Complete {
            if let Some(gathered) = &self.gathered {
                let _ = gathered.try_send(());
            }
            if !self.eoc_emitted.swap(true, Ordering::AcqRel)
                && let Some(trickle) = &self.trickle
            {
                let _ = trickle.send(LocalIceSignal::EndOfCandidates).await;
            }
        }
    }
    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        self.event("ice", state);
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        self.event("connection", state);
    }
}
#[cfg(any(test, feature = "miocube-test-hooks"))]
pub(crate) fn sockets() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|path| path.to_string_lossy().starts_with("socket:"))
        .count()
}

#[cfg(not(any(test, feature = "miocube-test-hooks")))]
pub(crate) fn sockets() -> usize {
    0
}
pub(crate) async fn frame(send: &mut SendStream, value: &Value) -> Result<()> {
    Ok(crate::rtc_wire::write_frame(send, value).await?)
}

pub(crate) async fn peer(
    gathered: mpsc::Sender<()>,
    events: Arc<Mutex<Vec<Value>>>,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_profile(
        gathered,
        events,
        &crate::rtc_ice_profile::RtcIceProfile::default(),
    )
    .await
}

pub(crate) async fn peer_with_profile(
    gathered: mpsc::Sender<()>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_runtime(gathered, events, profile, None).await
}

pub async fn peer_with_trickle(
    trickle: mpsc::Sender<LocalIceSignal>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_options(None, Some(trickle), events, profile, None, false).await
}

pub async fn peer_with_trickle_and_loopback(
    trickle: mpsc::Sender<LocalIceSignal>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    allow_loopback: bool,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_options(None, Some(trickle), events, profile, None, allow_loopback).await
}

async fn peer_with_runtime(
    gathered: mpsc::Sender<()>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    runtime: Option<Arc<dyn webrtc::runtime::Runtime>>,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_options(Some(gathered), None, events, profile, runtime, false).await
}

#[cfg(test)]
async fn peer_with_runtime_and_loopback(
    gathered: mpsc::Sender<()>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    runtime: Option<Arc<dyn webrtc::runtime::Runtime>>,
    allow_loopback: bool,
) -> Result<Arc<dyn PeerConnection>> {
    peer_with_options(
        Some(gathered),
        None,
        events,
        profile,
        runtime,
        allow_loopback,
    )
    .await
}

async fn peer_with_options(
    gathered: Option<mpsc::Sender<()>>,
    trickle: Option<mpsc::Sender<LocalIceSignal>>,
    events: Arc<Mutex<Vec<Value>>>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    runtime: Option<Arc<dyn webrtc::runtime::Runtime>>,
    allow_loopback: bool,
) -> Result<Arc<dyn PeerConnection>> {
    profile.validate()?;
    let observers: Vec<_> = profile
        .stun_servers
        .iter()
        .map(|url| webrtc::peer_connection::RTCIceServer {
            urls: vec![url.clone()],
            username: String::new(),
            credential: String::new(),
        })
        .collect();
    let bind_addrs = if allow_loopback {
        let wants_v4 = profile.candidate_addresses.is_empty()
            || profile.candidate_addresses.iter().any(|ip| ip.is_ipv4());
        let wants_v6 = profile.candidate_addresses.is_empty()
            || profile.candidate_addresses.iter().any(|ip| ip.is_ipv6());
        let mut addrs = Vec::new();
        if wants_v4 {
            addrs.push(std::net::SocketAddr::from((
                std::net::Ipv4Addr::LOCALHOST,
                0,
            )));
        }
        if wants_v6 {
            addrs.push(std::net::SocketAddr::from((
                std::net::Ipv6Addr::LOCALHOST,
                0,
            )));
        }
        addrs
    } else {
        profile.native_bind_addresses()
    };
    let build_with = |addrs: Vec<std::net::SocketAddr>,
                      runtime_opt: Option<Arc<dyn webrtc::runtime::Runtime>>| {
        let mut b = PeerConnectionBuilder::new()
            .with_configuration(
                RTCConfigurationBuilder::default()
                    .with_ice_servers(observers.clone())
                    .build(),
            )
            .with_setting_engine(
                SettingEngineBuilder::default()
                    .with_dtls_cipher_suites(PINNED_DTLS_CIPHER_SUITES.to_vec())
                    .with_sctp_max_receive_buffer_size(QUEUE_BYTES as u32)
                    .with_include_loopback_candidate(allow_loopback)
                    .build(),
            )
            .with_data_channel_send_buffer_limit(QUEUE_BYTES)
            .with_handler(Arc::new(Handler {
                started: Instant::now(),
                gathered: gathered.clone(),
                trickle: trickle.clone(),
                eoc_emitted: AtomicBool::new(false),
                events: events.clone(),
            }))
            .with_udp_addrs(addrs);
        if let Some(rt) = runtime_opt {
            b = b.with_runtime(rt);
        }
        b
    };
    let has_v6 = bind_addrs.iter().any(|a| a.is_ipv6());
    let has_v4 = bind_addrs.iter().any(|a| a.is_ipv4());
    match build_with(bind_addrs.clone(), runtime.clone()).build().await {
        Ok(pc) => Ok(Arc::new(pc)),
        Err(err) if has_v6 && has_v4 => {
            // Fall back to IPv4-only UDP bind on IPv4-only hosts (EAFNOSUPPORT).
            let v4_only: Vec<_> = bind_addrs.into_iter().filter(|a| a.is_ipv4()).collect();
            Ok(Arc::new(build_with(v4_only, runtime).build().await?))
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) async fn channel_attributes(channel: &Arc<dyn DataChannel>) -> Result<Value> {
    Ok(
        json!({"label":channel.label().await?,"ordered":channel.ordered().await?,"maxRetransmits":channel.max_retransmits().await?,"maxPacketLifeTime":channel.max_packet_life_time().await?,"negotiated":channel.negotiated().await?,"protocol":channel.protocol().await?,"id":channel.id(),"readyState":format!("{:?}",channel.ready_state().await?)}),
    )
}
/// Hash an exporter scoped to identities, network, current secret generation and attempt.
/// The exporter itself is never serialized or logged.
pub fn binding(
    connection: &(impl crate::control_protocol::AuthenticatedControl + ?Sized),
    context: &[u8],
) -> Result<String> {
    let mut exporter = [0; 32];
    connection
        .export_keying_material(&mut exporter, EXPORTER_LABEL, context)
        .map_err(|_| "RTC exporter unavailable")?;
    Ok(blake3::hash(&exporter).to_hex().to_string())
}

pub async fn serve(
    connection: &Connection,
    gate: &AdmissionGate,
    local: String,
    request: Value,
    send: &mut SendStream,
) -> Result<()> {
    serve_inner(connection, gate, local, request, send, None).await
}

pub async fn serve_trickle(
    connection: &Connection,
    gate: &AdmissionGate,
    local: String,
    request: Value,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    serve_inner(connection, gate, local, request, send, Some(recv)).await
}

async fn serve_inner(
    connection: &Connection,
    gate: &AdmissionGate,
    local: String,
    request: Value,
    send: &mut SendStream,
    mut recv: Option<&mut RecvStream>,
) -> Result<()> {
    let proof = gate
        .proof_for(connection)
        .ok_or("RTC requires a current M proof")?;
    let context = request
        .get("context")
        .and_then(Value::as_str)
        .ok_or("missing context")?;
    let attempt = request["attempt"].as_str().ok_or("missing attempt")?;
    let expected_context = attempt_context(
        attempt,
        proof.scope().network_id(),
        proof.scope().secret_generation(),
        &connection.remote_id().to_string(),
        &local,
    );
    let expected_binding = binding(connection, context.as_bytes())?;
    if !gate.allows(connection, ProtocolScope::Member)
        || context != expected_context
        || request["binding"].as_str() != Some(expected_binding.as_str())
        || request["attempt"]
            .as_str()
            .is_none_or(|id| !hex::decode(id).is_ok_and(|bytes| bytes.len() == 16))
    {
        return Err("RTC association binding rejected".into());
    }
    if request["channel"] != channel_parameters() {
        return Err("RTC channel profile not confirmed".into());
    }
    let offer: RTCSessionDescription = serde_json::from_value(request["description"].clone())?;
    let profile = crate::rtc_ice_profile::RtcIceProfile::default();
    profile.check_remote_sdp(&offer.sdp)?;
    let socket_before = sockets();
    let (trickle_tx, mut trickle_rx) = mpsc::channel(128);
    let events = Arc::new(Mutex::new(Vec::new()));
    let pc = peer_with_trickle(trickle_tx, events.clone(), &profile).await?;
    let tx = DatagramQueue::new(QUEUE_BYTES, DATAGRAM_BYTES);
    let rx = DatagramQueue::new(QUEUE_BYTES, DATAGRAM_BYTES);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let started = Instant::now();
    let trickle_enabled = recv.is_some();
    let outcome = async {
        let dc = pc
            .create_data_channel(
                CHANNEL_LABEL,
                Some(RTCDataChannelInit {
                    ordered: false,
                    max_retransmits: Some(0),
                    negotiated: Some(CHANNEL_ID),
                    protocol: CHANNEL_PROTOCOL.into(),
                    ..Default::default()
                }),
            )
            .await?;
        pc.set_remote_description(offer).await?;
        pc.set_local_description(pc.create_answer(None).await?)
            .await?;
        let mut answer = pc.local_description().await.ok_or("missing local SDP")?;
        answer.sdp = profile.local_sdp(&answer.sdp)?;
        if !gate.allows(connection, ProtocolScope::Member) {
            return Err("RTC M retired before answer".into());
        }
        frame(
            send,
            &json!({
                "description": answer,
                "binding": request["binding"],
                "attempt": request["attempt"],
                "channel": channel_parameters(),
                "trickleIce": trickle_enabled,
            }),
        )
        .await?;

        let mut local_eoc_sent = !trickle_enabled;
        let mut remote_eoc_received = !trickle_enabled;
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);
        let mut dc_poll = Box::pin(dc.poll());
        let mut frame_reader = crate::rtc_wire::CancelSafeFrameReader::new();
        let mut remote_candidates_applied: usize = 0;
        let mut opened = false;
        while !opened {
            if let Some(recv_stream) = recv.as_deref_mut()
                && !remote_eoc_received
            {
                let mut read_fut = Box::pin(frame_reader.read_optional(
                    recv_stream,
                    crate::rtc_wire::MAX_CONTROL_FRAME,
                ));
                loop {
                    tokio::select! { biased;
                        _ = &mut sleep => return Err("RTC channel open deadline exceeded".into()),
                        event = &mut dc_poll => match event {
                            Some(DataChannelEvent::OnOpen) => {
                                opened = true;
                                break;
                            }
                            Some(DataChannelEvent::OnClose) | None => {
                                return Err("channel closed before open".into());
                            }
                            _ => {
                                dc_poll = Box::pin(dc.poll());
                            }
                        },
                        sig = trickle_rx.recv(), if !local_eoc_sent => match sig {
                            Some(LocalIceSignal::Candidate(init)) => {
                                if !init.candidate.is_empty() && profile.allow_local_candidate(&init.candidate)? {
                                    frame(
                                        send,
                                        &trickle_candidate_value(
                                            attempt,
                                            &expected_binding,
                                            init.candidate,
                                            init.sdp_mid,
                                            init.sdp_mline_index,
                                        ),
                                    )
                                    .await?;
                                }
                            }
                            Some(LocalIceSignal::EndOfCandidates) | None => {
                                local_eoc_sent = true;
                                frame(send, &end_of_candidates_value(attempt, &expected_binding)).await?;
                            }
                        },
                        incoming = &mut read_fut => {
                            match incoming {
                                Ok(Some(value)) => {
                                    if let Some(trickle) = parse_trickle_frame(&value, attempt, &expected_binding)? {
                                        match trickle {
                                            RtcTrickleFrame::TrickleCandidate {
                                                candidate,
                                                sdp_mid,
                                                sdp_mline_index,
                                            } => {
                                                if remote_candidates_applied >= crate::rtc_wire::MAX_BUFFERED_TRICKLE_CANDIDATES {
                                                    return Err("RTC remote trickle candidate limit exceeded".into());
                                                }
                                                profile.check_remote_candidate(&candidate)?;
                                                pc.add_ice_candidate(RTCIceCandidateInit {
                                                    candidate,
                                                    sdp_mid,
                                                    sdp_mline_index,
                                                    username_fragment: None,
                                                    url: None,
                                                })
                                                .await?;
                                                remote_candidates_applied += 1;
                                            }
                                            RtcTrickleFrame::EndOfCandidates => {
                                                remote_eoc_received = true;
                                            }
                                        }
                                    }
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                                    return Err(err.into());
                                }
                                Ok(None) | Err(_) => {
                                    remote_eoc_received = true;
                                }
                            }
                            break;
                        }
                    }
                }
            } else {
                tokio::select! { biased;
                    _ = &mut sleep => return Err("RTC channel open deadline exceeded".into()),
                    event = &mut dc_poll => match event {
                        Some(DataChannelEvent::OnOpen) => opened = true,
                        Some(DataChannelEvent::OnClose) | None => {
                            return Err("channel closed before open".into());
                        }
                        _ => {
                            dc_poll = Box::pin(dc.poll());
                        }
                    },
                    sig = trickle_rx.recv(), if !local_eoc_sent => match sig {
                        Some(LocalIceSignal::Candidate(init)) => {
                            if !init.candidate.is_empty() && profile.allow_local_candidate(&init.candidate)? {
                                frame(
                                    send,
                                    &trickle_candidate_value(
                                        attempt,
                                        &expected_binding,
                                        init.candidate,
                                        init.sdp_mid,
                                        init.sdp_mline_index,
                                    ),
                                )
                                .await?;
                            }
                        }
                        Some(LocalIceSignal::EndOfCandidates) | None => {
                            local_eoc_sent = true;
                            frame(send, &end_of_candidates_value(attempt, &expected_binding)).await?;
                        }
                    },
                }
            }
        }
        drop(dc_poll);
        tx.open()?;
        rx.open()?;
        let attributes = channel_attributes(&dc).await?;
        if attributes["ordered"] != false
            || attributes["maxRetransmits"] != 0
            || attributes["label"] != CHANNEL_LABEL
            || attributes["id"] != CHANNEL_ID
            || attributes["negotiated"] != true
        {
            return Err(format!("channel attributes mismatch: {attributes}").into());
        }
        let sctp = pc.sctp().await.ok_or("SCTP absent")?;
        let max_message = sctp.max_message_size().await?;
        if max_message < DATAGRAM_BYTES as u32 {
            return Err("negotiated maxMessageSize too small".into());
        }
        let opened_ms = started.elapsed().as_millis();
        let withhold_reply = request["withholdReply"].as_bool().unwrap_or(false);
        if !withhold_reply {
            tx.try_push(vec![0xa7; DATAGRAM_BYTES])?;
            let payload = tx.try_pop()?.ok_or("TX missing")?;
            dc.try_send(BytesMut::from(payload.as_slice())).await?;
        }
        let mut matched = false;
        loop {
            if !gate.allows(connection, ProtocolScope::Member) {
                return Err("RTC M retired".into());
            }
            match dc.poll().await {
                Some(DataChannelEvent::OnMessage(message))
                    if message.data.as_ref() == b"DONE" && matched =>
                {
                    break;
                }
                Some(DataChannelEvent::OnMessage(message)) => {
                    rx.try_push(message.data.to_vec())?;
                    let payload = rx.try_pop()?.ok_or("RX missing")?;
                    if matched || payload != vec![0x5c; DATAGRAM_BYTES] {
                        return Err("synthetic payload mismatch".into());
                    }
                    matched = true;
                    if withhold_reply {
                        println!(
                            "{}",
                            json!({"event":"rtc-waiting", "phase":"native-received-synthetic-without-reply", "memberStableId":connection.stable_id()})
                        );
                    }
                }
                Some(DataChannelEvent::OnClose) | None => {
                    return Err("channel closed before completion".into());
                }
                _ => {}
            }
        }
        let dtls = sctp.transport();
        let ice = dtls.ice_transport();
        let pair = ice
            .get_selected_candidate_pair()
            .await?
            .ok_or("selected pair absent")?;
        let report = json!({"library":"webrtc 0.21.5","features":["runtime-tokio","crypto-ring"],"iceServers":[],"turnServers":[],"openedMs":opened_ms,"channel":attributes,"maxMessageSize":max_message,"ice":format!("{:?}",ice.state().await?),"dtls":format!("{:?}",dtls.state().await?),"sctp":format!("{:?}",sctp.state().await?),"selectedPair":{"local":pair.local(),"remote":pair.remote()},"matchedBytes":DATAGRAM_BYTES,"sentBytes":DATAGRAM_BYTES,"txPeakBytes":tx.peak_bytes(),"rxPeakBytes":rx.peak_bytes(),"queueMessageLimit":tx.message_limit(),"txPeakMessages":tx.peak_messages(),"rxPeakMessages":rx.peak_messages(),"sendBufferLimit":QUEUE_BYTES,"sctpReceiveBufferLimit":QUEUE_BYTES,"adapterSyntheticPayloadCopies":{"txVecToBytesMut":1,"rxBytesToVec":1,"libraryInternalCopies":"not instrumented"},"outstandingBytes":dc.outstanding_bytes().await?,"events":events.lock().unwrap().clone(),"bindingMatched":true,"memberStableId":connection.stable_id()});
        dc.close().await?;
        Ok::<_, Box<dyn Error + Send + Sync>>(report)
    };
    let outcome = tokio::select! {
        outcome=tokio::time::timeout(Duration::from_secs(55),outcome) => outcome.map_err(|_| "RTC total deadline exceeded".into()).and_then(|result| result),
        _=connection.closed()=>Err("RTC signaling M closed".into()),
    };
    tx.close();
    rx.close();
    let close_result = pc.close().await;
    drop(pc);
    // close aborts its owned driver; allow the executor to drop aborted socket futures.
    tokio::task::yield_now().await;
    let socket_after = sockets();
    let cleanup = json!({"pcClosed":close_result.is_ok(),"txBytes":tx.bytes(),"rxBytes":rx.bytes(),"ownedPumpTasks":0,"socketBefore":socket_before,"socketAfter":socket_after});
    println!(
        "{}",
        json!({"event":"rtc-cleanup","cleanup":cleanup,"failure":outcome.as_ref().err().map(ToString::to_string)})
    );
    let mut report = outcome?;
    close_result?;
    report["cleanup"] = cleanup;
    frame(send, &report).await?;
    send.finish()?;
    println!("{}", json!({"event":"rtc","report":report}));
    Ok(())
}

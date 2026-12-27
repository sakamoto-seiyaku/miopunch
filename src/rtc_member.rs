//! Experimental Ordinary-M RTC coordinator and owned native DataChannel pump.
//! Signaling and echo streams stay on the original admitted Connection.
use crate::connection_coordinator::ControlFailure;
use crate::control_protocol::AuthenticatedControl;
use crate::{
    admission_gate::{AdmissionGate, ProtocolScope},
    rtc_association::{
        CHANNEL_ID, CONTINUITY_BINDING_LABEL, CONTINUITY_MARKER, DATAGRAM_CHANNEL_LABEL,
        DATAGRAM_CHANNEL_PROTOCOL, QUEUE_BYTES, RTC_PROBE_TRICKLE_MARKER, RtcDeadline,
        attempt_context, datagram_channel_parameters,
    },
    rtc_probe::{self, LocalIceSignal, Result},
    rtc_transport::{MAX_DATAGRAM, RtcDatagramIo, RtcRouteLease, RtcTransport, TRANSPORT_ID},
    rtc_wire::{
        RtcTrickleFrame, TrickleCandidateBuffer, end_of_candidates_value, parse_trickle_frame,
        read_frame, read_optional_frame, trickle_candidate_value, write_frame,
    },
};
use bytes::BytesMut;
use futures_util::future::poll_fn;
use iroh::endpoint::{Connection, ControlExchange, ControlHandle, RecvStream, SendStream};
use iroh_base::CustomAddr;
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit},
    peer_connection::{
        PeerConnection, RTCIceCandidateInit, RTCSessionDescription, RTCStatsReportEntry,
        StatsSelector,
    },
};

fn session_binding(connection: &(impl AuthenticatedControl + ?Sized)) -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    connection
        .export_keying_material(&mut bytes, CONTINUITY_BINDING_LABEL, &[])
        .map_err(|_| "original M exporter unavailable")?;
    Ok(bytes)
}

/// Preserve ordinary echo requests and the step-4 synthetic protocol while
/// exposing one bounded, long-lived continuity stream for the step-5 fixture.
pub async fn serve_stream(
    local_id: iroh_base::EndpointId,
    connection: Connection,
    gate: AdmissionGate,
    _transport: RtcTransport,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    let mut prefix = [0; 4];
    let mut length = 0;
    while length < prefix.len() {
        match recv.read(&mut prefix[length..]).await? {
            Some(n) => length += n,
            None => break,
        }
    }

    if length == 4 && &prefix == CONTINUITY_MARKER {
        let binding = session_binding(&connection)?;
        let stream_id = send.id().to_string();
        while let Some(message) = read_optional_frame(&mut recv, 4096).await? {
            if !gate.allows(&connection, ProtocolScope::Member) {
                return Err("continuity M is no longer qualified".into());
            }
            if message["sequence"].as_u64().is_none() || message["payload"].as_str().is_none() {
                return Err("invalid continuity request".into());
            }
            write_frame(&mut send, &json!({"sequence":message["sequence"],"payload":message["payload"],"streamId":stream_id,"stableId":connection.stable_id(),"bindingUnchanged":session_binding(&connection)? == binding})).await?;
        }
        send.finish()?;
        return Ok(());
    }
    if length == 4 && &prefix == RTC_PROBE_TRICKLE_MARKER {
        let value = read_frame(&mut recv).await?;
        if value["protocol"] != "miocube/rtc-probe/1" {
            return Err("invalid RTC trickle probe protocol".into());
        }
        rtc_probe::serve_trickle(
            &connection,
            &gate,
            local_id.to_string(),
            value,
            &mut send,
            &mut recv,
        )
        .await?;
        return Ok(());
    }
    let mut request = prefix[..length].to_vec();
    request.extend(recv.read_to_end(65536 - length).await?);
    if let Ok(value) = serde_json::from_slice::<Value>(&request)
        && value["protocol"] == "miocube/rtc-probe/1"
    {
        rtc_probe::serve(&connection, &gate, local_id.to_string(), value, &mut send).await?;
        return Ok(());
    }
    if request == b"PING" {
        if !gate.allows(&connection, ProtocolScope::Member) {
            return Err("member message M is no longer qualified".into());
        }
        #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
        if noq_proto::packet_witness::enabled() {
            use sha2::{Digest, Sha256};
            noq_proto::packet_witness::emit_ordinary_stream(
                connection.stable_id(),
                send.id(),
                4,
                &format!("{:x}", Sha256::digest(b"PONG")),
            );
        }
        crate::member_message::respond(&request, &mut send).await?;
    } else {
        send.write_all(&request).await?;
        send.finish()?;
    }
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        json!({"event":"business","bytes":request.len(),"stableId":connection.stable_id(),
            "alpn":String::from_utf8_lossy(connection.alpn()),"streamId":send.id().to_string(),
            "memberMessage":request==b"PING","reply":if request==b"PING"{Some("PONG")}else{None}})
    );
    Ok(())
}

#[derive(Default)]
struct PumpStats {
    sent_packets: AtomicU64,
    sent_bytes: AtomicU64,
    received_packets: AtomicU64,
    received_bytes: AtomicU64,
    buffer_peak: AtomicU64,
    observation: Mutex<Value>,
}
impl PumpStats {
    // Read-only last production-loop observation; never gates work or invents a packet.
    fn observe_pump(
        &self,
        phase: &'static str,
        pending_length: usize,
        outstanding: Option<usize>,
        blocked_cause: Option<&'static str>,
    ) {
        let mut state = self.observation.lock().unwrap();
        if state["phase"] == phase
            && state["pendingLength"] == pending_length
            && state["outstandingBytes"] == json!(outstanding)
            && state["blockedCause"] == json!(blocked_cause)
        {
            return;
        }
        let sequence = state["sequence"].as_u64().unwrap_or(0) + 1;
        *state = json!({"version":1,"sequence":sequence,"phase":phase,
            "pendingLength":pending_length,"outstandingBytes":outstanding,
            "blockedCause":blocked_cause,
            "monotonicMs":crate::rtc_transport::diagnostic_monotonic_ms()});
    }
    fn pump_observation(&self) -> Value {
        self.observation.lock().unwrap().clone()
    }
    fn finish_pump_observation(&self, actually_active: bool) {
        let mut state = self.observation.lock().unwrap();
        let discarded = state["pendingLength"].as_u64();
        let sequence = state["sequence"].as_u64().unwrap_or(0) + 1;
        *state = json!({"version":1,"sequence":sequence,"phase":"pump-work-ended",
            "pendingDiscardedOnWorkEnd":discarded,"pendingLength":0,
            "routeActuallyActiveAtExit":actually_active,
            "monotonicMs":crate::rtc_transport::diagnostic_monotonic_ms()});
    }
    fn report(&self) -> Value {
        json!({"actualSentPackets":self.sent_packets.load(Ordering::Relaxed),"actualSentBytes":self.sent_bytes.load(Ordering::Relaxed),
            "actualReceivedPackets":self.received_packets.load(Ordering::Relaxed),"actualReceivedBytes":self.received_bytes.load(Ordering::Relaxed),
            "droppedQuicPackets":0,"droppedQuicBytes":0,"bufferPeak":self.buffer_peak.load(Ordering::Relaxed)})
    }
}

#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
fn trace_actual_pump_packet(stage: &'static str, io: &RtcDatagramIo, packet: &[u8]) {
    if !noq_proto::packet_witness::enabled() {
        return;
    }
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(packet));
    noq_proto::packet_witness::emit_pump(
        stage,
        io.report().original_stable_id,
        packet.len(),
        &digest,
        io.is_active(),
        crate::rtc_transport::diagnostic_monotonic_ms(),
    );
}

async fn pump(
    original: iroh::endpoint::WeakControlConnection,
    channel: Arc<dyn DataChannel>,
    io: RtcDatagramIo,
    stats: Arc<PumpStats>,
) -> Result<()> {
    let _driver = io.pump_guard();
    // Same real pending packet, owned by pump until one synchronous terminal
    // witness after while_active drops the work future. Never reused or requeued.
    let mut pending: Option<Vec<u8>> = None;
    let work = async {
        let closed = original.closed();
        tokio::pin!(closed);
        let mut blocked = false;
        let mut blocked_cause = None;
        stats.observe_pump("work-started", 0, None, None);
        loop {
            stats.observe_pump(
                "querying-actual-capacity",
                pending.as_ref().map_or(0, Vec::len),
                None,
                blocked_cause,
            );
            let outstanding = channel.outstanding_bytes().await?;
            stats
                .buffer_peak
                .fetch_max(outstanding as u64, Ordering::Relaxed);
            let writable = !blocked
                && pending
                    .as_ref()
                    .is_some_and(|packet| outstanding + packet.len() <= QUEUE_BYTES);
            if pending.is_some() && !writable {
                stats.observe_pump(
                    "capacity-blocked",
                    pending.as_ref().unwrap().len(),
                    Some(outstanding),
                    blocked_cause.or(Some("actual-outstanding-plus-packet-exceeds-queue-bytes")),
                );
            }
            tokio::select! { biased;
                _ = &mut closed => return Ok(()),
                event = channel.poll() => match event {
                    Some(DataChannelEvent::OnMessage(message)) => {
                        if message.is_string || message.data.len() > MAX_DATAGRAM { return Err("RTC bridge requires bounded binary datagrams".into()); }
                        stats.received_packets.fetch_add(1, Ordering::Relaxed);
                        stats.received_bytes.fetch_add(message.data.len() as u64, Ordering::Relaxed);
                        io.receive(message.data.to_vec())?;
                    }
                    Some(DataChannelEvent::OnBufferedAmountLow) => {
                        blocked = false; blocked_cause = None;
                        stats.observe_pump("actual-buffer-low-event", pending.as_ref().map_or(0, Vec::len), Some(outstanding), None);
                    },
                    Some(DataChannelEvent::OnClose | DataChannelEvent::OnClosing | DataChannelEvent::OnError) | None => return Err("RTC DataChannel ended".into()),
                    _ => {}
                },
                packet = poll_fn(|cx| {
                    let actual = io.poll_outbound(cx);
                    if matches!(actual, std::task::Poll::Pending) {
                        stats.observe_pump("actual-outbound-poll-pending", 0, Some(outstanding), None);
                    }
                    actual
                }), if pending.is_none() => {
                    let packet = packet?;
                    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                    trace_actual_pump_packet("actual-pump-dequeued", &io, &packet);
                    stats.observe_pump("actual-packet-dequeued", packet.len(), Some(outstanding), None);
                    pending = Some(packet);
                    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                    io.after_actual_pending_fixture(pending.as_ref().unwrap()).await?;
                },
                result = async {
                    stats.observe_pump("actual-try-send-started", pending.as_ref().unwrap().len(), Some(outstanding), None);
                    if !io.is_active() { return Err(webrtc::error::Error::ErrClosedPipe); }
                    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                    trace_actual_pump_packet("actual-pump-try-send-enter", &io, pending.as_ref().unwrap());
                    channel.try_send(BytesMut::from(pending.as_ref().unwrap().as_slice())).await
                }, if writable => match result {
                    Ok(()) => {
                        let packet = pending.take().unwrap();
                        #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                        trace_actual_pump_packet("actual-pump-try-send-accepted", &io, &packet);
                        stats.sent_packets.fetch_add(1, Ordering::Relaxed);
                        stats.sent_bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
                        stats.observe_pump("actual-try-send-accepted", 0, None, None);
                    }
                    Err(webrtc::error::Error::ErrSendBufferFull) => {
                        #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                        trace_actual_pump_packet("actual-pump-try-send-buffer-full", &io, pending.as_ref().unwrap());
                        blocked = true; blocked_cause = Some("actual-try-send-ErrSendBufferFull");
                        stats.observe_pump("capacity-blocked", pending.as_ref().unwrap().len(), Some(outstanding), blocked_cause);
                    },
                    Err(error) => return Err(error.into()),
                },
            }
        }
    };
    let outcome = io.while_active(work).await;
    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    if let Some(packet) = pending.as_ref() {
        trace_actual_pump_packet("actual-pump-pending-drop-after-work", &io, packet);
    }
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miocube-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    io.observe_actual_pending_work_end(pending.as_deref());
    drop(pending.take());
    stats.finish_pump_observation(io.is_active());
    outcome?
}

async fn send_local_trickle(
    exchange: &ControlExchange,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    attempt: &str,
    binding: &str,
    signal: LocalIceSignal,
    local_eoc_sent: &mut bool,
) -> Result<()> {
    match signal {
        LocalIceSignal::Candidate(init) => {
            if !init.candidate.is_empty() && profile.allow_local_candidate(&init.candidate)? {
                let frame = trickle_candidate_value(
                    attempt,
                    binding,
                    init.candidate,
                    init.sdp_mid,
                    init.sdp_mline_index,
                );
                crate::rtc_wire::write_control(exchange, &frame).await?;
            }
        }
        LocalIceSignal::EndOfCandidates => {
            if !*local_eoc_sent {
                *local_eoc_sent = true;
                let frame = end_of_candidates_value(attempt, binding);
                crate::rtc_wire::write_control(exchange, &frame).await?;
            }
        }
    }
    Ok(())
}

async fn apply_remote_trickle(
    pc: &Arc<dyn PeerConnection>,
    profile: &crate::rtc_ice_profile::RtcIceProfile,
    frame: RtcTrickleFrame,
    remote_eoc_received: &mut bool,
    remote_candidates_applied: &mut usize,
) -> Result<()> {
    match frame {
        RtcTrickleFrame::TrickleCandidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
        } => {
            if *remote_candidates_applied >= crate::rtc_wire::MAX_BUFFERED_TRICKLE_CANDIDATES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "RTC remote trickle candidate limit exceeded",
                )
                .into());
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
            *remote_candidates_applied += 1;
        }
        RtcTrickleFrame::EndOfCandidates => {
            *remote_eoc_received = true;
        }
    }
    Ok(())
}

async fn path_probe(
    lease: &RtcRouteLease,
    connection: &(impl AuthenticatedControl + ?Sized),
    budget: RtcDeadline,
) -> Result<crate::rtc_transport::RtcPathProbe> {
    loop {
        budget.remaining()?;
        match lease.start_probe(connection) {
            Ok(probe) => return Ok(probe),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(error) => return Err(error.into()),
        }
    }
}

async fn stats(pc: &Arc<dyn PeerConnection>) -> Value {
    let stats = pc.get_stats(Instant::now(), StatsSelector::None).await;
    let mut entries = Vec::new();
    for entry in stats.iter() {
        let value = match entry {
            RTCStatsReportEntry::Transport(value) => serde_json::to_value(value),
            RTCStatsReportEntry::IceCandidatePair(value) => serde_json::to_value(value),
            RTCStatsReportEntry::LocalCandidate(value)
            | RTCStatsReportEntry::RemoteCandidate(value) => serde_json::to_value(value),
            RTCStatsReportEntry::DataChannel(value) => serde_json::to_value(value),
            _ => continue,
        };
        if let Ok(value) = value {
            entries.push(value);
        }
        if entries.len() == 128 {
            break;
        }
    }
    json!(entries)
}

async fn upgrade(
    connection: &ControlHandle,
    gate: &AdmissionGate,
    transport: &RtcTransport,
    mut request: Value,
    exchange: &ControlExchange,
    control: bool,
    unified: crate::connection_coordinator::ProtectedAttempt,
    active: bool,
    active_deadline: Option<n0_future::time::Instant>,
) -> Result<Option<crate::connection_coordinator::PreparedPath>> {
    let offerer = unified.rtc_role == crate::connection_coordinator::RtcRole::Offerer;
    let remaining_ms = request["remainingMs"]
        .as_u64()
        .filter(|value| *value > 0 && *value <= crate::connection_budget::MAX_MS)
        .ok_or("RTC caller remainder invalid")?;
    let remote_deadline = n0_future::time::Instant::now() + Duration::from_millis(remaining_ms);
    let caller_deadline = active_deadline.or_else(|| connection.caller_deadline());
    let peer_budget_receiver =
        control && !active && unified.rtc_role == crate::connection_coordinator::RtcRole::Answerer;
    if caller_deadline.is_none() && !peer_budget_receiver {
        return Err("RTC caller deadline absent".into());
    }
    let budget =
        caller_deadline.map(|deadline| RtcDeadline::from_caller(deadline.min(remote_deadline)));
    let qualification = gate
        .path_qualification(connection)
        .ok_or("RTC requires current Ordinary M")?;
    let proof = gate.proof_for(connection).ok_or("RTC M proof missing")?;
    let attempt = request["attempt"]
        .as_str()
        .filter(|attempt| hex::decode(attempt).is_ok_and(|bytes| bytes.len() == 16))
        .ok_or("RTC attempt invalid")?
        .to_owned();
    let context = attempt_context(
        &attempt,
        proof.scope().network_id(),
        proof.scope().secret_generation(),
        &if offerer {
            connection.id()
        } else {
            connection.remote_id()
        }
        .to_string(),
        &if offerer {
            connection.remote_id()
        } else {
            connection.id()
        }
        .to_string(),
    );
    if !matches!(
        unified.rtc_role,
        crate::connection_coordinator::RtcRole::Offerer
            | crate::connection_coordinator::RtcRole::Answerer
    ) || !unified.matches(&attempt)
    {
        return Err(ControlFailure::InvalidControl.into_io().into());
    }
    let quic_dialer = unified.quic_dialer_for(connection.id(), connection);
    if request["protocol"] != crate::rtc_association::UNIFIED_RTC_PROTOCOL
        || request["context"] != context
        || request["binding"].as_str()
            != Some(rtc_probe::binding(connection, context.as_bytes())?.as_str())
        || request["channel"] != datagram_channel_parameters()
        || request["quicDialer"] != quic_dialer.to_string()
        || request["rtcOfferer"]
            != if offerer {
                connection.id()
            } else {
                connection.remote_id()
            }
            .to_string()
        || request["rtcAnswerer"]
            != if offerer {
                connection.remote_id()
            } else {
                connection.id()
            }
            .to_string()
    {
        return Err(ControlFailure::InvalidControl.into_io().into());
    }
    let offer = if offerer {
        None
    } else {
        if request["description"]["type"] != "offer" {
            return Err(ControlFailure::InvalidControl.into_io().into());
        }
        let offer: RTCSessionDescription = serde_json::from_value(request["description"].clone())?;
        transport.ice_profile().check_remote_sdp(&offer.sdp)?;
        Some(offer)
    };
    // Initial unified incoming M may have no local caller metadata. Only after
    // validating its protected request can the answerer use the peer's existing
    // remaining budget. Keep the receive-time deadline; never restart a stage.
    let budget = budget.unwrap_or_else(|| RtcDeadline::from_caller(remote_deadline));
    let current = qualification.clone();
    let attempt_live = Arc::new(AtomicBool::new(true));
    let live = attempt_live.clone();
    let lease = transport.reserve_with_updates(
        connection,
        move || current.is_current() && live.load(Ordering::Acquire),
        qualification.updates(),
    )?;
    if !offerer {
        lease.set_remote(CustomAddr::from_parts(
            TRANSPORT_ID,
            &hex::decode(request["route"].as_str().ok_or("RTC peer route missing")?)?,
        ))?;
    }
    let socket_before = rtc_probe::sockets();
    let (trickle_tx, mut trickle_rx) = tokio::sync::mpsc::channel(128);
    let events = Arc::new(Mutex::new(Vec::new()));
    let preparation_io = lease.io();
    let pc = preparation_io
        .while_current(tokio::time::timeout(
            budget.remaining()?,
            rtc_probe::peer_with_trickle(trickle_tx, events.clone(), &transport.ice_profile()),
        ))
        .await???;
    // Dropping a hook future must retire its exact route and close the PC,
    // even when it never reaches the explicit result/cleanup tail.
    let mut cancellation_cleanup = CancelRtc {
        io: lease.io(),
        live: attempt_live.clone(),
        pc: Some(pc.clone()),
        pump: None,
        events: events.clone(),
        peer: connection.remote_id().to_string(),
    };
    let pump_stats = Arc::new(PumpStats::default());
    let mut owned_pump = None;
    let mut initial_unified_probe = None;
    // A diagnostic may retain the actual channel until the finite PC-cleanup
    // hold ends. No IO/pump/M is retained or reactivated by this extra handle.
    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    let mut fixture_channel: Option<Arc<dyn DataChannel>> = None;
    let (pump_done_tx, mut pump_done_rx) = tokio::sync::oneshot::channel::<String>();
    let mut pump_done_tx = Some(pump_done_tx);
    let stable_before = connection.stable_id();
    let binding_before = session_binding(connection)?;

    let work = async {
        let (dc, attributes, _sctp, max_message_size) = preparation_io.while_current(async {
            let dc = pc
                .create_data_channel(
                    DATAGRAM_CHANNEL_LABEL,
                    Some(RTCDataChannelInit {
                        ordered: false,
                        max_retransmits: Some(0),
                        negotiated: Some(CHANNEL_ID),
                        protocol: DATAGRAM_CHANNEL_PROTOCOL.into(),
                        ..Default::default()
                    }),
                )
                .await?;
            dc.set_buffered_amount_low_threshold((QUEUE_BYTES - MAX_DATAGRAM) as u32)
                .await?;
            #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
            if control && transport.holds_cleanup_fixture() {
                fixture_channel = Some(dc.clone());
            }
            let binding_str = request["binding"]
                .as_str()
                .ok_or("RTC binding missing")?
                .to_owned();
            let mut remote_trickle_buffer = TrickleCandidateBuffer::default();
            let mut local_eoc_sent = false;
            let mut remote_eoc_received = false;

            if offerer {
                let offer = pc.create_offer(None).await?;
                pc.set_local_description(offer).await?;

                let mut offer = pc
                    .local_description()
                    .await
                    .ok_or("RTC native offer absent")?;
                offer.sdp = transport.ice_profile().local_sdp(&offer.sdp)?;

                request["description"] = serde_json::to_value(offer)?;
                request["route"] = json!(hex::encode(lease.local_addr().data()));
                request["remainingMs"] = json!(budget.remaining()?.as_millis() as u64);
                request["trickleIce"] = json!(true);

                crate::rtc_wire::write_control(exchange, &request).await?;

                let answer_deadline = tokio::time::Instant::now() + budget.remaining()?;
                let answer_sleep = tokio::time::sleep_until(answer_deadline);
                tokio::pin!(answer_sleep);
                let mut read_fut = Box::pin(crate::rtc_wire::read_control(exchange));
                let answer = loop {
                    tokio::select! { biased;
                        _ = &mut answer_sleep => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "RTC caller deadline exceeded",
                            ).into());
                        }
                        incoming = &mut read_fut => {
                            let message = incoming?;
                            if let Some(frame) = parse_trickle_frame(&message, &attempt, &binding_str)? {
                                if let RtcTrickleFrame::TrickleCandidate { ref candidate, .. } = frame {
                                    transport.ice_profile().check_remote_candidate(candidate)?;
                                }
                                remote_trickle_buffer.push_frame(frame)?;
                                read_fut = Box::pin(crate::rtc_wire::read_control(exchange));
                            } else if message["kind"] == "answer" {
                                break message;
                            } else {
                                return Err(format!("expected RTC answer, got {}", message["kind"]).into());
                            }
                        }
                        sig = trickle_rx.recv(), if !local_eoc_sent => {
                            let sig = sig.unwrap_or(LocalIceSignal::EndOfCandidates);
                            send_local_trickle(
                                exchange,
                                &transport.ice_profile(),
                                &attempt,
                                &binding_str,
                                sig,
                                &mut local_eoc_sent,
                            )
                            .await?;
                        }
                    }
                };
                drop(read_fut);

                if answer["attempt"] != request["attempt"]
                    || answer["binding"] != request["binding"]
                    || answer["channel"] != datagram_channel_parameters()
                    || answer["description"]["type"] != "answer"
                {
                    return Err(ControlFailure::InvalidControl.into_io().into());
                }
                let remote: RTCSessionDescription =
                    serde_json::from_value(answer["description"].clone())?;
                transport.ice_profile().check_remote_sdp(&remote.sdp)?;

                lease.set_remote(CustomAddr::from_parts(
                    TRANSPORT_ID,
                    &hex::decode(answer["route"].as_str().ok_or("RTC peer route missing")?)?,
                ))?;

                pc.set_remote_description(remote).await?;
                remote_eoc_received |= remote_trickle_buffer.is_end_of_candidates();
                for (candidate, sdp_mid, sdp_mline_index) in remote_trickle_buffer.drain() {
                    pc.add_ice_candidate(RTCIceCandidateInit {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        username_fragment: None,
                        url: None,
                    })
                    .await?;
                }
            } else {
                pc.set_remote_description(offer.ok_or("RTC peer offer absent")?)
                    .await?;
                pc.set_local_description(pc.create_answer(None).await?)
                    .await?;
                let mut answer = pc
                    .local_description()
                    .await
                    .ok_or("RTC native answer absent")?;
                answer.sdp = transport.ice_profile().local_sdp(&answer.sdp)?;

                crate::rtc_wire::write_control(
                    exchange,
                    &json!({
                        "kind": "answer",
                        "attempt": request["attempt"],
                        "binding": request["binding"],
                        "channel": datagram_channel_parameters(),
                        "description": answer,
                        "route": hex::encode(lease.local_addr().data()),
                        "authorizationRevision": qualification.revision(),
                        "resourceRevision": transport.resource_revision(),
                        "trickleIce": true,
                    }),
                )
                .await?;
            }

            let open_deadline = tokio::time::Instant::now() + budget.remaining()?;
            let open_sleep = tokio::time::sleep_until(open_deadline);
            tokio::pin!(open_sleep);
            let mut dc_poll = Box::pin(dc.poll());
            let mut read_fut = Box::pin(crate::rtc_wire::read_control(exchange));
            let mut remote_candidates_applied: usize = 0;
            loop {
                tokio::select! { biased;
                    _ = &mut open_sleep => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "RTC caller deadline exceeded",
                        ).into());
                    }
                    event = &mut dc_poll => match event {
                        Some(DataChannelEvent::OnOpen) => break,
                        Some(DataChannelEvent::OnClose | DataChannelEvent::OnError) | None => {
                            return Err("RTC native channel did not open".into());
                        }
                        _ => {
                            dc_poll = Box::pin(dc.poll());
                        }
                    },
                    sig = trickle_rx.recv(), if !local_eoc_sent => {
                        let sig = sig.unwrap_or(LocalIceSignal::EndOfCandidates);
                        send_local_trickle(
                            exchange,
                            &transport.ice_profile(),
                            &attempt,
                            &binding_str,
                            sig,
                            &mut local_eoc_sent,
                        )
                        .await?;
                    },
                    incoming = &mut read_fut, if !remote_eoc_received => match incoming {
                        Ok(value) => {
                            if let Some(frame) = parse_trickle_frame(&value, &attempt, &binding_str)? {
                                apply_remote_trickle(
                                    &pc,
                                    &transport.ice_profile(),
                                    frame,
                                    &mut remote_eoc_received,
                                    &mut remote_candidates_applied,
                                )
                                .await?;
                            } else if value["kind"] == "failed" {
                                return Err(format!("RTC peer failed: {}", value["failure"]).into());
                            }
                            if !remote_eoc_received {
                                read_fut = Box::pin(crate::rtc_wire::read_control(exchange));
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                            return Err(err.into());
                        }
                        Err(_) => {
                            remote_eoc_received = true;
                        }
                    },
                }
            }
            drop(dc_poll);
            drop(read_fut);

            let attributes = rtc_probe::channel_attributes(&dc).await?;
            let mut parameters = datagram_channel_parameters();
            parameters["readyState"] = "Open".into();
            if attributes != parameters {
                return Err(format!("RTC data channel profile mismatch: {attributes}").into());
            }
            let sctp = pc.sctp().await.ok_or("SCTP unavailable")?;
            let max_message_size = sctp.max_message_size().await?;
            if max_message_size < MAX_DATAGRAM as u32 {
                return Err("RTC negotiated maximum below bridge bound".into());
            }

            lease.activate()?;
            // The route stores only a weak observer handle after the cancellation
            // guard owns the strong PC and the route is active. This preserves the
            // exact association without changing its cleanup lifetime.
            lease.attach_peer_connection(&pc)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((dc, attributes, sctp, max_message_size))
        }).await??;
        // Preparation relinquishes its watcher before the pump acquires it.
        let original = connection.weak_handle();
        let io = lease.io();
        let traffic = pump_stats.clone();
        // Optional read-only attachment is supplied by the transport-owned proposal.
        // The closure owns stats only, never a strong M/PC or pending packet.
        #[cfg(all(
            feature = "rtc-probe",
            any(test, feature = "miocube-test-hooks"),
            not(target_arch = "wasm32")
        ))]
        {
            let observed = pump_stats.clone();
            lease.attach_pump_observation(Arc::new(move || observed.pump_observation()))?;
        }
        let stable = connection.stable_id();
        let done = pump_done_tx.take().ok_or("RTC pump already started")?;
        owned_pump = Some(tokio::spawn(async move {
            let result = pump(original, dc, io.clone(), traffic.clone()).await;
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                json!({"event":"rtc-pump-ended","stableId":stable,"active":io.is_active(),"qualified":io.report().qualified,"failure":result.as_ref().err().map(ToString::to_string),
                    "retirementDiagnostic":io.retirement_diagnostic(),
                    "pumpObservation":traffic.pump_observation(),
                    "monotonicMs":crate::rtc_transport::diagnostic_monotonic_ms()})
            );
            let _ = done.send(
                result
                    .as_ref()
                    .err()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "RTC pump ended".into()),
            );
            result
        }));
        cancellation_cleanup.pump = owned_pump
            .as_ref()
            .map(tokio::task::JoinHandle::abort_handle);

        // Both endpoints validate their exact route independently. Active M
        // keeps the lease validation-only until the common Ready barrier;
        // initial Control M preserves its restricted control seal.
        if connection.side().is_client() {
            unified
                .log
                .phase("path-open", json!({"routeKind":"rtc"}))
                .run(async {
                    loop {
                        budget.remaining()?;
                        let result = if active {
                            connection
                                .open_data_transport_path(iroh::TransportAddr::Custom(
                                    lease.remote_addr()?,
                                ))
                                .await
                        } else {
                            connection.open_control_path(lease.remote_addr()?).await
                        };

                        match result {
                            Ok(()) => break,
                            Err(cause) if cause.kind() == std::io::ErrorKind::WouldBlock => {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            Err(cause) => return Err(cause.into()),
                        }
                    }
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                })
                .await?;
        }

        let (probe, started) = unified
            .log
            .phase("fresh-ack", json!({"routeKind":"rtc"}))
            .run(async {
                let started = budget.elapsed_ms();
                let probe = path_probe(&lease, connection, budget).await?;
                if active {
                    let observed = connection.paths();
                    let frames = observed
                        .iter()
                        .find(|path| path.id().to_string() == probe.path_id())
                        .map(|path| {
                            json!({"streamSent":path.stats().frame_tx.stream,
                        "streamReceived":path.stats().frame_rx.stream,
                        "datagramSent":path.stats().frame_tx.datagram,
                        "datagramReceived":path.stats().frame_rx.datagram})
                        });
                    let _ = writeln!(
                        std::io::stderr(),
                        "{}",
                        json!({"event":"rtc-active-progress","stage":"probe-created",
                    "stableId":connection.stable_id(),"pathId":probe.path_id(),
                    "probeWatermark":probe.watermark(),"acknowledged":probe.is_acknowledged().ok(),
                    "frames":frames,"elapsedMs":budget.elapsed_ms(),
                    "rtcRole":if offerer {"offerer"} else {"answerer"}})
                    );
                }
                while !probe.is_acknowledged()? {
                    budget.remaining()?;
                    if !qualification.is_current() || !lease.io().is_active() {
                        return Err("RTC initial qualification retired during probe".into());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((probe, started))
            })
            .await?;
        if active {
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                json!({"event":"rtc-active-progress","stage":"probe-acknowledged",
                    "stableId":connection.stable_id(),"pathId":probe.path_id(),
                    "probeWatermark":probe.watermark(),"elapsedMs":budget.elapsed_ms()})
            );
        }

        if !qualification.is_current() || !gate.allows(connection, ProtocolScope::Member) {
            return Err("RTC initial qualification changed before control seal".into());
        }
        let paths = connection.paths();
        let path = paths
            .iter()
            .find(|path| path.id().to_string() == probe.path_id())
            .ok_or("RTC initial exact path disappeared")?;
        let frames = json!({"streamSent":path.stats().frame_tx.stream,"streamReceived":path.stats().frame_rx.stream,
                "datagramSent":path.stats().frame_tx.datagram,"datagramReceived":path.stats().frame_rx.datagram});
        if !active {
            lease.retain(connection, &probe)?;
            connection
                .retain_control_data_transport_path(lease.remote_addr()?)
                .await?;
        }

        exchange.finish_send().await?;
        let report = json!({"prepared":true,"finalized":false,"switched":false,
                "memberStableId":stable_before,"stableUnchanged":connection.stable_id()==stable_before,
                "bindingUnchanged":session_binding(connection)?==binding_before,"freshAck":true,
                "initialFreshAck":true,"initialProbeWatermark":probe.watermark(),"probeWatermark":probe.watermark(),
                "pathId":probe.path_id(),"freshProbeStartedMs":started,"freshAckMs":budget.elapsed_ms(),
                "beforeRetainFrames":frames,"finalReleaseFreshAck":false,"channel":attributes,
                "maxMessageSize":max_message_size,"authorizationRevision":qualification.revision(),
                "secretGeneration":proof.scope().secret_generation(),"resourceRevision":transport.resource_revision(),
                "quicRole":if connection.side().is_client(){"client"}else{"server"},
                "rtcRole":if offerer{"offerer"}else{"answerer"},"route":lease.report(),"dataChannel":pump_stats.report()});
        initial_unified_probe = Some(probe);
        return Ok(report);
    };
    let outcome = tokio::select! { biased;
        _ = connection.closed() => Err("RTC original M closed".into()),
        failure = &mut pump_done_rx => Err(failure.unwrap_or_else(|_| "RTC pump completion lost".into()).into()),
        result = tokio::time::timeout(budget.remaining().unwrap_or(Duration::ZERO), work) => result.map_err(|_| Box::<dyn std::error::Error + Send + Sync>::from("RTC caller deadline exceeded")).and_then(|result| result),
    };

    if outcome.is_ok() {
        use crate::connection_coordinator::PreparedPath;
        let mut report = outcome.unwrap();
        let probe = Arc::new(
            initial_unified_probe
                .take()
                .ok_or("RTC initial proof absent")?,
        );
        let initial_path = probe.path_id().to_owned();
        let initial_watermark = probe.watermark();
        let final_proof: Arc<Mutex<Option<Arc<crate::rtc_transport::RtcPathProbe>>>> =
            Arc::new(Mutex::new(None));
        let checked_final = final_proof.clone();
        let io = lease.io();
        let rollback_io = io.clone();
        let remote = lease.remote_addr()?;
        let original = connection.weak_handle();
        let gate = gate.clone();
        let transport = transport.clone();
        let retained_control = connection.clone();
        let pending = PreparedPath::candidate(
            connection,
            iroh::TransportAddr::Custom(remote),
            move || {
                if !io.is_active() {
                    return Err(ControlFailure::DataPathUnavailable.into_io());
                }
                if let Some(proof) = checked_final.lock().unwrap().as_ref()
                    && !proof.is_acknowledged()?
                {
                    return Err(ControlFailure::DataPathUnavailable.into_io());
                }
                Ok(())
            },
        )
        .with_proof(initial_path, initial_watermark, move || probe.is_acknowledged())
        .with_rollback(move || rollback_io.retire_with_reason("prepared-path-rollback"))
        .with_retain(move || {
            Box::pin(async move {
                // This finite finalizer owns only the narrowed path capability.
                // The post-release lifetime observer keeps a non-upgradable weak handle.
                let current = retained_control;
                if !original.is_open() {return Err(ControlFailure::DataPathUnavailable.into_io());}

                let finalize = async {

                    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
                    if control {
                        let actual = pump_stats.clone();
                        transport
                            .control_fixture_checkpoint(
                            crate::rtc_invalidation_fixture::ControlCheckpointStage::BeforeRelease,
                            &current,
                            &lease,
                            budget,
                            json!({"attempt":attempt,"stableId":stable_before,
                                "localRoute":hex::encode(lease.local_addr().data()),
                                "remoteRoute":hex::encode(lease.remote_addr()?.data()),
                                "pathId":report["pathId"],"freshAck":true,"bothConfirmed":true,
                                "probeWatermark":initial_watermark,"freshProbeStartedMs":report["freshProbeStartedMs"],
                                "freshAckMs":report["freshAckMs"],"source":gate.qualification_fixture(),
                                "resourceRevision":transport.resource_revision(),"resourceAllowed":transport.resource_allowed()}),
                            Arc::new(move || actual.report()),
                        )
                            .await?;
                    }

                    if !qualification.is_current()
                        || !gate.allows(&current, ProtocolScope::Member)
                        || !lease.io().is_active()
                    {
                        return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                    }

                    let started = budget.elapsed_ms();
                    let final_ack = Arc::new(lease.validate_release(&current, budget).await?);
                    if !qualification.is_current()
                        || !gate.allows(&current, ProtocolScope::Member)
                        || session_binding(&current).map_err(std::io::Error::other)? != binding_before
                    {
                        return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                    }
                    // The restricted control seal was installed once during
                    // preparation. Renew the exact lease, never reseal M.
                    lease.retain(&current, &final_ack)?;
                    if !control {
                        current.retain_data_transport_path(lease.remote_addr()?)
                            .await?;
                    }
                    report["prepared"] = json!(false);
                    report["finalized"] = json!(true);
                    if !active {
                        report["bothConfirmed"] = json!(true);
                    }
                    report["finalReleaseFreshAck"] = json!(true);
                    report["finalReleasePathId"] = json!(final_ack.path_id());
                    report["finalReleaseProbeWatermark"] = json!(final_ack.watermark());
                    report["finalReleaseProbeStartedMs"] = json!(started);
                    report["finalReleaseAckMs"] = json!(budget.elapsed_ms());
                    report["route"] = json!(lease.report());
                    report["dataChannel"] = pump_stats.report();
                    *final_proof.lock().unwrap() = Some(final_ack);

                    Ok::<_, std::io::Error>(())
                }
                .await;

                finalize?;
                budget.remaining()?;
                let pair = match pc.sctp().await {
                    Some(sctp) => sctp
                        .transport()
                        .ice_transport()
                        .get_selected_candidate_pair()
                        .await
                        .ok()
                        .flatten(),
                    None => None,
                };
                report["selectedPair"] = pair
                    .as_ref()
                    .map(|pair| json!({"local":pair.local(),"remote":pair.remote()}))
                    .unwrap_or(Value::Null);
                report["stats"] = stats(&pc).await;
                budget.remaining()?;
                if !qualification.is_current()
                    || !gate.allows(&current, ProtocolScope::Member)
                    || !lease.io().is_active()
                {
                    return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                }
                let _ = &report;
                tracing::debug!(
                    selected_local_type = ?pair.as_ref().map(|p| p.local().typ),
                    selected_remote_type = ?pair.as_ref().map(|p| p.remote().typ),
                    "RTC path established"
                );
                drop(current);
                let mut task = owned_pump.take();
                cancellation_cleanup.pc = None;
                cancellation_cleanup.pump = None;
                drop(cancellation_cleanup);
                tokio::spawn(async move {
                    if let Some(pump) = task.as_mut() {
                        tokio::select! { _ = original.closed() => {}, _ = pump => {} }
                    }
                    attempt_live.store(false, Ordering::Release);
                    lease.close();
                    if let Some(pump) = task {
                        if !pump.is_finished() {
                            pump.abort();
                            let _ = pump.await;
                        }
                    }
                    let closed = pc.close().await.is_ok();
                    drop(pc);
                    tokio::task::yield_now().await;
                    let _ = writeln!(std::io::stderr(), "{}", json!({"event":"rtc-path-cleanup","stableId":stable_before,
                        "switched":true,"cleanup":{"pcClosed":closed,"ownedPumpTasks":lease.report().owned_pump_tasks,
                        "txBytes":lease.report().tx_bytes,"rxBytes":lease.report().rx_bytes,
                        "activePumpTasks":transport.active_pumps(),"activeAssociations":transport.active_associations(),
                        "socketBefore":socket_before,"socketAfter":rtc_probe::sockets(),
                        "route":lease.report(),"dataChannel":pump_stats.report()}}));
                });
                Ok(())
            })
        });
        return Ok(Some(pending));
    }
    attempt_live.store(false, Ordering::Release);
    lease.close();
    if let Some(task) = owned_pump {
        task.abort();
        let _ = task.await;
    }
    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    if control && outcome.is_err() {
        if let Some(channel) = fixture_channel.as_ref() {
            let sctp_state = match pc.sctp().await {
                Some(sctp) => sctp.state().await.ok().map(|state| format!("{state:?}")),
                None => None,
            };
            let details = json!({"channel":rtc_probe::channel_attributes(channel).await.ok(),
                "sctpState":sctp_state,"originalOpen":connection.weak_handle().is_open(),
                "route":lease.report(),"socketCount":rtc_probe::sockets()});
            transport.record_cleanup_details_fixture(stable_before, details.clone());
            let _ = writeln!(
                std::io::stderr(),
                "{}",
                json!({"event":"rtc-native-cleanup-retired","stableId":stable_before,"details":details})
            );
        }
        transport
            .before_pc_close_fixture(stable_before, budget)
            .await;
    }
    // Capture finite native ICE/DTLS state before close overwrites it. The
    // route is already retired; diagnostics never retain or reactivate it.
    let failure_events = events.lock().unwrap().clone();
    let failure_stats = tokio::time::timeout(Duration::from_millis(250), stats(&pc))
        .await
        .unwrap_or(Value::Null);
    let closed = pc.close().await.is_ok();
    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    drop(fixture_channel);
    cancellation_cleanup.pc = None;
    cancellation_cleanup.pump = None;
    drop(pc);
    tokio::task::yield_now().await;
    let cleanup = json!({"pcClosed":closed,"txBytes":lease.report().tx_bytes,"rxBytes":lease.report().rx_bytes,"ownedPumpTasks":lease.report().owned_pump_tasks,"activePumpTasks":transport.active_pumps(),"socketBefore":socket_before,"socketAfter":rtc_probe::sockets(),"activeAssociations":transport.active_associations(),"dataChannel":pump_stats.report()});
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        json!({"event":"rtc-path-cleanup","stableId":stable_before,"peer":connection.remote_id(),
            "cleanup":cleanup,"failure":outcome.as_ref().err().map(ToString::to_string),
            "events":failure_events,"stats":failure_stats,"switched":outcome.is_ok()})
    );
    if let Err(error) = outcome {
        let _ = crate::rtc_wire::write_control(exchange, &json!({"kind":"failed","switched":false,"freshAck":false,"failure":error.to_string(),"cleanup":cleanup})).await;
        let _ = exchange.finish_send().await;
        return Err(error);
    }
    Ok(None)
}

struct CancelRtc {
    io: RtcDatagramIo,
    live: Arc<AtomicBool>,
    pc: Option<Arc<dyn PeerConnection>>,
    pump: Option<tokio::task::AbortHandle>,
    events: Arc<Mutex<Vec<Value>>>,
    peer: String,
}
impl Drop for CancelRtc {
    fn drop(&mut self) {
        // A successful handoff empties pc; the weak lifetime holder now owns
        // retirement. Normal cleanup already retired the route before emptying it.
        if let Some(pc) = self.pc.take() {
            self.live.store(false, Ordering::Release);
            if let Some(pump) = self.pump.take() {
                pump.abort();
            }
            // Arrange closure before retirement or diagnostics, even if a
            // shared diagnostic lock was poisoned by an earlier unwind.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = pc.close().await;
                });
            }
            let retired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.io.retire_with_reason("candidate-cancellation-cleanup");
            }));
            if retired.is_err() {
                let _ = writeln!(std::io::stderr(), "RTC route retirement failed");
            }
            // The enclosing deadline/control cancellation may drop `upgrade`
            // before its normal error tail. Preserve the last real ICE states
            // synchronously without delaying route retirement or PC closure.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let events = self
                    .events
                    .lock()
                    .map(|events| events.clone())
                    .unwrap_or_default();
                let route = self.io.report();
                let _ = writeln!(
                    std::io::stderr(),
                    "{}",
                    json!({"event":"rtc-candidate-cancelled",
                    "stableId":route.original_stable_id,"peer":self.peer,
                    "events":events,"route":route,
                    "monotonicMs":crate::rtc_transport::diagnostic_monotonic_ms()})
                );
            }));
        }
    }
}

pub(crate) async fn bootstrap_control_unified_handle(
    connection: &ControlHandle,
    gate: &AdmissionGate,
    transport: &RtcTransport,
    attempt: crate::connection_coordinator::ProtectedAttempt,
) -> std::io::Result<crate::connection_coordinator::PreparedPath> {
    use crate::connection_coordinator::RtcRole;
    let (exchange, request) = match attempt.rtc_role {
        RtcRole::Answerer => {
            let exchange = connection.accept_control_exchange().await?;
            let request = crate::rtc_wire::read_control(&exchange).await?;
            (exchange, request)
        }
        RtcRole::Offerer => {
            let proof = gate
                .proof_for(connection)
                .ok_or_else(|| ControlFailure::IdentityOrAdmissionRejected.into_io())?;
            let budget = RtcDeadline::from_caller(
                connection
                    .caller_deadline()
                    .ok_or_else(|| ControlFailure::InvalidControl.into_io())?,
            );
            let id = attempt.id_hex();
            let context = attempt_context(
                &id,
                proof.scope().network_id(),
                proof.scope().secret_generation(),
                &connection.id().to_string(),
                &connection.remote_id().to_string(),
            );
            let request = json!({"protocol":crate::rtc_association::UNIFIED_RTC_PROTOCOL,"attempt":id,
                "context":context,"binding":rtc_probe::binding(connection,context.as_bytes()).map_err(std::io::Error::other)?,
                "channel":datagram_channel_parameters(),"quicDialer":attempt.quic_dialer_for(connection.id(),connection).to_string(),
                "rtcOfferer":connection.id().to_string(),"rtcAnswerer":connection.remote_id().to_string(),
                "remainingMs":budget.remaining()?.as_millis() as u64});
            (connection.open_control_exchange().await?, request)
        }
        RtcRole::None => return Err(ControlFailure::InvalidControl.into_io()),
    };
    upgrade(
        connection, gate, transport, request, &exchange, true, attempt, false, None,
    )
    .await
    .map_err(|error| {
        match error
            .downcast_ref::<std::io::Error>()
            .and_then(ControlFailure::from_io)
        {
            Some(cause) => std::io::Error::other(cause),
            None => ControlFailure::DataPathUnavailable.into_io(),
        }
    })?
    .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())
}

/// Active M improvement adapter. SDP and candidate control run on the
/// restricted C; QUIC path preparation and the eventual retain stay on the
/// exact original M.

pub(crate) async fn bootstrap_control_active_handles(
    original: &ControlHandle,
    control: &ControlHandle,
    gate: &AdmissionGate,
    transport: &RtcTransport,
    attempt: crate::connection_coordinator::ProtectedAttempt,
) -> std::io::Result<crate::connection_coordinator::PreparedPath> {
    use crate::connection_coordinator::RtcRole;
    let proof = gate
        .proof_for(original)
        .ok_or_else(|| ControlFailure::IdentityOrAdmissionRejected.into_io())?;
    let caller_deadline = control
        .caller_deadline()
        .unwrap_or_else(|| n0_future::time::Instant::now() + crate::connection_budget::DEFAULT);
    let budget = RtcDeadline::from_caller(caller_deadline);
    let id = attempt.id_hex();
    let context = attempt_context(
        &id,
        proof.scope().network_id(),
        proof.scope().secret_generation(),
        &original.id().to_string(),
        &original.remote_id().to_string(),
    );
    let request = json!({"protocol":crate::rtc_association::UNIFIED_RTC_PROTOCOL,"attempt":id,
        "context":context,"binding":rtc_probe::binding(original,context.as_bytes()).map_err(std::io::Error::other)?,
        "channel":datagram_channel_parameters(),"quicDialer":attempt.quic_dialer_for(original.id(),original).to_string(),
        "rtcOfferer":original.id().to_string(),"rtcAnswerer":original.remote_id().to_string(),
        "remainingMs":budget.remaining()?.as_millis() as u64});
    let (exchange, request) = match attempt.rtc_role {
        RtcRole::Offerer => (control.open_control_exchange().await?, request),
        RtcRole::Answerer => {
            let exchange = control.accept_control_exchange().await?;
            let request = crate::rtc_wire::read_control(&exchange).await?;
            (exchange, request)
        }
        RtcRole::None => return Err(ControlFailure::InvalidControl.into_io()),
    };
    upgrade(
        original,
        gate,
        transport,
        request,
        &exchange,
        false,
        attempt,
        true,
        Some(caller_deadline),
    )
    .await
    .map_err(|error| {
        match error
            .downcast_ref::<std::io::Error>()
            .and_then(ControlFailure::from_io)
        {
            Some(cause) => std::io::Error::other(cause),
            None => std::io::Error::other(error),
        }
    })?
    .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())
}

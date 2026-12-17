//! Shared frp phase execution on the original endpoint's physical UDP sockets.

use crate::endpoint::{
    LocalSocketId, UdpDatagramSendError, UdpTraversalLease, UdpTraversalSender,
    nat_plan::PhasePlan, nat_selector::Role,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
/// Raw traversal success remains provisional until original QUIC business succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Winner {
    /// Actual receiving socket.
    pub local_socket_id: LocalSocketId,
    /// Actual local destination.
    pub local_addr: SocketAddr,
    /// Actual packet source.
    pub remote: SocketAddr,
    /// The match was a correlated response.
    pub response: bool,
    /// The match preceded the local first probe.
    pub before_probe: bool,
}
/// Per-round socket and packet accounting.
#[derive(Debug, Default, Clone)]
pub struct ExecutionTrace {
    /// Requests submitted to the socket.
    pub probes: usize,
    /// Responses submitted to the socket.
    pub responses: usize,
    /// Sends with degraded TTL metadata.
    pub ttl_degraded: usize,
    /// Actual request destinations.
    pub targets: Vec<SocketAddr>,
    /// Actual request source bindings.
    pub local_sockets: Vec<LocalSocketId>,
    /// Random iterations performed.
    pub random_iterations: usize,
    /// Random draws including duplicates.
    pub random_draws: usize,
    /// Random iterations with no distinct port.
    pub random_skipped: usize,
    /// Extra socket binds attempted.
    pub listener_attempted: usize,
    /// Extra sockets bound.
    pub listener_bound: usize,
    /// Extra socket binds that failed.
    pub listener_failed: usize,
    /// Datagram submissions entered.
    pub send_attempts: usize,
    /// Datagram submissions rejected by I/O.
    pub send_errors: usize,
    /// Datagram submissions cancelled before returning.
    pub send_aborted: usize,
    /// Unauthenticated or uncorrelated receipts.
    pub rejected_receipts: usize,
}

impl ExecutionTrace {
    fn record_send(
        &mut self,
        target: SocketAddr,
        local_socket_id: LocalSocketId,
        response: bool,
        degraded: bool,
    ) -> bool {
        let first = self.probes == 0 && self.responses == 0;
        self.ttl_degraded += usize::from(degraded);
        if response {
            self.responses += 1;
        } else {
            self.probes += 1;
            self.targets.push(target);
            self.local_sockets.push(local_socket_id);
        }
        first
    }
}

/// One legacy random-send call's port uniqueness and ten-draw limit.
/// The draw receives the exact exclusive-upper-bound legacy interval.
#[derive(Debug, Default)]
pub struct RandomPortSampler {
    used: HashSet<u16>,
    /// Number of draws performed.
    pub draws: usize,
    /// Iterations for which all draws failed.
    pub skipped: usize,
}
impl RandomPortSampler {
    /// Draw one unique port within the old phase limit.
    pub fn sample(&mut self, mut draw: impl FnMut(std::ops::Range<u16>) -> u16) -> Option<u16> {
        for _ in 0..10 {
            self.draws += 1;
            let port = draw(1024..65535);
            if (1024..65535).contains(&port) && self.used.insert(port) {
                return Some(port);
            }
        }
        self.skipped += 1;
        None
    }
}

/// Keys come from the original connection TLS exporter with this round context.
/// Sender identities prevent reflected local requests from claiming a winner.
#[derive(Clone)]
pub struct PacketAuth {
    /// Round-specific TLS exporter key.
    pub key: [u8; 32],
    /// Authenticated local member identity.
    pub local: [u8; 32],
    /// Authenticated remote member identity.
    pub remote: [u8; 32],
}
impl std::fmt::Debug for PacketAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PacketAuth(TLS exporter)")
    }
}
impl PacketAuth {
    fn tag(&self, body: &[u8], outgoing: bool) -> blake3::Hash {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        if outgoing {
            h.update(&self.local);
            h.update(&self.remote);
        } else {
            h.update(&self.remote);
            h.update(&self.local);
        }
        h.update(body);
        h.finalize()
    }
    fn request(&self) -> Vec<u8> {
        let mut body = vec![0];
        body.extend_from_slice(&rand::random::<[u8; 16]>());
        let tag = self.tag(&body, true);
        body.extend_from_slice(tag.as_bytes());
        body
    }
    fn authenticate(&self, payload: &[u8]) -> bool {
        payload.len() == 49
            && payload[0] <= 1
            && self.tag(&payload[..17], false)
                == blake3::Hash::from_bytes(payload[17..].try_into().expect("MAC length"))
    }
    fn response(&self, request: &[u8]) -> Vec<u8> {
        let mut body = request[..17].to_vec();
        body[0] = 1;
        let tag = self.tag(&body, true);
        body.extend_from_slice(tag.as_bytes());
        body
    }
}

/// Counts entered submissions that stop before kernel success/error, including
/// cancellation while awaiting authorization or socket readiness.
struct PendingSend<'a> {
    trace: &'a Mutex<ExecutionTrace>,
    completed: bool,
}
impl Drop for PendingSend<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.trace.lock().expect("NAT execution trace").send_aborted += 1;
        }
    }
}

/// One authenticated round's I/O, receipt correlations and complete cost ledger.
struct PhaseSession<'a> {
    auth: &'a PacketAuth,
    spend: &'a (dyn Fn() -> bool + Sync),
    trace: &'a Mutex<ExecutionTrace>,
    check: &'a (dyn Fn() -> io::Result<()> + Sync),
    allows_remote: Option<&'a (dyn Fn(SocketAddr) -> bool + Sync)>,
    outstanding: Mutex<HashMap<[u8; 16], LocalSocketId>>,
    started: std::time::Instant,
    event: &'a (dyn Fn(PhaseEvent<'_>, Duration) + Sync),
}
impl PhaseSession<'_> {
    async fn send(
        &self,
        sender: &UdpTraversalSender,
        target: SocketAddr,
        packet: &[u8],
        ttl: u8,
    ) -> io::Result<()> {
        (self.check)()?;
        if !(self.spend)() {
            return Err(io::Error::other("NAT probe budget exhausted"));
        }
        if packet[0] == 0 {
            let nonce = packet[1..17].try_into().expect("request nonce");
            // Register before actual socket submission: a very fast response
            // must still match the physical source binding of this request.
            self.outstanding
                .lock()
                .expect("NAT receipts")
                .insert(nonce, sender.local_socket_id());
        }
        self.trace
            .lock()
            .expect("NAT execution trace")
            .send_attempts += 1;
        let mut pending = PendingSend {
            trace: self.trace,
            completed: false,
        };
        let degraded = match sender.send_checked(target, packet, ttl, self.check).await {
            Ok(degraded) => {
                pending.completed = true;
                degraded
            }
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<UdpDatagramSendError>()) =>
            {
                pending.completed = true;
                self.trace.lock().expect("NAT execution trace").send_errors += 1;
                tracing::debug!(
                    %target, ttl, response = packet[0] == 1,
                    local_socket_id = sender.local_socket_id().get(), %error,
                    "NAT datagram send failed"
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let response = packet[0] == 1;
        let local_socket_id = sender.local_socket_id();
        let first = {
            let mut trace = self.trace.lock().expect("NAT execution trace");
            trace.record_send(target, local_socket_id, response, degraded)
        };
        if first {
            (self.event)(PhaseEvent::FirstSend { response }, self.started.elapsed());
        }
        tracing::debug!(
            %target, ttl, response, degraded,
            local_socket_id = local_socket_id.get(),
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            "NAT datagram sent"
        );
        Ok(())
    }
    fn reject(&self, reason: &str, id: LocalSocketId) {
        self.trace
            .lock()
            .expect("NAT execution trace")
            .rejected_receipts += 1;
        tracing::debug!(reason, local_socket_id = id.get(), "NAT receipt rejected");
    }
    fn accepts_response(&self, payload: &[u8], id: LocalSocketId) -> bool {
        let nonce: [u8; 16] = payload[1..17].try_into().expect("authenticated nonce");
        let mut outstanding = self.outstanding.lock().expect("NAT receipts");
        if outstanding.get(&nonce) != Some(&id) {
            return false;
        }
        outstanding.remove(&nonce);
        true
    }
}

/// Interval between single-socket explicit probe retries.
const SINGLE_SOCKET_PROBE_INTERVAL: Duration = Duration::from_millis(200);
/// Per-packet pacing across a multi-socket random listener pool (~125 pps,
/// ~2.05s per 257-socket wave so mappings open inside `send_delay_ms = 3000`
/// without triggering ISP/router UDP flood protection).
const MULTI_SOCKET_PROBE_PACING: Duration = Duration::from_millis(8);
/// Keepalive wave interval for a multi-socket random listener pool (prevents
/// 47k-packet 200ms floods while keeping CGNAT unreplied mappings alive).
const MULTI_SOCKET_WAVE_INTERVAL: Duration = Duration::from_secs(9);
/// Maximum distinct remote endpoints a `Role::Sender` will reflexively probe
/// in one round upon receiving authenticated peer requests.
const MAX_REFLEXIVE_REMOTES: usize = 32;

async fn probe_round(
    plan: &PhasePlan,
    senders: &[UdpTraversalSender],
    session: &PhaseSession<'_>,
    first: bool,
) -> io::Result<()> {
    let multi_socket = senders.len() > 1;
    let total_explicit = plan.explicit.len().saturating_mul(senders.len());
    let mut sent = 0usize;
    // Old ordering: explicit target first, then every physical listener.
    for target in &plan.explicit {
        for sender in senders {
            session
                .send(sender, *target, &session.auth.request(), plan.behavior.ttl)
                .await?;
            sent += 1;
            if multi_socket && sent < total_explicit {
                tokio::time::sleep(MULTI_SOCKET_PROBE_PACING).await;
            }
        }
    }
    if first {
        for sender in senders {
            for target in plan.range_targets() {
                session
                    .send(sender, target, &session.auth.request(), plan.behavior.ttl)
                    .await?;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }
    Ok(())
}

async fn random_probes(
    plan: &PhasePlan,
    sender: &UdpTraversalSender,
    session: &PhaseSession<'_>,
) -> io::Result<()> {
    let mut seen_ips = HashSet::new();
    let ips = plan
        .candidates
        .iter()
        .map(SocketAddr::ip)
        .filter(|ip| seen_ips.insert(*ip))
        .collect::<Vec<_>>();
    let mut sampler = RandomPortSampler::default();
    for _ in 0..plan.behavior.ports_random {
        (session.check)()?;
        let before_draws = sampler.draws;
        let before_skipped = sampler.skipped;
        let port = sampler.sample(rand::random_range);
        {
            let mut trace = session.trace.lock().expect("NAT execution trace");
            trace.random_iterations += 1;
            trace.random_draws += sampler.draws - before_draws;
            trace.random_skipped += sampler.skipped - before_skipped;
        }
        if let Some(port) = port {
            for ip in &ips {
                session
                    .send(
                        sender,
                        SocketAddr::new(*ip, port),
                        &session.auth.request(),
                        plan.behavior.ttl,
                    )
                    .await?;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
    }
    Ok(())
}

async fn receive(
    lease: &mut UdpTraversalLease,
    senders: &[UdpTraversalSender],
    plan: &PhasePlan,
    session: &PhaseSession<'_>,
) -> io::Result<Winner> {
    let mut locked_socket: Option<LocalSocketId> = None;
    let mut replies = FuturesUnordered::new();
    let mut reflexive_remotes: HashSet<SocketAddr> = HashSet::new();
    let mut reflexive_probes = FuturesUnordered::new();
    let mut first = true;
    loop {
        tokio::select! {
            packet = lease.recv() => {
                let packet = packet.ok_or_else(|| io::Error::other("NAT round receive stopped"))?;
                if !session.auth.authenticate(&packet.payload) { session.reject("authentication", packet.local_socket_id); continue; }
                let response = packet.payload[0] == 1;
                if !response && plan.behavior.role == Role::Sender {
                    // Sender keeps Receiver as the sole winner arbiter (avoiding split-winner
                    // races), but reflexively probes the authenticated peer endpoint at full
                    // TTL so reverse-direction pinhole collisions still converge in 1 RTT.
                    (session.check)()?;
                    let remote_allowed = session
                        .allows_remote
                        .is_none_or(|allows| allows(packet.remote));
                    if remote_allowed
                        && reflexive_remotes.len() < MAX_REFLEXIVE_REMOTES
                        && reflexive_remotes.insert(packet.remote)
                        && let Some(sender) = senders.iter().find(|s| s.local_socket_id() == packet.local_socket_id)
                    {
                        let sender = sender.with_source_ip(packet.local_addr.ip())?;
                        let remote = packet.remote;
                        tracing::debug!(
                            %remote,
                            local_socket_id = packet.local_socket_id.get(),
                            elapsed_ms = session.started.elapsed().as_millis() as u64,
                            "NAT sender dispatching reflexive targeted probe"
                        );
                        reflexive_probes.push(async move {
                            for i in 0..3 {
                                let req = session.auth.request();
                                session.send(&sender, remote, &req, 0).await?;
                                if i < 2 {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            }
                            Ok::<(), io::Error>(())
                        });
                    }
                    continue;
                }
                if !response && locked_socket.is_some() {
                    // Strict single-arbiter: once Receiver commits to its first matched
                    // socket, never emit responses from a second PoolSocket.
                    continue;
                }
                if response && !session.accepts_response(&packet.payload, packet.local_socket_id) { session.reject("nonce_socket", packet.local_socket_id); continue; }
                (session.check)()?;
                let winner = Winner { local_socket_id: packet.local_socket_id, local_addr: packet.local_addr, remote: packet.remote, response, before_probe: false };
                if std::mem::replace(&mut first, false) {
                    let at = Instant::now();
                    (session.event)(PhaseEvent::FirstMatch { winner: &winner, at }, at.duration_since(session.started));
                }
                tracing::debug!(
                    remote = %packet.remote, response, local_socket_id = packet.local_socket_id.get(),
                    elapsed_ms = session.started.elapsed().as_millis() as u64,
                    "NAT receipt matched"
                );
                if response { return Ok(winner); }
                let Some(sender) = senders.iter().find(|s| s.local_socket_id() == packet.local_socket_id) else { continue; };
                let sender = sender.with_source_ip(packet.local_addr.ip())?;
                locked_socket = Some(packet.local_socket_id);
                let payload = session.auth.response(&packet.payload);
                // Independent reply futures preserve first-completed listener
                // behavior and are dropped synchronously with the first winner.
                replies.push(async move {
                    for i in 0..3 {
                        session.send(&sender, packet.remote, &payload, 0).await?;
                        if i < 2 { tokio::time::sleep(Duration::from_millis(50)).await; }
                    }
                    Ok::<Winner, io::Error>(winner)
                });
            }
            result = replies.next(), if !replies.is_empty() => return result.expect("active receiver reply"),
            result = reflexive_probes.next(), if !reflexive_probes.is_empty() => {
                if let Some(Err(error)) = result {
                    // Best-effort reflexive probes must not abort waiting for in-flight
                    // responses (e.g. if the packet budget ran out mid-burst).
                    tracing::debug!(
                        error = %error,
                        elapsed_ms = session.started.elapsed().as_millis() as u64,
                        "NAT sender reflexive targeted probe stopped early"
                    );
                }
            }
        }
    }
}

/// Boundaries shared by both consumers of the phase runner.
pub struct PhaseRun<'a> {
    /// Per-send permission and absolute deadline check.
    pub check: &'a (dyn Fn() -> io::Result<()> + Sync),
    /// Optional resource/binding admission filter for dynamically discovered remotes (e.g.
    /// reflexive targeted probes on `Role::Sender`).
    pub allows_remote: Option<&'a (dyn Fn(SocketAddr) -> bool + Sync)>,
    /// Spend one datagram from the caller's reserved budget.
    pub spend: &'a (dyn Fn() -> bool + Sync),
    /// Both request and response submissions are recorded, even on failure.
    pub trace: &'a Mutex<ExecutionTrace>,
    /// The delayed receiver can hold its probes while an immediate sender probes.
    pub peer_sends_immediately: bool,
    /// Controlled fixture that disables the receiver's own probes.
    pub receiver_wait: bool,
    /// Optional first-send and first-match observation.
    pub event: &'a (dyn Fn(PhaseEvent<'_>, Duration) + Sync),
}

/// First packet milestones within one phase.
#[derive(Debug, Clone, Copy)]
pub enum PhaseEvent<'a> {
    /// First datagram actually submitted to the socket.
    FirstSend {
        /// Whether the sent datagram was a reply.
        response: bool,
    },
    /// First authenticated and correlated receipt.
    FirstMatch {
        /// The actual receiving binding and source of the matched packet.
        winner: &'a Winner,
        /// Local monotonic receive time.
        at: Instant,
    },
}

/// No work is detached from the lease, including range and random probes.
pub async fn run(
    plan: &PhasePlan,
    lease: &mut UdpTraversalLease,
    auth: &PacketAuth,
    run: PhaseRun<'_>,
) -> io::Result<Winner> {
    let session = PhaseSession {
        auth,
        spend: run.spend,
        trace: run.trace,
        check: run.check,
        allows_remote: run.allows_remote,
        outstanding: Mutex::new(HashMap::new()),
        started: std::time::Instant::now(),
        event: run.event,
    };
    let senders = lease
        .local_sockets()
        .iter()
        .map(|binding| lease.sender_for(binding.id))
        .collect::<io::Result<Vec<_>>>()?;
    let mut recv = Box::pin(receive(lease, &senders, plan, &session));
    // Explicit experiment on an isolated endpoint. The driver also checks all
    // UDP traffic in the capture, including the endpoint's native probes.
    if plan.behavior.role == Role::Receiver && run.receiver_wait {
        tracing::debug!(receiver_wait = true, "NAT receiver wait experiment");
        let winner = recv.await?;
        (session.check)()?;
        return Ok(winner);
    }
    // A filtering NAT still receives the scheduled probes after this wait.
    let send_delay_ms = if plan.behavior.role == Role::Receiver && run.peer_sends_immediately {
        plan.behavior.send_delay_ms.max(500)
    } else {
        plan.behavior.send_delay_ms
    };
    if send_delay_ms > 0 {
        tokio::select! {
            biased;
            result = &mut recv => {
                let mut winner = result?;
                (session.check)()?;
                winner.before_probe = true;
                return Ok(winner);
            }
            _ = tokio::time::sleep(Duration::from_millis(send_delay_ms.into())) => {}
        }
    }
    let mut first = Box::pin(probe_round(plan, &senders, &session, true));
    let winner = tokio::select! {
        biased;
        result = &mut recv => Some(result?),
        result = &mut first => {
            result?;
            None
        }
    };
    drop(first);
    if let Some(winner) = winner {
        (session.check)()?;
        return Ok(winner);
    }
    let mut random = FuturesUnordered::new();
    if plan.behavior.ports_random > 0 {
        for sender in &senders {
            random.push(random_probes(plan, sender, &session));
        }
    }
    let probe_interval = if senders.len() > 1 {
        MULTI_SOCKET_WAVE_INTERVAL
    } else {
        SINGLE_SOCKET_PROBE_INTERVAL
    };
    let probe = async {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + probe_interval,
            probe_interval,
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            probe_round(plan, &senders, &session, false).await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), io::Error>(())
    };
    tokio::pin!(probe);
    loop {
        tokio::select! {
            biased;
            result = &mut recv => {
                let winner = result?;
                (session.check)()?;
                return Ok(winner);
            }
            result = &mut probe => { result?; unreachable!() }
            result = random.next(), if !random.is_empty() => { result.expect("active random probe")?; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_send_is_reported_once_and_only_requests_record_destinations() {
        let mut trace = ExecutionTrace::default();
        let target = "127.0.0.1:1234".parse().unwrap();
        let socket = LocalSocketId::PRIMARY;
        assert!(trace.record_send(target, socket, true, false));
        assert!(!trace.record_send(target, socket, false, true));
        assert_eq!(
            (trace.probes, trace.responses, trace.ttl_degraded),
            (1, 1, 1)
        );
        assert_eq!(trace.targets, [target]);
        assert_eq!(trace.local_sockets, [socket]);
    }

    async fn loopback_traversal_lease(
        round: [u8; 16],
    ) -> (
        crate::endpoint::RestrictedEndpoint,
        crate::endpoint::RestrictedEndpoint,
        crate::endpoint::ControlConnection,
        crate::endpoint::ControlConnection,
        UdpTraversalLease,
    ) {
        use crate::endpoint::{ControlConnection, EndpointAdmission};
        use std::net::{Ipv4Addr, SocketAddrV4};

        const ALPN: &[u8] = b"miocube/nat-execution-test/1";

        #[derive(Debug)]
        struct NoopAdmission;

        impl EndpointAdmission for NoopAdmission {
            async fn admit(
                &self,
                _connection: &ControlConnection,
            ) -> io::Result<crate::endpoint::AdmissionOutcome> {
                Ok(crate::endpoint::AdmissionOutcome::ControlOnly)
            }

            fn is_current(&self, _connection: &ControlConnection) -> bool {
                true
            }
        }

        let server = crate::Endpoint::builder(crate::endpoint::presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback server")
            .alpns(vec![ALPN.to_vec()])
            .restricted(NoopAdmission)
            .admission_timeout(Duration::from_secs(10))
            .bind()
            .await
            .expect("server bind");
        let client = crate::Endpoint::builder(crate::endpoint::presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback client")
            .restricted(NoopAdmission)
            .admission_timeout(Duration::from_secs(10))
            .bind()
            .await
            .expect("client bind");
        let addr = server.addr();
        let (control, server_conn) = tokio::join!(
            client.connect_control(addr, ALPN),
            async {
                let incoming = server.accept().await.expect("incoming");
                incoming.accept_control().expect("accept_control").await
            }
        );
        let control = control.expect("client connect_control");
        let server_conn = server_conn.expect("server accept_control");
        let lease = control
            .register_udp_traversal(round)
            .await
            .expect("register traversal lease");
        (client, server, control, server_conn, lease)
    }

    async fn respond_once(
        responder: tokio::net::UdpSocket,
        round: [u8; 16],
        peer_auth: PacketAuth,
    ) {
        const MAGIC: &[u8] = b"\0MIOCUBE63";
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&round);
        let mut buf = [0u8; crate::endpoint::UdpTraversalPacket::MAX_LEN];
        while let Ok((len, src)) = responder.recv_from(&mut buf).await {
            let Some(payload) = buf[..len].strip_prefix(header.as_slice()) else {
                continue;
            };
            if peer_auth.authenticate(payload) && payload[0] == 0 {
                let mut reply = header;
                reply.extend_from_slice(&peer_auth.response(payload));
                let _ = responder.send_to(&reply, src).await;
                break;
            }
        }
    }

    #[tokio::test]
    async fn winner_cancels_remaining_first_round_probes_and_survives_low_budget() {
        use crate::endpoint::nat_selector::Behavior;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let round = [0x21u8; 16];
        let (client, server, _control, _server_conn, mut lease) =
            loopback_traversal_lease(round).await;
        let responder = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind responder udp");
        let responder_addr = responder.local_addr().expect("responder local_addr");

        let local_auth = PacketAuth {
            key: [0x5Au8; 32],
            local: [0x11u8; 32],
            remote: [0x22u8; 32],
        };
        let peer_auth = PacketAuth {
            key: local_auth.key,
            local: local_auth.remote,
            remote: local_auth.local,
        };
        let responder_task = tokio::spawn(respond_once(responder, round, peer_auth));

        let plan = PhasePlan {
            behavior: Behavior {
                role: Role::Sender,
                ttl: 0,
                send_delay_ms: 0,
                ports_range: 300,
                ports_random: 0,
                listen_random: 0,
            },
            explicit: vec![responder_addr],
            candidates: vec![responder_addr],
            // 600 range targets take >1.2s at 2ms pacing and exceed the 200-packet budget
            // if the first round is not cancelled immediately on winner arrival.
            range: Some((20000, 20599)),
            total_budget_ms: 5000,
            read_budget_ms: 5000,
        };
        let remaining_budget = AtomicUsize::new(200);
        let trace = Mutex::new(ExecutionTrace::default());
        let started = Instant::now();
        let winner = run(
            &plan,
            &mut lease,
            &local_auth,
            PhaseRun {
                check: &|| Ok(()),
                allows_remote: None,
                spend: &|| {
                    remaining_budget
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                        .is_ok()
                },
                trace: &trace,
                peer_sends_immediately: false,
                receiver_wait: false,
                event: &|_, _| {},
            },
        )
        .await
        .expect("winner must not be overwritten by remaining first-round probes");
        let elapsed = started.elapsed();

        assert_eq!(winner.remote, responder_addr);
        assert!(winner.response);
        assert!(
            elapsed < Duration::from_millis(800),
            "remaining first-round probes should cancel promptly: {elapsed:?}"
        );
        let probes = trace.lock().unwrap().probes;
        assert!(
            probes < 200,
            "first round should stop well before budget/range exhaustion: probes={probes}"
        );

        let _ = responder_task.await;
        drop(lease);
        drop(_control);
        drop(_server_conn);
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn winner_rechecks_permission_before_commit() {
        use crate::endpoint::nat_selector::Behavior;
        use std::sync::atomic::{AtomicBool, Ordering};

        let round = [0x22u8; 16];
        let (client, server, _control, _server_conn, mut lease) =
            loopback_traversal_lease(round).await;
        let responder = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind responder udp");
        let responder_addr = responder.local_addr().expect("responder local_addr");

        let local_auth = PacketAuth {
            key: [0x6Bu8; 32],
            local: [0x33u8; 32],
            remote: [0x44u8; 32],
        };
        let peer_auth = PacketAuth {
            key: local_auth.key,
            local: local_auth.remote,
            remote: local_auth.local,
        };
        let responder_task = tokio::spawn(respond_once(responder, round, peer_auth));

        let plan = PhasePlan {
            behavior: Behavior {
                role: Role::Sender,
                ttl: 0,
                send_delay_ms: 0,
                ports_range: 10,
                ports_random: 0,
                listen_random: 0,
            },
            explicit: vec![responder_addr],
            candidates: vec![responder_addr],
            range: Some((21000, 21010)),
            total_budget_ms: 5000,
            read_budget_ms: 5000,
        };
        let allowed = AtomicBool::new(true);
        let trace = Mutex::new(ExecutionTrace::default());
        let err = run(
            &plan,
            &mut lease,
            &local_auth,
            PhaseRun {
                check: &|| {
                    if allowed.load(Ordering::Acquire) {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "permission revoked before winner return",
                        ))
                    }
                },
                allows_remote: None,
                spend: &|| true,
                trace: &trace,
                peer_sends_immediately: false,
                receiver_wait: false,
                event: &|event, _| {
                    if matches!(event, PhaseEvent::FirstMatch { .. }) {
                        allowed.store(false, Ordering::Release);
                    }
                },
            },
        )
        .await
        .expect_err("revoked permission must block returning winner");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = responder_task.await;
        drop(lease);
        drop(_control);
        drop(_server_conn);
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn sender_reflexive_probe_completes_handshake_via_single_arbiter() {
        use crate::endpoint::nat_selector::Behavior;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const MAGIC: &[u8] = b"\0MIOCUBE63";
        let round = [0x33u8; 16];
        let (client, server, _control, _server_conn, mut lease) =
            loopback_traversal_lease(round).await;
        let sender_local = lease.local_sockets()[0].local_addr;

        let peer_sock = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind simulated receiver udp");
        let peer_addr = peer_sock.local_addr().expect("peer local_addr");

        let local_auth = PacketAuth {
            key: [0x7Cu8; 32],
            local: [0x44u8; 32],
            remote: [0x55u8; 32],
        };
        let peer_auth = PacketAuth {
            key: local_auth.key,
            local: local_auth.remote,
            remote: local_auth.local,
        };

        // Simulated Receiver proactively sends an authenticated request to Sender
        // (mirroring a reverse-direction pinhole hit), then answers Sender's
        // reflexive targeted request with a standard correlated response.
        let peer_task = tokio::spawn(async move {
            let mut header = MAGIC.to_vec();
            header.extend_from_slice(&round);
            let mut init_req = header.clone();
            init_req.extend_from_slice(&peer_auth.request());
            tokio::time::sleep(Duration::from_millis(40)).await;
            peer_sock
                .send_to(&init_req, sender_local)
                .await
                .expect("send reverse peer request");

            let mut buf = [0u8; crate::endpoint::UdpTraversalPacket::MAX_LEN];
            while let Ok((len, src)) = peer_sock.recv_from(&mut buf).await {
                let Some(payload) = buf[..len].strip_prefix(header.as_slice()) else {
                    continue;
                };
                if peer_auth.authenticate(payload) && payload[0] == 0 {
                    let mut reply = header;
                    reply.extend_from_slice(&peer_auth.response(payload));
                    let _ = peer_sock.send_to(&reply, src).await;
                    break;
                }
            }
        });

        // Sender has NO explicit target pointing at peer_addr and a 3s send_delay_ms:
        // only reflexive targeted probing can discover peer_addr and converge.
        let plan = PhasePlan {
            behavior: Behavior {
                role: Role::Sender,
                ttl: 0,
                send_delay_ms: 3000,
                ports_range: 0,
                ports_random: 0,
                listen_random: 0,
            },
            explicit: Vec::new(),
            candidates: Vec::new(),
            range: None,
            total_budget_ms: 5000,
            read_budget_ms: 5000,
        };
        let budget = AtomicUsize::new(32);
        let trace = Mutex::new(ExecutionTrace::default());
        let started = Instant::now();
        let winner = run(
            &plan,
            &mut lease,
            &local_auth,
            PhaseRun {
                check: &|| Ok(()),
                allows_remote: None,
                spend: &|| {
                    budget
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                        .is_ok()
                },
                trace: &trace,
                peer_sends_immediately: true,
                receiver_wait: false,
                event: &|_, _| {},
            },
        )
        .await
        .expect("reflexive targeted probe should converge before send_delay expires");

        assert_eq!(winner.remote, peer_addr);
        assert!(winner.response, "Sender must still win only via Receiver response");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reflexive probe should converge well before 3s send_delay: {:?}",
            started.elapsed()
        );

        let _ = peer_task.await;
        drop(lease);
        drop(_control);
        drop(_server_conn);
        client.close().await;
        server.close().await;
    }
}

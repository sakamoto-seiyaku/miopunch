//! Existing native traversal algorithms behind an owned candidate boundary.
//! The common coordinator owns capability exchange, fresh proof and readiness;
//! this adapter never grants membership or starts another handshake/scheduler.
use std::{
    collections::BTreeSet,
    io,
    sync::{Arc, Mutex},
};

use iroh::{
    TransportAddr,
    endpoint::{ControlExchange, ControlHandle, ControlMessageFormat},
};

use crate::{
    admission_gate::{AdmissionGate, PathQualification},
    connection_coordinator::{ControlFailure, PreparedPath, ProtectedAttempt},
    control_session::ControlSession,
    nat_connection::{ControlUdpTraversal, PreparedUdpPath},
    session_maintenance::{LocalNatBudgetError, MaintenanceDeferral},
    tcp_punch::{DualStackTcpExchanges, PreparedTcpPath, TcpPunch, open_tagged_exchange},
};

const RACE_SYNC_TAG: u8 = 3;
const RACE_WIN_TCP: u8 = 1;
const RACE_WIN_UDP: u8 = 2;
const RACE_NONE: u8 = 3;
const RACE_ACK: u8 = 4;
const RACE_DRAIN_MARKER: u8 = 0xFF;
const MAX_RACE_DRAIN_STREAMS: u64 = 128;

fn is_fatal_prepare_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData
        || matches!(
            ControlFailure::from_io(error),
            Some(
                ControlFailure::InvalidControl
                    | ControlFailure::ProtocolUnsupported
                    | ControlFailure::IdentityOrAdmissionRejected
            )
        )
}

fn combine_prepare_errors(tcp_err: Option<io::Error>, udp_err: Option<io::Error>) -> io::Error {
    if let Some(err) = &tcp_err
        && is_fatal_prepare_error(err)
    {
        return tcp_err.unwrap();
    }
    if let Some(err) = &udp_err
        && is_fatal_prepare_error(err)
    {
        return udp_err.unwrap();
    }
    if let Some(err) = &udp_err
        && (MaintenanceDeferral::from_error(err).is_some()
            || LocalNatBudgetError::is_local_limit(err))
    {
        return udp_err.unwrap();
    }
    if let Some(err) = &tcp_err
        && (MaintenanceDeferral::from_error(err).is_some()
            || LocalNatBudgetError::is_local_limit(err))
    {
        return tcp_err.unwrap();
    }
    udp_err.or(tcp_err).unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::NotConnected, "no prepared native data path")
    })
}

trait RaceSync: Sync {
    fn recv_choice(&self) -> impl std::future::Future<Output = io::Result<u8>> + Send;
    fn send_choice(&self, code: u8) -> impl std::future::Future<Output = io::Result<()>> + Send;
}

impl RaceSync for ControlExchange {
    async fn recv_choice(&self) -> io::Result<u8> {
        let bytes = self
            .recv_message(ControlMessageFormat::Fixed { length: 1 })
            .await?;
        Ok(bytes[0])
    }

    async fn send_choice(&self, code: u8) -> io::Result<()> {
        self.send_message(ControlMessageFormat::Fixed { length: 1 }, &[code])
            .await
    }
}

async fn race_concurrent_preparations<T, F1, F2, S>(
    tcp_fut: F1,
    udp_fut: F2,
    sync: &S,
    is_scope_invalid: impl Fn() -> bool,
) -> io::Result<T>
where
    F1: std::future::Future<Output = io::Result<T>> + Send,
    F2: std::future::Future<Output = io::Result<T>> + Send,
    S: RaceSync,
{
    let mut tcp_slot = Some(Box::pin(tcp_fut));
    let mut udp_slot = Some(Box::pin(udp_fut));
    let mut tcp_err: Option<io::Error> = None;
    let mut udp_err: Option<io::Error> = None;
    let mut peer_choice: Option<u8> = None;
    let mut local_winner: Option<(u8, T)> = None;

    let peer_recv = sync.recv_choice();
    tokio::pin!(peer_recv);

    loop {
        if tcp_slot.is_none() && udp_slot.is_none() {
            break;
        }
        tokio::select! {
            res = async { tcp_slot.as_mut().unwrap().await }, if tcp_slot.is_some() => {
                tcp_slot = None;
                match res {
                    Ok(candidate) => {
                        if peer_choice == Some(RACE_WIN_TCP) {
                            udp_slot = None;
                        }
                        local_winner = Some((RACE_WIN_TCP, candidate));
                        break;
                    }
                    Err(err) => {
                        if is_fatal_prepare_error(&err) || is_scope_invalid() {
                            drop(udp_slot);
                            // Notify peer before returning so it does not stall
                            // waiting for our race choice on `sync`.
                            let _ = sync.send_choice(RACE_NONE).await;
                            return Err(err);
                        }
                        tcp_err = Some(err);
                        if peer_choice == Some(RACE_WIN_TCP) {
                            udp_slot = None;
                            break;
                        }
                    }
                }
            }
            res = async { udp_slot.as_mut().unwrap().await }, if udp_slot.is_some() => {
                udp_slot = None;
                match res {
                    Ok(candidate) => {
                        // UDP wins any simultaneous cross-mechanism tie, so TCP can be
                        // cancelled immediately.
                        tcp_slot = None;
                        local_winner = Some((RACE_WIN_UDP, candidate));
                        break;
                    }
                    Err(err) => {
                        if is_fatal_prepare_error(&err) || is_scope_invalid() {
                            drop(tcp_slot);
                            // Notify peer before returning so it does not stall
                            // waiting for our race choice on `sync`.
                            let _ = sync.send_choice(RACE_NONE).await;
                            return Err(err);
                        }
                        udp_err = Some(err);
                        if peer_choice == Some(RACE_WIN_UDP) {
                            tcp_slot = None;
                            break;
                        }
                    }
                }
            }
            peer = &mut peer_recv, if peer_choice.is_none() => {
                let code = peer?;
                if !matches!(code, RACE_WIN_TCP | RACE_WIN_UDP | RACE_NONE) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid parallel path race choice",
                    ));
                }
                peer_choice = Some(code);
                match code {
                    RACE_WIN_TCP => {
                        udp_slot = None;
                        if tcp_slot.is_none() {
                            break;
                        }
                    }
                    RACE_WIN_UDP => {
                        tcp_slot = None;
                        if udp_slot.is_none() {
                            break;
                        }
                    }
                    RACE_NONE => {
                        tcp_slot = None;
                        udp_slot = None;
                        break;
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    let local_code = local_winner.as_ref().map_or(RACE_NONE, |(code, _)| *code);
    sync.send_choice(local_code).await?;
    let peer_code = match peer_choice {
        Some(code) => code,
        None => {
            let code = peer_recv.await?;
            if !matches!(code, RACE_WIN_TCP | RACE_WIN_UDP | RACE_NONE) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid parallel path race choice",
                ));
            }
            code
        }
    };

    // Bilateral tie-break on simultaneous cross-mechanism win:
    // Both peers MUST converge on the exact same mechanism (UDP) or both abort
    // cleanly; neither side may keep a different mechanism than its peer.
    match (local_code, peer_code) {
        (RACE_WIN_TCP, RACE_WIN_UDP) => {
            drop(tcp_slot);
            if let Some(udp_fut) = udp_slot.take() {
                match udp_fut.await {
                    Ok(udp_candidate) => {
                        local_winner = Some((RACE_WIN_UDP, udp_candidate));
                        sync.send_choice(RACE_WIN_UDP).await?;
                    }
                    Err(err) => {
                        udp_err = Some(err);
                        drop(local_winner);
                        let _ = sync.send_choice(RACE_NONE).await;
                        return Err(combine_prepare_errors(tcp_err, udp_err));
                    }
                }
            } else {
                // Local UDP already failed earlier; drop TCP winner and abort
                // bilaterally so the peer does not proceed with UDP alone.
                drop(local_winner);
                let _ = sync.send_choice(RACE_NONE).await;
                return Err(combine_prepare_errors(tcp_err, udp_err));
            }
        }
        (RACE_WIN_UDP, RACE_WIN_TCP) => {
            drop(tcp_slot);
            drop(udp_slot);
            match sync.recv_choice().await? {
                RACE_WIN_UDP => {}
                RACE_NONE => {
                    drop(local_winner);
                    return Err(combine_prepare_errors(tcp_err, udp_err));
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid parallel path race tie-break confirmation",
                    ));
                }
            }
        }
        _ => {
            drop(tcp_slot);
            drop(udp_slot);
        }
    }

    if peer_code == RACE_NONE {
        drop(local_winner);
        return Err(combine_prepare_errors(tcp_err, udp_err));
    }
    match local_winner {
        Some((_, candidate)) => Ok(candidate),
        None => Err(combine_prepare_errors(tcp_err, udp_err)),
    }
}

trait DrainExchange: Send {
    fn stream_id(&self) -> u64;
    fn send_fixed(&self, bytes: &[u8]) -> impl std::future::Future<Output = io::Result<()>> + Send;
    fn recv_fixed(
        &self,
        len: usize,
    ) -> impl std::future::Future<Output = io::Result<Vec<u8>>> + Send;
    fn finish_write(&self) -> impl std::future::Future<Output = io::Result<()>> + Send;
}

trait DrainStreams: Sync {
    type Exchange: DrainExchange;

    fn open_stream(&self) -> impl std::future::Future<Output = io::Result<Self::Exchange>> + Send;
    fn accept_stream(&self)
    -> impl std::future::Future<Output = io::Result<Self::Exchange>> + Send;
}

impl DrainExchange for ControlExchange {
    fn stream_id(&self) -> u64 {
        u64::from(self.id())
    }

    async fn send_fixed(&self, bytes: &[u8]) -> io::Result<()> {
        self.send_message(
            ControlMessageFormat::Fixed {
                length: bytes.len(),
            },
            bytes,
        )
        .await
    }

    async fn recv_fixed(&self, len: usize) -> io::Result<Vec<u8>> {
        self.recv_message(ControlMessageFormat::Fixed { length: len })
            .await
    }

    async fn finish_write(&self) -> io::Result<()> {
        self.finish_send().await
    }
}

impl DrainStreams for ControlHandle {
    type Exchange = ControlExchange;

    async fn open_stream(&self) -> io::Result<Self::Exchange> {
        self.open_control_exchange().await
    }

    async fn accept_stream(&self) -> io::Result<Self::Exchange> {
        self.accept_control_exchange().await
    }
}

/// Drain any cancelled initiator-opened UDP exchanges before returning to the
/// next coordinator phase on `exchange_control`.
///
/// Protocol fence:
/// - Initiator opens a sentinel bidi stream after `race_sync` (`base_id`),
///   writes `RACE_DRAIN_MARKER` and finishes the send half (`FIN`), sends
///   `sentinel_id` on `race_sync`, finishes its send half, and waits for `RACE_ACK`.
/// - Responder validates `sentinel_id > base_id`, matching client-bidi parity
///   `(sentinel_id & 3) == (base_id & 3)`, and bounded gap
///   `(sentinel_id - base_id) / 4 <= MAX_RACE_DRAIN_STREAMS`.
/// - When `accepted_before_drain` is `Some(already)` (for non-monotonic accept
///   queues), responder drains until BOTH `sentinel_id` is verified AND every
///   unaccepted stream `< sentinel_id` (`expected_total - already`) has been
///   seen, even if streams arrive out of order relative to `sentinel_id`.
/// - When `accepted_before_drain` is `None` (real `noq-proto` `ControlHandle`,
///   where `StreamsState::ensure_remote` materializes all streams `<= sentinel`
///   and `Streams::accept` pops `next_reported_remote` in strict RFC 9000 §2.1
///   stream-ID order), every stream `< sentinel_id` is guaranteed to precede
///   `sentinel_id` while still validating unique IDs, bounds, and parity.
async fn drain_cancelled_udp_exchanges_with<C: DrainStreams, S: DrainExchange + Sync>(
    initiator: bool,
    exchange_control: &C,
    race_sync: &S,
    accepted_before_drain: Option<u64>,
) -> io::Result<()> {
    if initiator {
        let sentinel = exchange_control.open_stream().await?;
        sentinel.send_fixed(&[RACE_DRAIN_MARKER]).await?;
        sentinel.finish_write().await?;
        let sentinel_id = sentinel.stream_id().to_be_bytes();
        race_sync.send_fixed(&sentinel_id).await?;
        race_sync.finish_write().await?;
        let ack = race_sync.recv_fixed(1).await?;
        if ack != [RACE_ACK] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid parallel path drain acknowledgement",
            ));
        }
    } else {
        let base_id = race_sync.stream_id();
        let bytes = race_sync.recv_fixed(8).await?;
        let sentinel_id = u64::from_be_bytes(bytes.try_into().unwrap());
        if sentinel_id <= base_id || (sentinel_id & 3) != (base_id & 3) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid parallel path drain sentinel id",
            ));
        }
        let expected_total = (sentinel_id - base_id) / 4;
        if expected_total == 0 || expected_total > MAX_RACE_DRAIN_STREAMS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "parallel path drain sentinel exceeded stream bound",
            ));
        }
        let required_count = match accepted_before_drain {
            Some(already) => {
                let remaining = expected_total.checked_sub(already).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "parallel path drain sentinel preceded already-accepted streams",
                    )
                })?;
                if remaining == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "parallel path drain sentinel already consumed",
                    ));
                }
                Some(remaining as usize)
            }
            None => None,
        };

        let mut seen = BTreeSet::new();
        let mut saw_sentinel = false;
        loop {
            let exchange = exchange_control.accept_stream().await?;
            let id = exchange.stream_id();
            if id <= base_id || (id & 3) != (base_id & 3) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected control stream id during parallel path drain",
                ));
            }
            if id > sentinel_id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control stream order exceeded drain sentinel",
                ));
            }
            if !seen.insert(id) || seen.len() as u64 > expected_total {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate or excessive control stream during parallel path drain",
                ));
            }
            if id == sentinel_id {
                let marker = exchange.recv_fixed(1).await?;
                if marker != [RACE_DRAIN_MARKER] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid parallel path drain sentinel",
                    ));
                }
                saw_sentinel = true;
            }
            drop(exchange);
            match required_count {
                Some(required) => {
                    if saw_sentinel && seen.len() == required {
                        break;
                    }
                }
                None => {
                    if saw_sentinel {
                        break;
                    }
                }
            }
        }
        race_sync.send_fixed(&[RACE_ACK]).await?;
        race_sync.finish_write().await?;
    }
    Ok(())
}

pub(crate) async fn drain_cancelled_udp_exchanges(
    initiator: bool,
    exchange_control: &ControlHandle,
    race_sync: &ControlExchange,
) -> io::Result<()> {
    drain_cancelled_udp_exchanges_with(initiator, exchange_control, race_sync, None).await
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NativeMechanism {
    Udp,
    Tcp,
}

#[derive(Clone)]
pub(crate) struct NativePathAdapter {
    udp: ControlUdpTraversal,
    tcp: Option<TcpPunch>,
}
impl std::fmt::Debug for NativePathAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativePathAdapter")
            .field("udp_available", &self.udp_available())
            .field("tcp_available", &self.tcp_available())
            .finish_non_exhaustive()
    }
}
impl NativePathAdapter {
    pub(crate) fn new(udp: ControlUdpTraversal, tcp: Option<TcpPunch>) -> Self {
        Self { udp, tcp }
    }

    pub(crate) fn udp_available(&self) -> bool {
        self.udp.config().udp_enabled()
    }

    pub(crate) fn udp_round_wait_until(
        &self,
        now: n0_future::time::Instant,
    ) -> Option<n0_future::time::Instant> {
        self.udp.round_wait_until(now)
    }
    pub(crate) fn tcp_available(&self) -> bool {
        self.tcp
            .as_ref()
            .is_some_and(|tcp| !tcp.resources.tcp_direct_disabled)
    }

    pub(crate) fn tcp_improvement_available(&self) -> bool {
        self.tcp.as_ref().is_some_and(|tcp| {
            !tcp.resources.tcp_direct_disabled
                && !tcp.observers.is_empty()
                && tcp.transport.supports_punching()
        })
    }

    pub(crate) fn tcp_path_qualified(
        &self,
        address: &iroh_base::CustomAddr,
        stable: usize,
    ) -> bool {
        self.tcp
            .as_ref()
            .is_some_and(|tcp| tcp.transport.data_path_qualified(address, stable))
    }

    async fn prepare(
        &self,
        kind: NativeMechanism,
        original: &ControlHandle,
        gate: &AdmissionGate,
        active_control: Option<&ControlHandle>,
        attempt: ProtectedAttempt,
        tcp_exchanges: Option<&DualStackTcpExchanges>,
    ) -> io::Result<NativeCandidate> {
        let log = attempt.log;
        let existing_paths: Vec<_> = original
            .paths()
            .iter()
            .map(|path| path.id().to_string())
            .collect();
        let qualification = gate.path_qualification(original).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "native member qualification missing",
            )
        })?;
        let prepared = match kind {
            NativeMechanism::Udp if self.udp_available() => {
                let control = if let Some(control) = active_control {
                    ControlSession::from_active_control(original.clone(), control.clone())
                } else {
                    ControlSession::from_control(original.clone())
                };
                PreparedNative::Udp(
                    self.udp
                        .prepare_upgrade(&control.with_diagnostic(log), gate, attempt.deadline)
                        .await?,
                )
            }
            NativeMechanism::Tcp if self.tcp_available() => {
                let tcp = self.tcp.as_ref().unwrap();
                // Installed direct TCP and enhanced simultaneous-open support
                // are independent. Preparation must still exchange the same
                // protected unavailable status when local enhancement is
                // absent, so both peers remain frame-aligned.
                PreparedNative::Tcp(
                    log.phase("candidate", serde_json::json!({"mechanism":"tcp"}))
                        .run(async {
                            match (active_control, tcp_exchanges) {
                                (Some(control), Some(exchanges)) => {
                                    tcp.prepare_active_with_exchanges(
                                        original, control, gate, log, exchanges,
                                    )
                                    .await
                                }
                                (Some(control), None) => {
                                    tcp.prepare_active(original, control, gate, log).await
                                }
                                (None, Some(exchanges)) => {
                                    tcp.prepare_control_with_exchanges(
                                        original, gate, log, exchanges,
                                    )
                                    .await
                                }
                                (None, None) => tcp.prepare_control(original, gate, log).await,
                            }
                        })
                        .await?,
                )
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "native mechanism disabled",
                ));
            }
        };
        let (route, local_socket) = match &prepared {
            PreparedNative::Udp(PreparedUdpPath::Direct(path)) => {
                (TransportAddr::Ip(path.remote), None)
            }
            PreparedNative::Udp(PreparedUdpPath::Punching(attempt)) => {
                let remote = attempt
                    .remote_target()
                    .ok_or_else(|| io::Error::other("native UDP winner missing route"))?;
                let local = attempt
                    .local_winner()
                    .ok_or_else(|| io::Error::other("native UDP winner missing socket"))?;
                (TransportAddr::Ip(remote), Some(local.id))
            }
            PreparedNative::Tcp(path) => (TransportAddr::Custom(path.route().clone()), None),
        };
        let mut candidate = NativeCandidate {
            adapter: self.clone(),
            kind,
            prepared,
            route,
            local_socket,
            qualification,
            original: original.weak_handle(),
            stable_id: original.stable_id(),
            owns_path: false,
        };
        candidate.check(original, gate)?;
        candidate.owns_path = !matches!(
            candidate.prepared,
            PreparedNative::Udp(PreparedUdpPath::Direct(_))
        ) && !matches!(&candidate.prepared, PreparedNative::Tcp(tcp) if tcp.active.is_some())
            && !existing_paths.contains(&candidate.path_id(original)?);
        Ok(candidate)
    }

    /// Prepare permitted native paths in parallel when both TCP and UDP are
    /// allowed, returning as soon as either mechanism yields a qualified path
    /// and cancelling/converging the losing branch within the outer deadline.
    pub(crate) async fn prepare_control_paths(
        &self,
        original: &ControlHandle,
        gate: &AdmissionGate,
        tcp: bool,
        udp: bool,
        attempt: ProtectedAttempt,
    ) -> io::Result<PreparedPath> {
        self.prepare_paths(original, gate, tcp, udp, None, attempt)
            .await
    }

    pub(crate) async fn prepare_active_paths(
        &self,
        original: &ControlHandle,
        control: &ControlHandle,
        gate: &AdmissionGate,
        tcp: bool,
        udp: bool,
        attempt: ProtectedAttempt,
    ) -> io::Result<PreparedPath> {
        let result = self
            .prepare_paths(original, gate, tcp, udp, Some(control), attempt)
            .await;
        if tcp && self.tcp_improvement_available() {
            // TCP is still a permitted opportunity on this M. A transient
            // TCP failure and exhausted UDP offers cannot make the whole
            // session wait for the enhanced UDP ledger.
            gate.with_direct_candidates(original, |progress| {
                progress.active_enhanced_only = Some(false);
            });
            return result.map_err(|error| {
                if matches!(
                    MaintenanceDeferral::from_error(&error),
                    Some(MaintenanceDeferral::LocalBudget { .. })
                ) {
                    MaintenanceDeferral::LocalAlternatives.into()
                } else {
                    error
                }
            });
        }
        result
    }

    async fn prepare_paths(
        &self,
        original: &ControlHandle,
        gate: &AdmissionGate,
        tcp: bool,
        udp: bool,
        active_control: Option<&ControlHandle>,
        attempt: ProtectedAttempt,
    ) -> io::Result<PreparedPath> {
        let pending_admission = active_control.is_none();
        if tcp && udp && self.tcp_available() && self.udp_available() {
            let exchange_control = active_control.unwrap_or(original);
            let initiator = original.side().is_client();
            let deadline = tokio::time::Instant::from(attempt.deadline);
            let candidate = tokio::time::timeout_at(deadline, async {
                let tcp_exchanges =
                    TcpPunch::open_dual_stack_exchanges(original, exchange_control).await?;
                let race_sync =
                    open_tagged_exchange(initiator, exchange_control, RACE_SYNC_TAG).await?;
                let tcp_fut = self.prepare(
                    NativeMechanism::Tcp,
                    original,
                    gate,
                    active_control,
                    attempt,
                    Some(&tcp_exchanges),
                );
                let udp_fut = self.prepare(
                    NativeMechanism::Udp,
                    original,
                    gate,
                    active_control,
                    attempt,
                    None,
                );
                let winner = race_concurrent_preparations(tcp_fut, udp_fut, &race_sync, || {
                    !gate.allows_member_path_upgrade(original) || original.close_reason().is_some()
                })
                .await;
                if winner.is_err() {
                    // Keep a queued race choice (including RACE_NONE) readable on failure.
                    let _ = race_sync.finish_write().await;
                }
                let winner = winner?;
                drain_cancelled_udp_exchanges(initiator, exchange_control, &race_sync).await?;
                Ok::<_, io::Error>(winner)
            })
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "unified caller deadline exceeded")
            })??;
            return candidate.into_shared(original, gate, pending_admission);
        }
        if tcp {
            let deadline = tokio::time::Instant::from(attempt.deadline);
            return tokio::time::timeout_at(
                deadline,
                self.prepare(
                    NativeMechanism::Tcp,
                    original,
                    gate,
                    active_control,
                    attempt,
                    None,
                ),
            )
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "unified caller deadline exceeded")
            })??
            .into_shared(original, gate, pending_admission);
        }
        if udp {
            return self
                .prepare(
                    NativeMechanism::Udp,
                    original,
                    gate,
                    active_control,
                    attempt,
                    None,
                )
                .await?
                .into_shared(original, gate, pending_admission);
        }
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no prepared native data path",
        ))
    }
}

enum PreparedNative {
    Udp(PreparedUdpPath),
    Tcp(PreparedTcpPath),
}

pub(crate) struct NativeCandidate {
    adapter: NativePathAdapter,
    kind: NativeMechanism,
    prepared: PreparedNative,
    route: TransportAddr,
    local_socket: Option<iroh::endpoint::LocalSocketId>,
    qualification: PathQualification,
    original: iroh::endpoint::WeakControlConnection,
    stable_id: usize,
    owns_path: bool,
}
impl NativeCandidate {
    fn check(&self, original: &ControlHandle, gate: &AdmissionGate) -> io::Result<()> {
        if original.stable_id() != self.stable_id
            || !self.original.is_open()
            || !self.qualification.is_current()
            || !gate.allows_member_path_upgrade(original)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "native original qualification changed",
            ));
        }
        match &self.prepared {
            PreparedNative::Udp(prepared) => {
                if !self.adapter.udp_available() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "UDP resource disabled",
                    ));
                }
                let control = ControlSession::from_control(original.clone());
                match prepared {
                    PreparedUdpPath::Direct(path) => path.check(&control, gate)?,
                    PreparedUdpPath::Punching(attempt) => {
                        attempt.verify_winner_path(&control, gate)?
                    }
                }
            }
            PreparedNative::Tcp(path) => path.check(original, gate)?,
        }
        self.path_id(original).map(|_| ())
    }

    fn path_id(&self, original: &ControlHandle) -> io::Result<String> {
        let exact = match &self.prepared {
            PreparedNative::Udp(PreparedUdpPath::Direct(path)) => Some(path.id),
            _ => None,
        };
        original
            .paths()
            .iter()
            .find(|path| {
                path.remote_addr() == &self.route
                    && exact.is_none_or(|id| path.id() == id)
                    && self
                        .local_socket
                        .is_none_or(|local| path.local_socket_id() == Some(local))
            })
            .map(|path| path.id().to_string())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "exact native candidate path disappeared",
                )
            })
    }

    async fn retain_on_original(
        self,
        original: &ControlHandle,
        gate: &AdmissionGate,
        pending_admission: bool,
    ) -> io::Result<()> {
        self.check(original, gate)?;
        match self.prepared {
            PreparedNative::Udp(prepared) => {
                let control = ControlSession::from_control(original.clone());
                self.adapter
                    .udp
                    .retain_prepared_path(&control, gate, prepared, pending_admission)
                    .await?;
            }
            PreparedNative::Tcp(path) => path.retain_control(original, gate)?,
        }
        Ok(())
    }

    fn into_shared(
        mut self,
        original: &ControlHandle,
        gate: &AdmissionGate,
        pending_admission: bool,
    ) -> io::Result<PreparedPath> {
        let path_id = self.path_id(original)?;
        let tentative = match &mut self.prepared {
            PreparedNative::Udp(PreparedUdpPath::Direct(path)) => path.candidate.take(),
            _ => None,
        };
        // Preserve the actual observation through bilateral commit, including
        // checks after retain has consumed the candidate.
        let (generation, active_tcp) = match &mut self.prepared {
            PreparedNative::Tcp(path) => (path.network_validity(), path.active.take()),
            PreparedNative::Udp(_) => (original.udp_network_generation(), None),
        };
        let route = self.route.clone();
        let kind = self.kind;
        let owns_path = self.owns_path;
        let local_socket = self.local_socket;
        let qualification = self.qualification.clone();
        let adapter = self.adapter.clone();
        let state = Arc::new(Mutex::new(Some(self)));
        let current_state = state.clone();

        let current_original = original.clone();
        let current_gate = gate.clone();
        let current_route = route.clone();
        let retain_state = state.clone();

        let retain_original = original.clone();
        let retain_gate = gate.clone();

        let rollback_original = original.clone();
        let rollback_route = route.clone();
        let rollback_path_id = path_id.clone();
        let mut prepared = PreparedPath::candidate(original, route, move || {
            let original = &current_original;
            if !qualification.is_current()
                || !generation.is_current()
                || !current_gate.allows_member_path_upgrade(original)
                || original.close_reason().is_some()
                || (matches!(kind, NativeMechanism::Udp) && !adapter.udp_available())
                || (matches!(kind, NativeMechanism::Tcp) && !adapter.tcp_available())
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "native qualification changed",
                ));
            }
            if let Some(candidate) = current_state.lock().unwrap().as_ref() {
                candidate.check(original, &current_gate)?;
            }
            if !original.paths().iter().any(|path| {
                path.remote_addr() == &current_route
                    && local_socket.is_none_or(|id| path.local_socket_id() == Some(id))
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "retained native path disappeared",
                ));
            }
            Ok(())
        })
        .with_exact_path_id(path_id)
        .with_retain(move || {
            Box::pin(async move {
                let candidate = { retain_state.lock().unwrap().take() }
                    .ok_or_else(|| io::Error::other("native candidate already consumed"))?;
                let original = &retain_original;
                candidate
                    .retain_on_original(original, &retain_gate, pending_admission)
                    .await
            })
        })
        .with_rollback(move || {
            let candidate = {
                state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
            };
            // The path ID still belongs to this attempt after local retain;
            // close it if bilateral commitment does not finish.
            if owns_path {
                {
                    let original = rollback_original;
                    for path in original.paths().iter().filter(|path| {
                        path.id().to_string() == rollback_path_id
                            && path.remote_addr() == &rollback_route
                            && local_socket.is_none_or(|id| path.local_socket_id() == Some(id))
                    }) {
                        let _ = path.close();
                    }
                    if let TransportAddr::Custom(address) = rollback_route
                        && let Ok(runtime) = tokio::runtime::Handle::try_current()
                    {
                        runtime.spawn(async move {
                            let _ = original.retire_control_path(address).await;
                        });
                    }
                }
            }
            drop(candidate);
        });
        if let Some(path) = tentative {
            // A local retain precedes the peer's COMMITTED on C. Keep the
            // exact path owner until the coordinator finishes that exchange.
            prepared = prepared.with_commit(move || path.retain());
        }
        if let Some(path) = active_tcp {
            prepared = prepared.with_commit(move || path.retain());
        }
        Ok(prepared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct MockSync {
        tx: tokio::sync::mpsc::UnboundedSender<u8>,
        rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<u8>>,
        first_recv_gate: Option<(
            Arc<std::sync::atomic::AtomicUsize>,
            Arc<tokio::sync::Notify>,
        )>,
    }

    impl MockSync {
        fn pair() -> (Self, Self) {
            let (tx_a, rx_b) = tokio::sync::mpsc::unbounded_channel();
            let (tx_b, rx_a) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    tx: tx_a,
                    rx: tokio::sync::Mutex::new(rx_a),
                    first_recv_gate: None,
                },
                Self {
                    tx: tx_b,
                    rx: tokio::sync::Mutex::new(rx_b),
                    first_recv_gate: None,
                },
            )
        }

        /// Delays delivery of the peer's first choice until both peers have
        /// committed and sent their own first choice, deterministically
        /// exercising simultaneous cross-mechanism win races without sleep races.
        fn pair_with_simultaneous_first_choice() -> (Self, Self) {
            let (mut a, mut b) = Self::pair();
            let gate = (
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                Arc::new(tokio::sync::Notify::new()),
            );
            a.first_recv_gate = Some(gate.clone());
            b.first_recv_gate = Some(gate);
            (a, b)
        }
    }

    impl RaceSync for MockSync {
        async fn recv_choice(&self) -> io::Result<u8> {
            if let Some((sent, notify)) = &self.first_recv_gate {
                while sent.load(Ordering::Acquire) < 2 {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if sent.load(Ordering::Acquire) >= 2 {
                        break;
                    }
                    notified.await;
                }
            }
            self.rx
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "mock peer closed"))
        }

        async fn send_choice(&self, code: u8) -> io::Result<()> {
            self.tx
                .send(code)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "mock peer closed"))?;
            if let Some((sent, notify)) = &self.first_recv_gate {
                if sent.fetch_add(1, Ordering::AcqRel) + 1 >= 2 {
                    notify.notify_waiters();
                }
            }
            Ok(())
        }
    }

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn parallel_race_starts_tcp_and_udp_concurrently_and_cancels_slow_tcp_when_udp_wins() {
        let (sync_a, sync_b) = MockSync::pair();
        let tcp_started = Arc::new(AtomicBool::new(false));
        let udp_started = Arc::new(AtomicBool::new(false));
        let tcp_dropped = Arc::new(AtomicBool::new(false));

        let tcp_started_a = tcp_started.clone();
        let udp_started_a = udp_started.clone();
        let tcp_dropped_a = tcp_dropped.clone();

        let side_a = race_concurrent_preparations(
            async move {
                let _guard = DropFlag(tcp_dropped_a);
                tcp_started_a.store(true, Ordering::Release);
                std::future::pending::<io::Result<&'static str>>().await
            },
            async move {
                udp_started_a.store(true, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok("udp")
            },
            &sync_a,
            || false,
        );
        let side_b = race_concurrent_preparations(
            std::future::pending::<io::Result<&'static str>>(),
            async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok("udp")
            },
            &sync_b,
            || false,
        );

        let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(side_a, side_b)
        })
        .await
        .expect("UDP winner must not wait for stalled TCP");
        assert_eq!(res_a.unwrap(), "udp");
        assert_eq!(res_b.unwrap(), "udp");
        assert!(tcp_started.load(Ordering::Acquire));
        assert!(udp_started.load(Ordering::Acquire));
        assert!(
            tcp_dropped.load(Ordering::Acquire),
            "losing TCP future must be cancelled/dropped when UDP wins"
        );
    }

    #[tokio::test]
    async fn parallel_race_cancels_slow_udp_when_tcp_wins() {
        let (sync_a, sync_b) = MockSync::pair();
        let udp_dropped_a = Arc::new(AtomicBool::new(false));
        let udp_dropped_b = Arc::new(AtomicBool::new(false));
        let udp_dropped_a_flag = udp_dropped_a.clone();
        let udp_dropped_b_flag = udp_dropped_b.clone();

        let side_a = race_concurrent_preparations(
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok("tcp")
            },
            async move {
                let _guard = DropFlag(udp_dropped_a_flag);
                std::future::pending::<io::Result<&'static str>>().await
            },
            &sync_a,
            || false,
        );
        let side_b = race_concurrent_preparations(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok("tcp")
            },
            async move {
                let _guard = DropFlag(udp_dropped_b_flag);
                std::future::pending::<io::Result<&'static str>>().await
            },
            &sync_b,
            || false,
        );

        let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(side_a, side_b)
        })
        .await
        .expect("TCP winner must not wait for stalled UDP");
        assert_eq!(res_a.unwrap(), "tcp");
        assert_eq!(res_b.unwrap(), "tcp");
        assert!(udp_dropped_a.load(Ordering::Acquire));
        assert!(udp_dropped_b.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn parallel_race_survives_early_tcp_failure_and_completes_udp() {
        let (sync_a, sync_b) = MockSync::pair();
        let side_a = race_concurrent_preparations(
            async { Err::<&'static str, _>(io::Error::other("TCP unavailable")) },
            async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok("udp")
            },
            &sync_a,
            || false,
        );
        let side_b = race_concurrent_preparations(
            async { Err::<&'static str, _>(io::Error::other("TCP unavailable")) },
            async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok("udp")
            },
            &sync_b,
            || false,
        );
        let (res_a, res_b) = tokio::join!(side_a, side_b);
        assert_eq!(res_a.unwrap(), "udp");
        assert_eq!(res_b.unwrap(), "udp");
    }

    #[test]
    fn combine_prepare_errors_preserves_fatal_and_deferral_precedence() {
        let fatal = io::Error::new(io::ErrorKind::InvalidData, "bad frame");
        let defer: io::Error = MaintenanceDeferral::LocalAlternatives.into();
        let plain = io::Error::other("plain tcp fail");

        let combined = combine_prepare_errors(Some(fatal), Some(plain));
        assert_eq!(combined.kind(), io::ErrorKind::InvalidData);

        let plain2 = io::Error::other("plain tcp fail");
        let combined = combine_prepare_errors(Some(plain2), Some(defer));
        assert_eq!(
            MaintenanceDeferral::from_error(&combined),
            Some(&MaintenanceDeferral::LocalAlternatives)
        );
    }

    #[tokio::test]
    async fn parallel_race_simultaneous_cross_win_aborts_both_sides_when_local_udp_failed() {
        let (sync_a, sync_b) = MockSync::pair_with_simultaneous_first_choice();
        let tcp_dropped_a = Arc::new(AtomicBool::new(false));
        let udp_dropped_b = Arc::new(AtomicBool::new(false));
        let tcp_dropped_a_flag = tcp_dropped_a.clone();
        let udp_dropped_b_flag = udp_dropped_b.clone();

        // Side A: local UDP fails early, then local TCP succeeds simultaneously with Side B's UDP win.
        let side_a = race_concurrent_preparations(
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(DropFlag(tcp_dropped_a_flag))
            },
            async { Err::<DropFlag, _>(io::Error::other("local udp socket failed")) },
            &sync_a,
            || false,
        );
        // Side B: UDP wins at the same moment Side A's TCP wins.
        let side_b = race_concurrent_preparations(
            std::future::pending::<io::Result<DropFlag>>(),
            async move { Ok(DropFlag(udp_dropped_b_flag)) },
            &sync_b,
            || false,
        );

        let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(side_a, side_b)
        })
        .await
        .expect("simultaneous cross-win abort must not deadlock");
        assert!(
            res_a.is_err(),
            "side A must not return TCP alone (split-brain)"
        );
        assert!(
            res_b.is_err(),
            "side B must not return UDP alone (split-brain)"
        );
        assert!(
            tcp_dropped_a.load(Ordering::Acquire),
            "side A must drop its TCP winner on bilateral abort"
        );
        assert!(
            udp_dropped_b.load(Ordering::Acquire),
            "side B must drop its UDP winner on bilateral abort"
        );
    }

    #[tokio::test]
    async fn parallel_race_simultaneous_cross_win_resolves_bilaterally_to_udp_when_both_complete() {
        let (sync_a, sync_b) = MockSync::pair_with_simultaneous_first_choice();
        let (udp_release_tx, udp_release_rx) = tokio::sync::oneshot::channel::<()>();

        let side_a = race_concurrent_preparations(
            async { Ok("tcp") },
            async move {
                let _ = udp_release_rx.await;
                Ok("udp")
            },
            &sync_a,
            || false,
        );
        let side_b = race_concurrent_preparations(
            std::future::pending::<io::Result<&'static str>>(),
            async move {
                let _ = udp_release_tx.send(());
                Ok("udp")
            },
            &sync_b,
            || false,
        );

        let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(side_a, side_b)
        })
        .await
        .expect("simultaneous cross-win must converge to UDP");
        assert_eq!(res_a.unwrap(), "udp");
        assert_eq!(res_b.unwrap(), "udp");
    }

    #[tokio::test]
    async fn parallel_race_fatal_or_scope_error_signals_race_none_to_peer() {
        let (sync_a, sync_b) = MockSync::pair();
        let scope_invalid = Arc::new(AtomicBool::new(true));
        let scope_flag = scope_invalid.clone();

        let side_a = race_concurrent_preparations(
            async {
                Err::<&'static str, _>(io::Error::other("non-fatal error while scope invalid"))
            },
            std::future::pending::<io::Result<&'static str>>(),
            &sync_a,
            move || scope_flag.load(Ordering::Acquire),
        );
        let side_b = race_concurrent_preparations(
            std::future::pending::<io::Result<&'static str>>(),
            std::future::pending::<io::Result<&'static str>>(),
            &sync_b,
            || false,
        );

        let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(side_a, side_b)
        })
        .await
        .expect("peer must receive RACE_NONE and exit promptly on scope/fatal early return");
        assert!(res_a.is_err());
        assert!(res_b.is_err());
    }

    struct MockDrainExchange {
        id: u64,
        tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
        finished: Arc<AtomicBool>,
    }

    impl MockDrainExchange {
        fn pair(id: u64) -> (Self, Self) {
            let (tx_a, rx_b) = tokio::sync::mpsc::unbounded_channel();
            let (tx_b, rx_a) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    id,
                    tx: tx_a,
                    rx: tokio::sync::Mutex::new(rx_a),
                    finished: Arc::new(AtomicBool::new(false)),
                },
                Self {
                    id,
                    tx: tx_b,
                    rx: tokio::sync::Mutex::new(rx_b),
                    finished: Arc::new(AtomicBool::new(false)),
                },
            )
        }
    }

    impl DrainExchange for MockDrainExchange {
        fn stream_id(&self) -> u64 {
            self.id
        }

        async fn send_fixed(&self, bytes: &[u8]) -> io::Result<()> {
            self.tx
                .send(bytes.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "mock exchange closed"))
        }

        async fn recv_fixed(&self, len: usize) -> io::Result<Vec<u8>> {
            let msg =
                self.rx.lock().await.recv().await.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "mock exchange eof")
                })?;
            if msg.len() != len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "mock exchange message length mismatch",
                ));
            }
            Ok(msg)
        }

        async fn finish_write(&self) -> io::Result<()> {
            self.finished.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct MockDrainStreams {
        to_open: Mutex<std::collections::VecDeque<MockDrainExchange>>,
        to_accept: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<MockDrainExchange>>,
    }

    impl DrainStreams for MockDrainStreams {
        type Exchange = MockDrainExchange;

        async fn open_stream(&self) -> io::Result<Self::Exchange> {
            self.to_open
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| io::Error::other("no mock open stream"))
        }

        async fn accept_stream(&self) -> io::Result<Self::Exchange> {
            self.to_accept.lock().await.recv().await.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "no mock accept stream")
            })
        }
    }

    #[tokio::test]
    async fn drain_cancelled_udp_exchanges_handles_reordered_streams_and_rejects_bad_sentinel() {
        // 1. Sentinel arrives BEFORE reordered cancelled UDP streams (< sentinel_id).
        //    base_id = 12, cancelled UDP streams = 16, 20, sentinel = 24.
        let (sync_init, sync_resp) = MockDrainExchange::pair(12);
        let (udp_init_16, udp_resp_16) = MockDrainExchange::pair(16);
        let (udp_init_20, udp_resp_20) = MockDrainExchange::pair(20);
        let (sent_init_24, sent_resp_24) = MockDrainExchange::pair(24);
        let sent_finished = sent_init_24.finished.clone();
        drop((udp_init_16, udp_init_20));

        let (resp_tx, resp_rx) = tokio::sync::mpsc::unbounded_channel();
        // Deliver out of order: sentinel 24 FIRST, then 20, then 16!
        resp_tx.send(sent_resp_24).unwrap();
        resp_tx.send(udp_resp_20).unwrap();
        resp_tx.send(udp_resp_16).unwrap();

        let (_unused_tx, init_rx) = tokio::sync::mpsc::unbounded_channel();
        let init_ctrl = MockDrainStreams {
            to_open: Mutex::new(std::collections::VecDeque::from([sent_init_24])),
            to_accept: tokio::sync::Mutex::new(init_rx),
        };
        let resp_ctrl = MockDrainStreams {
            to_open: Mutex::new(std::collections::VecDeque::new()),
            to_accept: tokio::sync::Mutex::new(resp_rx),
        };

        let (r_init, r_resp) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                drain_cancelled_udp_exchanges_with(true, &init_ctrl, &sync_init, None),
                drain_cancelled_udp_exchanges_with(false, &resp_ctrl, &sync_resp, Some(0)),
            )
        })
        .await
        .expect("reordered drain must complete without deadlock");
        r_init.unwrap();
        r_resp.unwrap();
        assert!(
            sent_finished.load(Ordering::Acquire),
            "initiator must finish sentinel send half cleanly"
        );
        assert!(
            sync_init.finished.load(Ordering::Acquire),
            "initiator must finish race sync after sending the sentinel ID"
        );
        assert!(
            sync_resp.finished.load(Ordering::Acquire),
            "responder must finish race sync after sending the drain ACK"
        );
        // Verify ALL 3 streams (including 20 and 16 arriving after 24) were drained.
        assert!(
            resp_ctrl.to_accept.lock().await.try_recv().is_err(),
            "no cancelled UDP streams may remain in accept queue after drain"
        );

        // 2. Reject invalid sentinel_id (<= base_id, wrong parity, or beyond MAX_RACE_DRAIN_STREAMS).
        for bad_sentinel in [
            12u64,                                 // equal to base_id
            8u64,                                  // less than base_id
            17u64,                                 // wrong parity
            12 + (MAX_RACE_DRAIN_STREAMS + 1) * 4, // exceeds bound
        ] {
            let (sync_a, sync_b) = MockDrainExchange::pair(12);
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let resp_ctrl = MockDrainStreams {
                to_open: Mutex::new(std::collections::VecDeque::new()),
                to_accept: tokio::sync::Mutex::new(rx),
            };
            sync_a
                .send_fixed(&bad_sentinel.to_be_bytes())
                .await
                .unwrap();
            let err = drain_cancelled_udp_exchanges_with(false, &resp_ctrl, &sync_b, None)
                .await
                .expect_err("invalid sentinel must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }
}

//! TCP traversal during the fork-owned admitted control stage.
use crate::{
    admission_gate::AdmissionGate, connection_coordinator::connection_diagnostic::AttemptLog,
    tcp_transport::TcpTransport,
};
use iroh::{
    TransportAddr,
    endpoint::{
        ControlExchange, ControlHandle, ControlMessageFormat, DataCandidatePath, ObservationFamily,
        WeakControlConnection,
    },
};
use n0_watcher::Watcher;
use netwatch::interfaces::{
    is_excluded_virtual_ip, virtual_network_exclusion_epoch, watch_virtual_network_exclusion_epoch,
};

fn physical_observation(result: &crate::tcp_observation::TcpSocketObservation) -> bool {
    [result.destination, result.local_addr, result.mapped]
        .into_iter()
        .all(|addr| !is_excluded_virtual_ip(addr.ip()))
}

const TCP_EXCHANGE_TAG_IPV4: u8 = 1;
const TCP_EXCHANGE_TAG_IPV6: u8 = 2;

const FUSED_TCP_HAS_V4: u8 = 1 << 0;
const FUSED_TCP_HAS_V6: u8 = 1 << 1;
const FUSED_TCP_PRIMARY_V6: u8 = 1 << 2;
const FUSED_TCP_MASK_VALID: u8 = FUSED_TCP_HAS_V4 | FUSED_TCP_HAS_V6 | FUSED_TCP_PRIMARY_V6;

fn encode_fused_family_bits(has_v4: bool, has_v6: bool, primary_family: ObservationFamily) -> u8 {
    u8::from(has_v4)
        | (u8::from(has_v6) << 1)
        | (u8::from(primary_family == ObservationFamily::Ipv6) << 2)
}

fn negotiate_fused_families(
    local_bits: u8,
    peer_bits: u8,
    admission: bool,
) -> Vec<ObservationFamily> {
    let common = local_bits & peer_bits;
    let common_v4 = (common & FUSED_TCP_HAS_V4) != 0;
    let common_v6 = (common & FUSED_TCP_HAS_V6) != 0;
    let local_v6 = (local_bits & FUSED_TCP_PRIMARY_V6) != 0;
    let peer_v6 = (peer_bits & FUSED_TCP_PRIMARY_V6) != 0;
    match (common_v4, common_v6) {
        (false, false) => Vec::new(),
        (true, false) => vec![ObservationFamily::Ipv4],
        (false, true) => vec![ObservationFamily::Ipv6],
        (true, true) => {
            if admission {
                if local_v6 && peer_v6 {
                    vec![ObservationFamily::Ipv6]
                } else {
                    vec![ObservationFamily::Ipv4]
                }
            } else if local_v6 == peer_v6 {
                // Both peers already entered with the same primary family (including
                // per-family StreamKind::DirectTraversal / DirectTraversalIpv6).
                // Stay strictly on that family so an IPv4 stream never secretly runs
                // IPv6 or contaminates IPv4 traversal pacing.
                if local_v6 {
                    vec![ObservationFamily::Ipv6]
                } else {
                    vec![ObservationFamily::Ipv4]
                }
            } else {
                // Single-stream repair where both peers are dual-stack but started
                // with opposite primary bindings: align deterministically on IPv4
                // first, then fall back to IPv6 only after a synchronized failure.
                vec![ObservationFamily::Ipv4, ObservationFamily::Ipv6]
            }
        }
    }
}

fn should_claim_initial(initial: bool, supports_punching: bool, has_family_listener: bool) -> bool {
    initial && supports_punching && has_family_listener
}

pub(crate) struct DualStackTcpExchanges {
    pub(crate) ipv4: ControlExchange,
    pub(crate) ipv6: ControlExchange,
}

pub(crate) async fn open_tagged_exchange(
    initiator: bool,
    exchange_control: &ControlHandle,
    tag: u8,
) -> io::Result<ControlExchange> {
    let format = ControlMessageFormat::Fixed { length: 1 };
    if initiator {
        let exchange = exchange_control.open_control_exchange().await?;
        exchange.send_message(format, &[tag]).await?;
        Ok(exchange)
    } else {
        let exchange = exchange_control.accept_control_exchange().await?;
        let received = exchange.recv_message(format).await?;
        if received != [tag] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected control exchange tag",
            ));
        }
        Ok(exchange)
    }
}

fn route_families(routes: &[SocketAddr]) -> Vec<bool> {
    let mut families = Vec::with_capacity(2);
    if routes.iter().any(|addr| addr.is_ipv4()) {
        families.push(false);
    }
    if routes.iter().any(|addr| addr.is_ipv6()) {
        families.push(true);
    }
    families
}

#[cfg(test)]
fn alternate_family(family: ObservationFamily) -> ObservationFamily {
    match family {
        ObservationFamily::Ipv4 => ObservationFamily::Ipv6,
        ObservationFamily::Ipv6 => ObservationFamily::Ipv4,
    }
}

fn is_fatal_tcp_family_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
    )
}

enum TcpExchangeOutcome {
    Prepared(PreparedTcpPath),
    /// Both peers consumed the exact same wire boundary for this family, so a
    /// shared single-stream exchange may safely advance to the next family.
    SynchronizedFailure(io::Error),
    /// The exchange was interrupted, broken, or unilaterally aborted; callers
    /// must not read or write further frames on the same exchange.
    UnsynchronizedFailure(io::Error),
}

impl TcpExchangeOutcome {
    fn into_result(self) -> io::Result<PreparedTcpPath> {
        match self {
            Self::Prepared(prepared) => Ok(prepared),
            Self::SynchronizedFailure(err) | Self::UnsynchronizedFailure(err) => Err(err),
        }
    }
}

enum Preparation<'a> {
    Admission {
        exchange: &'a ControlExchange,
    },
    Active {
        control: &'a ControlHandle,
        exchange: &'a ControlExchange,
    },
    Fused {
        exchange: &'a ControlExchange,
        admission: bool,
        physical: Option<iroh::endpoint::MemberPunching>,
    },
}
use serde_json::json;
use std::{
    collections::HashMap,
    io::{self, Write},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Debug)]
pub(crate) struct TcpPunch {
    pub(crate) transport: TcpTransport,
    pub(crate) observers: Vec<iroh::RelayUrl>,
    pub(crate) resources: crate::resources::ResourceConfig,
    attempts: Arc<Mutex<HashMap<(iroh::EndpointId, Vec<u8>, bool), PeerAttempt>>>,
}

#[derive(Debug)]
struct PeerAttempt {
    preferred: bool,
    token: [u8; 16],
    connection: WeakControlConnection,
    released: bool,
}

struct AttemptClaim {
    attempts: Arc<Mutex<HashMap<(iroh::EndpointId, Vec<u8>, bool), PeerAttempt>>>,
    key: (iroh::EndpointId, Vec<u8>, bool),
    token: [u8; 16],
}

/// A validated restricted TCP candidate. Preparation owns its exact circuit
/// and deduplication claim; only the coordinator's final commit retains them.
pub(crate) struct PreparedTcpPath {
    punch: TcpPunch,
    claim: Option<AttemptClaim>,
    circuit: Option<crate::tcp_transport::TcpCircuitLease>,
    pub(crate) active: Option<ActiveTcpPath>,
    observation: crate::tcp_observation::TcpSocketObservation,
    generation: iroh::endpoint::ObservationValidity,
    exclusion_epoch: u64,
    route: iroh_base::CustomAddr,
    original: WeakControlConnection,
    connection_id: usize,
    physical_complete: bool,
}

pub(crate) struct ActiveTcpPath {
    original: ControlHandle,
    route: TransportAddr,
    opened: Option<DataCandidatePath>,
    received_candidate: bool,
    circuit: Option<crate::tcp_transport::TcpCircuitLease>,
    pending: Option<crate::tcp_transport::PendingTcpPath>,
}

impl ActiveTcpPath {
    pub(crate) fn retain(mut self) {
        self.received_candidate = false;
        if let Some(path) = self.opened.take() {
            path.retain();
        }
        if let Some(circuit) = self.circuit.take() {
            circuit.retain_in_transport();
        }
        if let Some(pending) = self.pending.take() {
            pending.commit();
        }
    }
}

impl Drop for ActiveTcpPath {
    fn drop(&mut self) {
        if self.received_candidate {
            for path in self
                .original
                .paths()
                .iter()
                .filter(|path| path.remote_addr() == &self.route)
            {
                let _ = path.close();
            }
        }
    }
}

impl PreparedTcpPath {
    pub(crate) fn network_validity(&self) -> iroh::endpoint::ObservationValidity {
        self.generation.clone()
    }
    pub(crate) fn route(&self) -> &iroh_base::CustomAddr {
        &self.route
    }

    pub(crate) fn check(&self, connection: &ControlHandle, gate: &AdmissionGate) -> io::Result<()> {
        if connection.stable_id() != self.connection_id
            || !self.original.is_open()
            || connection.close_reason().is_some()
            || !gate.allows_member_path_upgrade(connection)
            || !self.generation.is_current()
            || self.exclusion_epoch != virtual_network_exclusion_epoch()
            || !physical_observation(&self.observation)
            || connection.is_closed()
            || if self.physical_complete {
                !self
                    .active
                    .as_ref()
                    .and_then(|active| active.circuit.as_ref())
                    .or(self.circuit.as_ref())
                    .is_some_and(|circuit| circuit.binding_is_live(self.observation.local_addr))
            } else {
                !self.observation.is_fresh()
            }
            || !self.punch.resources.allows_custom(&self.route)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "TCP candidate scope changed before retention",
            ));
        }
        if !connection
            .paths()
            .iter()
            .any(|path| path.remote_addr() == &TransportAddr::Custom(self.route.clone()))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "TCP candidate path disappeared",
            ));
        }
        Ok(())
    }

    pub(crate) fn retain_control(
        self,
        connection: &ControlHandle,
        gate: &AdmissionGate,
    ) -> io::Result<()> {
        self.check(connection, gate)?;
        if let Some(claim) = &self.claim {
            self.punch
                .release_claims(std::slice::from_ref(claim), connection)?;
            self.check(connection, gate)?;
        }
        let Some(claim) = self.claim else {
            if let Some(active) = self.active {
                active.retain();
            }
            return Ok(());
        };
        if let Some(active) = self.active {
            active.retain();
        }
        let closed = connection.weak_handle();
        let drained = connection.transport_drained();
        let mut circuit = self.circuit;
        if let Some(lease) = &mut circuit {
            lease.mark_retained();
        }
        tokio::spawn(async move {
            closed.closed().await;
            drop(claim);
            drained.await;
            drop(circuit);
        });
        Ok(())
    }
}

impl Drop for AttemptClaim {
    fn drop(&mut self) {
        let mut attempts = self.attempts.lock().unwrap();
        if attempts
            .get(&self.key)
            .is_some_and(|attempt| attempt.token == self.token)
        {
            attempts.remove(&self.key);
        }
    }
}

impl TcpPunch {
    pub(crate) async fn open_dual_stack_exchanges(
        connection: &ControlHandle,
        exchange_control: &ControlHandle,
    ) -> io::Result<DualStackTcpExchanges> {
        let initiator = connection.side().is_client();
        let ipv4 = open_tagged_exchange(initiator, exchange_control, TCP_EXCHANGE_TAG_IPV4).await?;
        let ipv6 = open_tagged_exchange(initiator, exchange_control, TCP_EXCHANGE_TAG_IPV6).await?;
        Ok(DualStackTcpExchanges { ipv4, ipv6 })
    }

    pub(crate) async fn retain_existing_control(
        &self,
        connection: &ControlHandle,
    ) -> io::Result<()> {
        self.retain_existing_after(connection, std::future::ready(Ok(())))
            .await
    }

    pub(crate) async fn retain_existing_after<T>(
        &self,
        connection: &ControlHandle,
        qualification: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let mut routes = Vec::new();
        for path in connection.paths().iter() {
            if let TransportAddr::Custom(address) = path.remote_addr()
                && address.id() == crate::tcp_transport::DATA_TRANSPORT_ID
            {
                if !self.resources.allows_custom(address) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "existing TCP route denied",
                    ));
                }
                let socket_addr = TcpTransport::socket_addr(address)?;
                routes.push(socket_addr);
            }
        }
        if routes.is_empty() {
            return Err(io::Error::other("TCP path disappeared"));
        }
        let claims = self.claim_families(connection, route_families(&routes))?;
        let mut circuits = Vec::new();
        for socket_addr in routes {
            circuits.push(self.transport.retain_existing(socket_addr)?);
        }
        // The authenticated original must finish fresh qualification while
        // competing claims are still replaceable. Cancellation releases all.
        let outcome = qualification.await?;
        self.release_claims(&claims, connection)?;
        let closed = connection.weak_handle();
        let drained = connection.transport_drained();
        tokio::spawn(async move {
            closed.closed().await;
            drop(claims);
            drained.await;
            drop(circuits);
        });
        Ok(outcome)
    }

    pub(crate) fn new(
        transport: TcpTransport,
        observers: Vec<iroh::RelayUrl>,
        resources: crate::resources::ResourceConfig,
    ) -> Self {
        Self {
            transport,
            observers,
            resources,
            attempts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn release_claims(
        &self,
        claims: &[AttemptClaim],
        connection: &ControlHandle,
    ) -> io::Result<()> {
        let mut attempts = self.attempts.lock().unwrap();
        if connection.close_reason().is_some()
            || claims.iter().any(|claim| {
                attempts
                    .get(&claim.key)
                    .is_none_or(|attempt| attempt.token != claim.token)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "TCP peer attempt no longer owns release",
            ));
        }
        for claim in claims {
            attempts.get_mut(&claim.key).unwrap().released = true;
        }
        Ok(())
    }

    fn claim_families(
        &self,
        connection: &ControlHandle,
        families: Vec<bool>,
    ) -> io::Result<Vec<AttemptClaim>> {
        let preferred = connection.side().is_client() == (connection.id() < connection.remote_id());
        let mut token = [0; 16];
        connection
            .export_keying_material(&mut token, b"miocube-tcp-attempt-choice-v1", b"")
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let keys: Vec<_> = families
            .into_iter()
            .map(|ipv6| (connection.remote_id(), connection.alpn().to_vec(), ipv6))
            .collect();
        let mut attempts = self.attempts.lock().unwrap();
        // Preflight both families before replacing either. Preference and the
        // TLS exporter are identical on the two authenticated endpoints.
        if connection.close_reason().is_some()
            || keys.iter().any(|key| {
                attempts.get(key).is_some_and(|old| {
                    old.connection.is_open()
                        && (old.released
                            || (old.preferred && !preferred)
                            || (old.preferred == preferred && old.token <= token))
                })
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "duplicate TCP peer attempt",
            ));
        }
        let mut claims = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(old) = attempts.insert(
                key.clone(),
                PeerAttempt {
                    preferred,
                    token,
                    connection: connection.weak_handle(),
                    released: false,
                },
            ) {
                old.connection
                    .close(0u32.into(), b"superseded duplicate TCP peer attempt");
            }
            claims.push(AttemptClaim {
                attempts: self.attempts.clone(),
                key,
                token,
            });
        }
        Ok(claims)
    }

    /// The protected candidate exchange must complete under the
    /// original connection's attempt claim before common path commitment.
    pub(crate) async fn prepare_control(
        &self,
        connection: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
    ) -> io::Result<PreparedTcpPath> {
        let exchanges = Self::open_dual_stack_exchanges(connection, connection).await?;
        self.prepare_control_with_exchanges(connection, gate, log, &exchanges)
            .await
    }

    pub(crate) async fn prepare_control_with_exchanges(
        &self,
        connection: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
        exchanges: &DualStackTcpExchanges,
    ) -> io::Result<PreparedTcpPath> {
        self.prepare_dual_stack(connection, None, gate, log, exchanges)
            .await
    }

    pub(crate) async fn prepare_active(
        &self,
        original: &ControlHandle,
        control: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
    ) -> io::Result<PreparedTcpPath> {
        let exchanges = Self::open_dual_stack_exchanges(original, control).await?;
        self.prepare_active_with_exchanges(original, control, gate, log, &exchanges)
            .await
    }

    pub(crate) async fn prepare_active_with_exchanges(
        &self,
        original: &ControlHandle,
        control: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
        exchanges: &DualStackTcpExchanges,
    ) -> io::Result<PreparedTcpPath> {
        self.prepare_dual_stack(original, Some(control), gate, log, exchanges)
            .await
    }

    async fn prepare_dual_stack(
        &self,
        connection: &ControlHandle,
        active_control: Option<&ControlHandle>,
        gate: &AdmissionGate,
        log: AttemptLog,
        exchanges: &DualStackTcpExchanges,
    ) -> io::Result<PreparedTcpPath> {
        let exchange_control = active_control.unwrap_or(connection);
        let first_prep = match active_control {
            Some(control) => Preparation::Active {
                control,
                exchange: &exchanges.ipv4,
            },
            None => Preparation::Admission {
                exchange: &exchanges.ipv4,
            },
        };
        let first_err = match self
            .prepare_with_exchange(
                connection,
                gate,
                log.clone(),
                first_prep,
                ObservationFamily::Ipv4,
                true,
            )
            .await
        {
            Ok(prepared) => return Ok(prepared),
            Err(err) => {
                if is_fatal_tcp_family_error(&err)
                    || connection.close_reason().is_some()
                    || exchange_control.close_reason().is_some()
                    || !gate.allows_member_path_upgrade(connection)
                {
                    return Err(err);
                }
                err
            }
        };
        let second_prep = match active_control {
            Some(control) => Preparation::Active {
                control,
                exchange: &exchanges.ipv6,
            },
            None => Preparation::Admission {
                exchange: &exchanges.ipv6,
            },
        };
        match self
            .prepare_with_exchange(
                connection,
                gate,
                log,
                second_prep,
                ObservationFamily::Ipv6,
                true,
            )
            .await
        {
            Ok(prepared) => Ok(prepared),
            Err(err) if is_fatal_tcp_family_error(&err) => Err(err),
            Err(err) => {
                if self.transport.bound_socket_addr_for_family(true).is_some() {
                    Err(err)
                } else {
                    Err(first_err)
                }
            }
        }
    }

    pub(crate) async fn prepare_fused(
        &self,
        original: &ControlHandle,
        exchange: &ControlExchange,
        gate: &AdmissionGate,
        log: AttemptLog,
        admission: bool,
        physical: iroh::endpoint::MemberPunching,
    ) -> io::Result<PreparedTcpPath> {
        let has_v4 = self.transport.bound_socket_addr_for_family(false).is_some();
        let has_v6 = self.transport.bound_socket_addr_for_family(true).is_some();
        let primary_family = if let Some(binding) = physical.binding() {
            if binding.is_ipv6() {
                ObservationFamily::Ipv6
            } else {
                ObservationFamily::Ipv4
            }
        } else if has_v4 {
            ObservationFamily::Ipv4
        } else if has_v6 {
            ObservationFamily::Ipv6
        } else {
            ObservationFamily::Ipv4
        };
        let local_bits = encode_fused_family_bits(has_v4, has_v6, primary_family);
        let mask_format = ControlMessageFormat::Fixed { length: 1 };
        exchange.send_message(mask_format, &[local_bits]).await?;
        let received_bits = exchange.recv_message(mask_format).await?;
        if received_bits.len() != 1 || (received_bits[0] & !FUSED_TCP_MASK_VALID) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid fused TCP family mask",
            ));
        }
        let families = negotiate_fused_families(local_bits, received_bits[0], admission);
        if families.is_empty() {
            exchange.finish_send().await?;
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no common TCP address family",
            ));
        }
        let mut first_err: Option<io::Error> = None;
        for (index, family) in families.iter().copied().enumerate() {
            let is_last = index + 1 == families.len();
            // Keep `physical` armed across attempts (never call `physical.finish()`
            // before handshake completion) so `direct.rs`'s `binding_lost_while_held`
            // remains active throughout observation and single-stream fallback.
            match self
                .prepare_with_exchange_outcome(
                    original,
                    gate,
                    log.clone(),
                    Preparation::Fused {
                        exchange,
                        admission,
                        physical: Some(physical.clone()),
                    },
                    family,
                    is_last,
                )
                .await
            {
                TcpExchangeOutcome::Prepared(prepared) => return Ok(prepared),
                TcpExchangeOutcome::UnsynchronizedFailure(err) => return Err(err),
                TcpExchangeOutcome::SynchronizedFailure(err) => {
                    if is_last
                        || is_fatal_tcp_family_error(&err)
                        || original.close_reason().is_some()
                        || !gate.allows_member_path_upgrade(original)
                    {
                        if is_last
                            && self
                                .transport
                                .bound_socket_addr_for_family(family == ObservationFamily::Ipv6)
                                .is_none()
                            && let Some(prev) = first_err
                        {
                            return Err(prev);
                        }
                        return Err(err);
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        Err(first_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no common TCP address family",
            )
        }))
    }

    async fn prepare_with_exchange(
        &self,
        connection: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
        preparation: Preparation<'_>,
        family: ObservationFamily,
        finish_on_unavailable: bool,
    ) -> io::Result<PreparedTcpPath> {
        self.prepare_with_exchange_outcome(
            connection,
            gate,
            log,
            preparation,
            family,
            finish_on_unavailable,
        )
        .await
        .into_result()
    }

    async fn prepare_with_exchange_outcome(
        &self,
        connection: &ControlHandle,
        gate: &AdmissionGate,
        log: AttemptLog,
        preparation: Preparation<'_>,
        family: ObservationFamily,
        finish_on_unavailable: bool,
    ) -> TcpExchangeOutcome {
        let exchange_control = match preparation {
            Preparation::Active { control, .. } => control,
            _ => connection,
        };
        let exchange = match preparation {
            Preparation::Admission { exchange }
            | Preparation::Active { exchange, .. }
            | Preparation::Fused { exchange, .. } => exchange,
        };
        let initial = matches!(
            preparation,
            Preparation::Admission { .. }
                | Preparation::Fused {
                    admission: true,
                    ..
                }
        );
        let mut exclusions = watch_virtual_network_exclusion_epoch();
        let exclusion_epoch = exclusions.get();
        let check = || {
            if connection.close_reason().is_some()
                || exchange_control.close_reason().is_some()
                || !gate.allows_member_path_upgrade(connection)
                || virtual_network_exclusion_epoch() != exclusion_epoch
            {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "TCP member scope invalidated",
                ))
            } else {
                Ok(())
            }
        };
        if let Err(err) = check() {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        let physical_required = matches!(preparation, Preparation::Fused { .. });
        let caller_physical = match &preparation {
            Preparation::Fused { physical, .. } => physical.clone(),
            _ => None,
        };
        let mut acquired_physical: Option<iroh::endpoint::MemberPunching> = None;
        let ipv6 = family == ObservationFamily::Ipv6;
        let has_family_listener = self.transport.bound_socket_addr_for_family(ipv6).is_some();
        // Active work already holds the exact M's reservation. Initial
        // contact deduplication must never replace or pin another living M.
        // Unsupported families only send the unavailable frame.
        let claim = if should_claim_initial(
            initial,
            self.transport.supports_punching(),
            has_family_listener,
        ) {
            match self.claim_families(connection, vec![ipv6]) {
                Ok(mut claims) => claims.pop(),
                Err(err) => return TcpExchangeOutcome::UnsynchronizedFailure(err),
            }
        } else {
            None
        };
        if let Err(err) = check() {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        let mut observation = None;
        // Both peers consume the protected TCP phase even when only one can
        // punch or lacks a listener for this address family. Unsupported
        // platforms or absent families neither query observers nor prime a
        // circuit, and report unavailable so both peers stay synchronized.
        if self.transport.supports_punching() && has_family_listener {
            let dynamic = self.resources.tcp_observation_resources();
            let observers: std::borrow::Cow<'_, [iroh::RelayUrl]> =
                if self.resources.has_live_override()
                    || !self.resources.https_observer_resources().is_empty()
                {
                    std::borrow::Cow::Owned(dynamic)
                } else {
                    std::borrow::Cow::Borrowed(&self.observers)
                };
            for (index, observer) in observers.iter().enumerate() {
                if let Err(err) = check() {
                    return TcpExchangeOutcome::UnsynchronizedFailure(err);
                }
                let phase = log.phase(
                    "observation",
                    json!({
                        "method": "tcp",
                        "family": if ipv6 { "ipv6" } else { "ipv4" },
                        "observerIndex": index,
                    }),
                );
                let sample = async {
                    let default_port = crate::tcp_observation::default_observation_port(observer);
                    let destinations = connection
                        .resolve_observation_addrs(observer, family, default_port)
                        .await?;
                    let mut last_err: Option<io::Error> = None;
                    for destination in destinations {
                        check()?;
                        let round_listener = match self.transport.bind_punch_listener(destination) {
                            Ok(listener) => listener,
                            Err(err) => {
                                last_err = Some(err);
                                continue;
                            }
                        };
                        let listener = round_listener.local_addr();
                        let attempt = if physical_required {
                            if let Some(previous) = acquired_physical.take() {
                                previous.finish();
                            }
                            match connection.try_member_punching(listener, destination, true) {
                                Ok(permit) => {
                                    let source = permit.binding().expect("TCP physical source");
                                    acquired_physical = Some(permit);
                                    crate::tcp_observation::observe_on_listener(
                                        connection,
                                        &self.transport,
                                        observer,
                                        family,
                                        destination,
                                        round_listener,
                                        Some(source),
                                    )
                                    .await
                                }
                                Err(err) => Err(err),
                            }
                        } else {
                            crate::tcp_observation::observe_on_listener(
                                connection,
                                &self.transport,
                                observer,
                                family,
                                destination,
                                round_listener,
                                None,
                            )
                            .await
                        };
                        match attempt {
                            Ok(obs) => return Ok(obs),
                            Err(err) => {
                                last_err = Some(err);
                            }
                        }
                    }
                    Err(last_err.unwrap_or_else(|| {
                        io::Error::other("observer has no reachable address for family")
                    }))
                }
                .await;
                match sample {
                    Ok(result)
                        if result.is_fresh()
                            && family.matches(result.mapped)
                            && physical_observation(&result) =>
                    {
                        phase.finish("succeeded");
                        observation = Some(result);
                        break;
                    }
                    Ok(_) => {
                        tracing::debug!(
                            family = if ipv6 { "ipv6" } else { "ipv4" },
                            observer = %observer,
                            "TCP observation result rejected by freshness/family/physical check"
                        );
                        phase.finish("failed");
                    }
                    Err(err) => {
                        tracing::debug!(
                            family = if ipv6 { "ipv6" } else { "ipv4" },
                            observer = %observer,
                            error = %err,
                            raw_os_error = ?err.raw_os_error(),
                            "TCP observation attempt failed"
                        );
                        phase.finish("failed");
                    }
                }
            }
        }
        if let Some(result) = &observation {
            let _ = writeln!(
                std::io::stderr(),
                "TCP_OBSERVED stable_id={} listener={} source={} destination={} candidate={}",
                connection.stable_id(),
                result.listener,
                result.local_addr,
                result.destination,
                result.mapped
            );
        } else if let Some(permit) = acquired_physical.take() {
            permit.finish();
        }
        let generation = observation
            .as_ref()
            .map(|result| result.generation.clone())
            .unwrap_or_else(|| connection.udp_network_generation());
        if let Err(err) = check() {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        // Keep both peers in the TCP phase even when only one observer fails.
        // The retained observation socket lives through the path decision.
        let preface: &[u8; 8] = if ipv6 { b"MIOTCP02" } else { b"MIOTCP01" };
        let length = if ipv6 { 27 } else { 15 };
        let mut candidate = preface.to_vec();
        if let Some(result) = &observation
            && result.is_fresh()
            && physical_observation(result)
        {
            candidate.push(1);
            match result.mapped.ip() {
                std::net::IpAddr::V4(ip) => candidate.extend(ip.octets()),
                std::net::IpAddr::V6(ip) => candidate.extend(ip.octets()),
            }
            candidate.extend(result.mapped.port().to_be_bytes());
        } else {
            candidate.resize(length, 0);
        }
        let format = ControlMessageFormat::Fixed { length };
        let candidates = async {
            exchange.send_message(format, &candidate).await?;
            exchange.recv_message(format).await
        };
        let received = tokio::select! { biased;
            _ = exclusions.updated() => {
                return TcpExchangeOutcome::UnsynchronizedFailure(io::ErrorKind::Interrupted.into());
            }
            _ = async {
                while generation.is_current() {
                    connection.wait_network_generation_change(&generation).await;
                }
            }, if observation.is_some() => {
                return TcpExchangeOutcome::UnsynchronizedFailure(io::ErrorKind::Interrupted.into());
            }
            result = candidates => match result {
                Ok(received) => received,
                Err(err) => return TcpExchangeOutcome::UnsynchronizedFailure(err),
            },
        };
        if received[..8] != *preface || received[8] > 1 {
            return TcpExchangeOutcome::UnsynchronizedFailure(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid protected TCP candidate",
            ));
        }
        if candidate[8] == 0 || received[8] == 0 {
            if finish_on_unavailable && let Err(err) = exchange.finish_send().await {
                return TcpExchangeOutcome::UnsynchronizedFailure(err);
            }
            return TcpExchangeOutcome::SynchronizedFailure(io::Error::other(
                "TCP observation unavailable at a peer",
            ));
        }
        let ip = if ipv6 {
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(
                <[u8; 16]>::try_from(&received[9..25]).unwrap(),
            ))
        } else {
            std::net::IpAddr::V4(std::net::Ipv4Addr::from(
                <[u8; 4]>::try_from(&received[9..13]).unwrap(),
            ))
        };
        let remote = SocketAddr::new(
            ip,
            u16::from_be_bytes(received[length - 2..].try_into().unwrap()),
        );
        let route = TcpTransport::address(remote);
        let allowed = self.resources.allows_custom(&route)
            && !is_excluded_virtual_ip(remote.ip())
            && !remote.ip().is_unspecified()
            && !remote.ip().is_multicast()
            && remote.port() != 0;
        let mut active = if !initial || matches!(preparation, Preparation::Fused { .. }) {
            let remote_addr = TransportAddr::Custom(route.clone());
            let local_opens = connection.side().is_client();
            let owned = allowed
                && !connection.paths().iter().any(|path| {
                    path.remote_addr() == &remote_addr
                        && self
                            .transport
                            .data_path_qualified(&route, connection.stable_id())
                });
            let pending = if owned {
                match self.transport.qualify_after_commit(connection, remote) {
                    Ok(pending) => Some(pending),
                    Err(err) => return TcpExchangeOutcome::UnsynchronizedFailure(err),
                }
            } else {
                None
            };
            Some(ActiveTcpPath {
                original: connection.clone(),
                route: remote_addr,
                opened: None,
                received_candidate: owned && !local_opens,
                circuit: None,
                pending,
            })
        } else {
            None
        };
        if let Err(err) = exchange
            .send_message(
                iroh::endpoint::ControlMessageFormat::Fixed { length: 1 },
                &[u8::from(allowed)],
            )
            .await
        {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        let peer_allowed = match exchange
            .recv_message(iroh::endpoint::ControlMessageFormat::Fixed { length: 1 })
            .await
        {
            Ok(bytes) => bytes,
            Err(err) => return TcpExchangeOutcome::UnsynchronizedFailure(err),
        };
        if peer_allowed[0] > 1 {
            return TcpExchangeOutcome::UnsynchronizedFailure(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid TCP permission status",
            ));
        }
        if !allowed || peer_allowed[0] == 0 {
            if finish_on_unavailable && let Err(err) = exchange.finish_send().await {
                return TcpExchangeOutcome::UnsynchronizedFailure(err);
            }
            return TcpExchangeOutcome::SynchronizedFailure(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "TCP candidate denied",
            ));
        }
        if let Err(err) = check() {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        let has_physical = acquired_physical.is_some() || caller_physical.is_some();
        let mut circuit = None;
        let mut physical_finished = false;
        let validation = log
            .phase(
                "punch",
                json!({"routeKind":"tcp","validationBudgetMs":6000}),
            )
            .run(async {
                let primed = match &observation {
                    Some(observation) => {
                        self.transport.prime_from(remote, observation.local_addr)?
                    }
                    None => self.transport.prime(remote)?,
                };
                use futures_util::StreamExt;
                let mut readiness = primed.handshake_changes();
                let mut paths = connection.path_events();
                let mut opened_path = false;
                let mut authorization = gate.path_qualification(connection).map(|p| p.updates());
                if let Some(active) = &mut active {
                    active.circuit = Some(primed);
                } else {
                    circuit = Some(primed);
                }
                let _ = writeln!(
                    std::io::stderr(),
                    "TCP_PUNCH_START stable_id={} peer={} remote={remote}",
                    connection.stable_id(),
                    connection.remote_id()
                );
                let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                log.phase(
                    "path-open",
                    json!({"routeKind":"tcp","dialing":connection.side().is_client()}),
                )
                .run(async {
                    loop {
                        check()?;
                        if !generation.is_current()
                            || connection.is_closed()
                            || if has_physical
                                && active
                                    .as_ref()
                                    .and_then(|active| active.circuit.as_ref())
                                    .or(circuit.as_ref())
                                    .is_some_and(|circuit| circuit.handshake_ready())
                            {
                                !observation.as_ref().is_some_and(|result| {
                                    active
                                        .as_ref()
                                        .and_then(|active| active.circuit.as_ref())
                                        .or(circuit.as_ref())
                                        .is_some_and(|circuit| {
                                            circuit.binding_is_live(result.local_addr)
                                        })
                                })
                            } else {
                                !observation.as_ref().is_some_and(|result| result.is_fresh())
                            }
                        {
                            return Err(io::Error::other(
                                "TCP observation invalidated during punching",
                            ));
                        }
                        if connection.side().is_client() && !opened_path {
                            let opened = if let Some(active) = &mut active {
                                if active.opened.is_none() {
                                    connection
                                        .open_data_transport_candidate(active.route.clone())
                                        .await
                                        .map(|path| active.opened = path)
                                } else {
                                    Ok(())
                                }
                            } else {
                                connection.open_control_path(route.clone()).await
                            };
                            match opened {
                                Ok(()) => opened_path = true,
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                                Err(error) => return Err(error),
                            }
                        }
                        let handshake_ready = active
                            .as_ref()
                            .and_then(|active| active.circuit.as_ref())
                            .or(circuit.as_ref())
                            .is_some_and(|circuit| circuit.handshake_ready());
                        if handshake_ready && !physical_finished {
                            if let Some(permit) = &acquired_physical {
                                permit.finish();
                            }
                            if let Some(permit) = &caller_physical {
                                permit.finish();
                            }
                            physical_finished = true;
                            let _ = writeln!(
                                std::io::stderr(),
                                "TCP_PHYSICAL_RELEASED stable_id={} source={} remote={remote}",
                                connection.stable_id(),
                                observation.as_ref().expect("TCP observation").local_addr
                            );
                        }
                        if handshake_ready && connection.paths().iter().any(
                    |path| matches!(path.remote_addr(),TransportAddr::Custom(addr) if addr==&route),
                ) {
                    let _ = writeln!(std::io::stderr(),
                        "TCP_PUNCH_VALIDATED stable_id={} peer={}",
                        connection.stable_id(),
                        connection.remote_id()
                    );
                    return Ok(());
                }
                        if tokio::time::Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "TCP punching path validation timed out",
                            ));
                        }
                        tokio::select! {
                            _ = tokio::time::sleep_until(deadline) => {}
                            _ = connection.closed() => return Err(io::ErrorKind::NotConnected.into()),
                            _ = exchange_control.closed() => return Err(io::ErrorKind::NotConnected.into()),
                            _ = exclusions.updated() => return Err(io::ErrorKind::Interrupted.into()),
                            _ = connection.wait_network_generation_change(&generation) => {}
                            _ = readiness.changed() => {}
                            event = paths.next() => {
                                if event.is_none() {
                                    return Err(io::ErrorKind::NotConnected.into());
                                }
                            }
                            _ = async {
                                if let Some(updates) = &mut authorization {
                                    let _ = updates.updated().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {}
                            // WouldBlock has no readiness edge for path-ID credit.
                            _ = tokio::time::sleep(Duration::from_millis(50)),
                                if connection.side().is_client() && !opened_path => {}
                        }
                    }
                })
                .await
            })
            .await;
        // A unilateral validation cannot release business while its peer is
        // entering fallback. Both endpoints commit the same phase result.
        let format = if matches!(preparation, Preparation::Fused { .. }) {
            ControlMessageFormat::Fixed { length: 1 }
        } else {
            ControlMessageFormat::EndTerminated { maximum: 1 }
        };
        if let Err(err) = exchange
            .send_message(format, &[u8::from(validation.is_ok())])
            .await
        {
            return TcpExchangeOutcome::UnsynchronizedFailure(err);
        }
        let peer_validated = match exchange.recv_message(format).await {
            Ok(bytes) => bytes,
            Err(err) => return TcpExchangeOutcome::UnsynchronizedFailure(err),
        };
        if peer_validated.len() != 1 || peer_validated[0] > 1 {
            return TcpExchangeOutcome::UnsynchronizedFailure(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid TCP validation status",
            ));
        }
        if let Err(error) = validation {
            if initial {
                let _ = connection.retire_control_path(route).await;
            }
            if finish_on_unavailable && matches!(preparation, Preparation::Fused { .. }) {
                let _ = exchange.finish_send().await;
            }
            return TcpExchangeOutcome::SynchronizedFailure(error);
        }
        if peer_validated[0] == 0 {
            if initial {
                let _ = connection.retire_control_path(route).await;
            }
            if finish_on_unavailable && matches!(preparation, Preparation::Fused { .. }) {
                let _ = exchange.finish_send().await;
            }
            return TcpExchangeOutcome::SynchronizedFailure(io::Error::other(
                "TCP path unavailable at a peer",
            ));
        }
        if !generation.is_current()
            || connection.is_closed()
            || virtual_network_exclusion_epoch() != exclusion_epoch
            || if has_physical {
                !active
                    .as_ref()
                    .and_then(|active| active.circuit.as_ref())
                    .or(circuit.as_ref())
                    .is_some_and(|circuit| {
                        observation
                            .as_ref()
                            .is_some_and(|result| circuit.binding_is_live(result.local_addr))
                    })
            } else {
                !observation.as_ref().is_some_and(|result| result.is_fresh())
            }
        {
            if initial {
                let _ = connection.retire_control_path(route).await;
            }
            return TcpExchangeOutcome::UnsynchronizedFailure(io::Error::other(
                "TCP observation invalidated before release",
            ));
        }
        TcpExchangeOutcome::Prepared(PreparedTcpPath {
            punch: self.clone(),
            claim,
            circuit,
            active,
            observation: observation.expect("validated retained TCP observation"),
            generation,
            exclusion_epoch,
            route,
            original: connection.weak_handle(),
            connection_id: connection.stable_id(),
            physical_complete: has_physical,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn route_families_selects_actual_route_address_families() {
        let v4 = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 10), 4000));
        let v6 = SocketAddr::from(("2001:db8::1".parse::<Ipv6Addr>().unwrap(), 4000));
        assert_eq!(route_families(&[v4]), vec![false]);
        assert_eq!(route_families(&[v6]), vec![true]);
        assert_eq!(route_families(&[v6, v4]), vec![false, true]);
        assert!(route_families(&[]).is_empty());
    }

    #[test]
    fn alternate_family_and_error_classification_support_dual_stack_fallback() {
        assert_eq!(
            alternate_family(ObservationFamily::Ipv4),
            ObservationFamily::Ipv6
        );
        assert_eq!(
            alternate_family(ObservationFamily::Ipv6),
            ObservationFamily::Ipv4
        );
        assert!(is_fatal_tcp_family_error(&io::Error::new(
            io::ErrorKind::InvalidData,
            "bad frame",
        )));
        assert!(is_fatal_tcp_family_error(&io::Error::new(
            io::ErrorKind::BrokenPipe,
            "closed",
        )));
        assert!(is_fatal_tcp_family_error(&io::Error::new(
            io::ErrorKind::Interrupted,
            "network generation changed mid-exchange",
        )));
        assert!(!is_fatal_tcp_family_error(&io::Error::other(
            "TCP observation unavailable at a peer",
        )));
        assert!(!is_fatal_tcp_family_error(&io::Error::new(
            io::ErrorKind::TimedOut,
            "validation timed out",
        )));
    }

    #[test]
    fn fused_family_negotiation_is_symmetric_and_respects_stream_family_isolation() {
        let dual_v4 = encode_fused_family_bits(true, true, ObservationFamily::Ipv4);
        let dual_v6 = encode_fused_family_bits(true, true, ObservationFamily::Ipv6);
        let v4_only = encode_fused_family_bits(true, false, ObservationFamily::Ipv4);
        let v6_only = encode_fused_family_bits(false, true, ObservationFamily::Ipv6);

        // Dual-stack vs IPv6-only aligns symmetrically on IPv6 only (no MIOTCP01/MIOTCP02 mismatch).
        assert_eq!(
            negotiate_fused_families(dual_v4, v6_only, false),
            vec![ObservationFamily::Ipv6]
        );
        assert_eq!(
            negotiate_fused_families(v6_only, dual_v4, false),
            vec![ObservationFamily::Ipv6]
        );
        // Dual-stack vs IPv4-only aligns symmetrically on IPv4 only.
        assert_eq!(
            negotiate_fused_families(dual_v6, v4_only, false),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(
            negotiate_fused_families(v4_only, dual_v6, false),
            vec![ObservationFamily::Ipv4]
        );
        // Disjoint single-stack peers negotiate empty instead of deadlocking.
        assert!(negotiate_fused_families(v4_only, v6_only, false).is_empty());
        assert!(negotiate_fused_families(v6_only, v4_only, false).is_empty());
        // Per-family StreamKind::DirectTraversal (both IPv4) or DirectTraversalIpv6 (both IPv6)
        // stays strictly on that single family.
        assert_eq!(
            negotiate_fused_families(dual_v4, dual_v4, false),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(
            negotiate_fused_families(dual_v6, dual_v6, false),
            vec![ObservationFamily::Ipv6]
        );
        // Asymmetric dual-stack primaries align deterministically across both sides.
        assert_eq!(
            negotiate_fused_families(dual_v4, dual_v6, false),
            vec![ObservationFamily::Ipv4, ObservationFamily::Ipv6]
        );
        assert_eq!(
            negotiate_fused_families(dual_v6, dual_v4, false),
            vec![ObservationFamily::Ipv4, ObservationFamily::Ipv6]
        );
        // Admission (bootstrap) always runs a single family per tagged stream.
        assert_eq!(
            negotiate_fused_families(dual_v4, dual_v6, true),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(
            negotiate_fused_families(dual_v6, dual_v6, true),
            vec![ObservationFamily::Ipv6]
        );
    }

    #[test]
    fn initial_claim_skips_when_family_listener_or_punching_is_absent() {
        assert!(should_claim_initial(true, true, true));
        assert!(!should_claim_initial(true, true, false));
        assert!(!should_claim_initial(true, false, true));
        assert!(!should_claim_initial(false, true, true));
    }
}

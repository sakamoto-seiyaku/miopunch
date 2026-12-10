//! UDP traversal for a restricted control connection and its original data handoff.
mod upgrade;
pub use upgrade::UdpUpgrade;

use super::{NatConnector, UdpPolicy};
use crate::{
    admission_gate::AdmissionGate,
    control_session::ControlSession,
    nat_mapping::{NodeRoundBudget, RoundPermit},
    nat_punch::{self, Attempt, ExecutionStatus, MappingSnapshot},
    nat_selector::Analyzer,
    network_maintenance::MaintenancePolicy,
    session_maintenance::{LocalNatBudgetError, MaintenanceDeferral},
};
use iroh::{
    RelayMap, Watcher as _,
    endpoint::{ControlMessageFormat, ObservationFamily, ObservationValidity, UdpObservation},
};
use std::{
    collections::HashSet,
    io::{self, Write},
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::time::Instant as TokioInstant;

async fn wait_for_invalidation(check: impl Fn() -> io::Result<()>) -> io::Error {
    loop {
        if let Err(error) = check() {
            return error;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn upgrade_deadline_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "unified caller deadline exceeded")
}

fn upgrade_cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "UDP upgrade canceled")
}

fn family_label(family: ObservationFamily) -> &'static str {
    match family {
        ObservationFamily::Ipv4 => "ipv4",
        ObservationFamily::Ipv6 => "ipv6",
    }
}

fn family_from_addrs<'a>(addrs: impl IntoIterator<Item = &'a SocketAddr>) -> ObservationFamily {
    if addrs.into_iter().any(|addr| addr.is_ipv6()) {
        ObservationFamily::Ipv6
    } else {
        ObservationFamily::Ipv4
    }
}

pub(super) fn attempt_family(attempt: &Attempt) -> ObservationFamily {
    let winner = attempt.local_winner().map(|binding| binding.local_addr);
    let remote = attempt.remote_target();
    family_from_addrs(
        remote
            .iter()
            .chain(winner.iter())
            .chain(attempt.mapped_candidates().iter())
            .chain(attempt.assisted_candidates().iter()),
    )
}

const UDP_FAMILY_BIT_V4: u8 = 1 << 0;
const UDP_FAMILY_BIT_V6: u8 = 1 << 1;
const UDP_FAMILY_MASK_VALID: u8 = UDP_FAMILY_BIT_V4 | UDP_FAMILY_BIT_V6;

fn encode_udp_family_bits(families: &[ObservationFamily]) -> u8 {
    let mut bits = 0u8;
    for family in families {
        match family {
            ObservationFamily::Ipv4 => bits |= UDP_FAMILY_BIT_V4,
            ObservationFamily::Ipv6 => bits |= UDP_FAMILY_BIT_V6,
        }
    }
    bits
}

fn negotiate_udp_families(local_bits: u8, peer_bits: u8) -> Vec<ObservationFamily> {
    let common = local_bits & peer_bits;
    let mut families = Vec::with_capacity(2);
    if (common & UDP_FAMILY_BIT_V4) != 0 {
        families.push(ObservationFamily::Ipv4);
    }
    if (common & UDP_FAMILY_BIT_V6) != 0 {
        families.push(ObservationFamily::Ipv6);
    }
    families
}

fn is_fatal_enhanced_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Interrupted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

fn build_enhanced_schedule_steps(
    families: &[ObservationFamily],
    rounds: u8,
) -> Vec<(u8, ObservationFamily)> {
    let mut steps = Vec::with_capacity(usize::from(rounds) * families.len());
    for round in 0..rounds {
        for &family in families {
            steps.push((round + 1, family));
        }
    }
    steps
}

fn should_continue_enhanced_schedule(
    error: &io::Error,
    step_index: usize,
    total_steps: usize,
) -> bool {
    !is_fatal_enhanced_error(error) && step_index + 1 < total_steps
}

fn filter_local_candidates_for_family(
    bound_addrs: &[SocketAddr],
    interfaces: &iroh::address_scope::InterfaceState,
    reflected: &[SocketAddr],
    family: ObservationFamily,
) -> Vec<SocketAddr> {
    let reflected_set: HashSet<SocketAddr> = reflected
        .iter()
        .map(|addr| SocketAddr::new(addr.ip().to_canonical(), addr.port()))
        .collect();
    let ordered_ips = interfaces.ordered_local_ips();
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for addr in bound_addrs
        .iter()
        .copied()
        .filter(|addr| family.matches(*addr) && addr.port() != 0)
    {
        if addr.ip().is_unspecified() {
            for ip in ordered_ips.iter().copied().filter(|ip| {
                ip.is_ipv6() == (family == ObservationFamily::Ipv6)
                    && iroh::address_scope::is_advertisable_ip(*ip)
            }) {
                let candidate = SocketAddr::new(ip.to_canonical(), addr.port());
                if !reflected_set.contains(&candidate) && seen.insert(candidate) {
                    candidates.push(candidate);
                }
            }
        } else if iroh::address_scope::is_advertisable_ip(addr.ip()) {
            let candidate = SocketAddr::new(addr.ip().to_canonical(), addr.port());
            if !reflected_set.contains(&candidate) && seen.insert(candidate) {
                candidates.push(candidate);
            }
        }
    }
    iroh::address_scope::sort_socket_addrs_by_scope(&mut candidates, Some(interfaces), None);
    candidates
}

fn available_families_from_addrs(
    bound_addrs: &[SocketAddr],
    observed_addrs: &[SocketAddr],
) -> Vec<ObservationFamily> {
    let mut has_v4 = false;
    let mut has_v6 = false;
    for addr in bound_addrs.iter().chain(observed_addrs.iter()) {
        if addr.port() == 0 {
            continue;
        }
        if addr.is_ipv4() {
            has_v4 = true;
        } else {
            has_v6 = true;
        }
    }
    let mut families = Vec::with_capacity(2);
    if has_v4 {
        families.push(ObservationFamily::Ipv4);
    }
    if has_v6 {
        families.push(ObservationFamily::Ipv6);
    }
    if families.is_empty() {
        families.push(ObservationFamily::Ipv4);
    }
    families
}

struct FamilyRoundState {
    analyzer: Arc<Mutex<Analyzer>>,
    budget: NodeRoundBudget,
}

impl FamilyRoundState {
    fn new(observation_limit: usize, peer_datagrams: usize) -> Self {
        Self {
            analyzer: Arc::new(Mutex::new(Analyzer::new(Instant::now()))),
            budget: NodeRoundBudget::new(observation_limit, peer_datagrams),
        }
    }
}

/// Learning and enhanced-round admission are shared by every control endpoint on the node,
/// partitioned independently per address family (IPv4 / IPv6).
pub(crate) struct RoundState {
    ipv4: FamilyRoundState,
    ipv6: FamilyRoundState,
}

impl RoundState {
    fn new(observation_limit: usize, peer_datagrams: usize) -> Self {
        let ipv4 = FamilyRoundState::new(observation_limit, peer_datagrams);
        let ipv6 = FamilyRoundState::new(observation_limit, peer_datagrams);
        Self { ipv4, ipv6 }
    }

    fn for_family(&self, family: ObservationFamily) -> &FamilyRoundState {
        match family {
            ObservationFamily::Ipv4 => &self.ipv4,
            ObservationFamily::Ipv6 => &self.ipv6,
        }
    }

    pub(crate) fn analyzer_for(&self, family: ObservationFamily) -> &Arc<Mutex<Analyzer>> {
        &self.for_family(family).analyzer
    }

    pub(crate) fn budget_for(&self, family: ObservationFamily) -> &NodeRoundBudget {
        &self.for_family(family).budget
    }

    fn waiting_until_for(
        &self,
        family: ObservationFamily,
        now: n0_future::time::Instant,
    ) -> Option<n0_future::time::Instant> {
        self.for_family(family).budget.waiting_until(now)
    }

    fn waiting_until(&self, now: n0_future::time::Instant) -> Option<n0_future::time::Instant> {
        self.waiting_until_for(ObservationFamily::Ipv4, now)
            .into_iter()
            .chain(self.waiting_until_for(ObservationFamily::Ipv6, now))
            .min()
    }
}

/// Executes the control-session wire protocol. A direct path needs no enhanced-round state.
#[derive(Clone)]
pub struct ControlUdpTraversal {
    config: Arc<NatConnector>,
    rounds: Arc<OnceLock<RoundState>>,
}

#[derive(Debug)]
pub(crate) enum PreparedUdpPath {
    Direct(crate::nat_direct::DirectPath),
    Punching(Attempt),
}

struct ExecutingAttempt<'a> {
    attempt: &'a mut Attempt,
    completed: bool,
}

struct RoundObservers {
    qad: Option<RelayMap>,
    stun: Vec<iroh::RelayUrl>,
}

impl RoundObservers {
    fn cost(&self) -> usize {
        self.qad.as_ref().map_or(0, RelayMap::len) + self.stun.len()
    }
}

impl Drop for ExecutingAttempt<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.attempt.finish_failure();
        }
    }
}

impl ControlUdpTraversal {
    /// Standalone owner for a probe. Clones share its permit ledger and learning.
    pub fn new(observers: Option<RelayMap>, policy: UdpPolicy) -> Self {
        Self::for_node(
            Arc::new(NatConnector::new(observers, policy)),
            Arc::default(),
        )
    }

    pub(crate) fn for_node(config: Arc<NatConnector>, rounds: Arc<OnceLock<RoundState>>) -> Self {
        Self { config, rounds }
    }

    pub fn config(&self) -> &NatConnector {
        &self.config
    }

    pub fn with_maintenance_policy(mut self, policy: &MaintenancePolicy) -> io::Result<Self> {
        policy.validate()?;
        Arc::make_mut(&mut self.config).round_interval = super::round_interval(policy);
        Ok(self)
    }

    fn rounds(&self) -> &RoundState {
        self.rounds.get_or_init(|| {
            RoundState::new(self.config.observation_limit, self.config.peer_datagrams)
        })
    }

    pub(crate) fn round_wait_until(
        &self,
        now: n0_future::time::Instant,
    ) -> Option<n0_future::time::Instant> {
        self.rounds.get()?.waiting_until(now)
    }

    pub(crate) fn round_wait_until_for(
        &self,
        family: ObservationFamily,
        now: n0_future::time::Instant,
    ) -> Option<n0_future::time::Instant> {
        self.rounds.get()?.waiting_until_for(family, now)
    }

    fn available_families(control: &ControlSession) -> Vec<ObservationFamily> {
        let bound_addrs: Vec<SocketAddr> = control.endpoint().addr().ip_addrs().copied().collect();
        let observed = control.endpoint().udp_observation().get();
        let observed_addrs: &[SocketAddr] = match &observed {
            UdpObservation::Fresh { addresses, .. } if observed.is_fresh() => addresses,
            _ => &[],
        };
        available_families_from_addrs(&bound_addrs, observed_addrs)
    }

    fn local_candidates_for_family(
        endpoint: &iroh::endpoint::ControlHandle,
        family: ObservationFamily,
    ) -> Vec<SocketAddr> {
        if family == ObservationFamily::Ipv4 {
            return endpoint.udp_local_ipv4_candidates();
        }
        let bound_addrs: Vec<SocketAddr> = endpoint.addr().ip_addrs().copied().collect();
        let interfaces = endpoint.interfaces_state();
        let observed = endpoint.udp_observation().get();
        let reflected: &[SocketAddr] = match &observed {
            UdpObservation::Fresh { addresses, .. } => addresses,
            _ => &[],
        };
        filter_local_candidates_for_family(&bound_addrs, &interfaces, reflected, family)
    }

    fn check(&self, control: &ControlSession, gate: &AdmissionGate) -> io::Result<()> {
        if !self.config.udp_enabled() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "UDP resource disabled",
            ));
        }
        if !control.may_upgrade_member_path(gate) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "member path upgrade denied",
            ));
        }
        Ok(())
    }

    async fn guard<T>(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        operation: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let scope = control.nat_learning_scope(gate);
        let generation = control.endpoint().udp_network_generation();
        let check = || {
            self.check(control, gate)?;
            if !generation.is_current()
                || control.nat_learning_scope(gate) != scope
                || control.is_closed()
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "NAT connection scope changed",
                ));
            }
            Ok(())
        };
        check()?;
        tokio::select! {
            result = operation => { let value = result?; check()?; Ok(value) },
            error = wait_for_invalidation(check) => Err(error),
        }
    }

    async fn within_round<T>(
        &self,
        control: &ControlSession,
        deadline: TokioInstant,
        operation: impl std::future::Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let cancellation = control.exchange_control().attempt_cancellation();
        let cancelled = async {
            match cancellation {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = cancelled => Err(upgrade_cancelled_error()),
            _ = tokio::time::sleep_until(deadline) => Err(upgrade_deadline_error()),
            result = operation => result,
        }
    }

    fn round_observers(&self, control: &ControlSession) -> RoundObservers {
        let allowed = |url: &iroh::RelayUrl| control.endpoint().allows_udp_observation(url);
        let qad = self
            .config
            .observers
            .as_ref()
            .map(|map| {
                RelayMap::from_iter(
                    map.relays::<Vec<_>>()
                        .into_iter()
                        .filter(|relay| allowed(&relay.url)),
                )
            })
            .filter(|map| !map.is_empty());
        let stun = self
            .config
            .stun_observers
            .iter()
            .filter(|url| allowed(url))
            .cloned()
            .collect();
        RoundObservers { qad, stun }
    }

    fn check_round(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        permit: &RoundPermit,
    ) -> io::Result<()> {
        self.check(control, gate)?;
        permit.check_generation(&control.endpoint().udp_network_generation())
    }

    fn acquire_round(
        &self,
        control: &ControlSession,
        family: ObservationFamily,
        generation: ObservationValidity,
        deadline: TokioInstant,
        observation_cost: usize,
    ) -> io::Result<RoundPermit> {
        let now = TokioInstant::now();
        let result = if self.config.max_rounds == 0 {
            Err(LocalNatBudgetError::Rounds.into())
        } else {
            self.rounds().budget_for(family).acquire(
                generation,
                TokioInstant::now,
                deadline,
                self.config.round_interval,
                observation_cost,
            )
        };
        let (status, next_due) = match &result {
            Ok(permit) => ("reserved", Some(permit.next_due)),
            Err(error) => match MaintenanceDeferral::from_error(error) {
                Some(MaintenanceDeferral::LocalBudget { next_due }) => {
                    ("deferred", Some(*next_due))
                }
                _ => ("denied", None),
            },
        };
        control.diagnostic().event(
            "probe-budget",
            status,
            serde_json::json!({
                "resource":"enhanced_round",
                "family":family_label(family),
                "observationRequested":observation_cost,
                "observationReserved":result.as_ref().ok().map(|permit|permit.observations),
                "peerLimit":self.config.peer_datagrams,
                "occupied":self.rounds.get().is_some_and(|state| state.budget_for(family).is_occupied()),
                "nextDueInMs":next_due.map(|due|due.saturating_duration_since(now).as_millis())
            }),
        );
        result
    }

    /// Acquire fresh mapping evidence only after current admission.
    pub async fn observe(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
    ) -> io::Result<MappingSnapshot> {
        self.observe_for_family(control, gate, ObservationFamily::Ipv4)
            .await
    }

    /// Acquire fresh mapping evidence for a specific physical address family.
    pub async fn observe_for_family(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
    ) -> io::Result<MappingSnapshot> {
        self.check(control, gate)?;
        let generation = control.endpoint().udp_network_generation();
        let deadline =
            crate::connection_budget::deadline(control.exchange_control().caller_deadline());
        let observers = self.round_observers(control);
        let permit =
            self.acquire_round(control, family, generation, deadline, observers.cost())?;
        let snapshot = self
            .within_round(
                control,
                deadline,
                self.guard(
                    control,
                    gate,
                    self.observe_round(control, gate, family, &permit, observers),
                ),
            )
            .await?;
        Ok(snapshot.with_round(permit))
    }

    async fn observe_round(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
        permit: &RoundPermit,
        observers: RoundObservers,
    ) -> io::Result<MappingSnapshot> {
        let log = control.diagnostic();
        let endpoint = control.endpoint();
        let existing_mapping = || {
            let phase = log.phase(
                "observation",
                serde_json::json!({"method":"existing_mapping","family":family_label(family)}),
            );
            let observation = endpoint.udp_observation().get();
            let result = MappingSnapshot::fallback_generation_for_family(
                endpoint.udp_network_generation(),
                observation,
                family,
            );
            phase.finish(if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            });
            result
        };
        self.check_round(control, gate, permit)?;
        let none = RelayMap::empty();
        let phase = log.phase(
            "observation",
            serde_json::json!({"method":"mixed","family":family_label(family)}),
        );
        match endpoint
            .observe_udp_mapping_round_for_family_until(
                observers.qad.as_ref().unwrap_or(&none),
                &observers.stun,
                family,
                permit.deadline,
            )
            .await
        {
            Ok(sequence) => {
                self.check_round(control, gate, permit)?;
                let samples = sequence.samples.len();
                let stun_samples = sequence
                    .samples
                    .iter()
                    .filter(|sample| sample.observer.starts_with("stun://"))
                    .count();
                let snapshot =
                    Self::mapping_snapshot(sequence, MappingSnapshot::from_observation_round);
                phase.finish_with(
                    if snapshot.is_ok() {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    serde_json::json!({"samples": samples, "stunSamples": stun_samples,
                        "qadSamples": samples - stun_samples}),
                );
                return self.finish_observation(control, gate, family, snapshot?);
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                phase.finish("skipped");
                if family == ObservationFamily::Ipv6 {
                    self.check_round(control, gate, permit)?;
                    return self.finish_observation(control, gate, family, existing_mapping()?);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
                ) =>
            {
                phase.finish("failed");
                return Err(error);
            }
            Err(_) => {
                phase.finish("unavailable");
                self.check_round(control, gate, permit)?;
                return self.finish_observation(control, gate, family, existing_mapping()?);
            }
        }
        let qad = if let Some(observers) = observers.qad.as_ref().filter(|map| map.len() >= 2) {
            log.event(
                "probe-budget",
                "consumed",
                serde_json::json!({
                    "resource":"qad_observation","family":family_label(family),"requested":observers.len(),
                }),
            );
            let phase = log.phase(
                "observation",
                serde_json::json!({"method":"qad","family":family_label(family)}),
            );
            match endpoint.observe_udp_mapping_sequence(observers).await {
                Ok(sequence) => {
                    let samples = sequence.samples.len();
                    let snapshot = Self::mapping_snapshot(sequence, MappingSnapshot::from_sequence);
                    phase.finish_with(
                        if snapshot.is_ok() {
                            "succeeded"
                        } else {
                            "failed"
                        },
                        serde_json::json!({"samples":samples}),
                    );
                    snapshot.ok()
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    phase.finish("failed");
                    return Err(error);
                }
                Err(error) => {
                    phase.finish("failed");
                    let _ = writeln!(
                        std::io::stderr(),
                        "QAD_SEQUENCE_UNAVAILABLE error_kind={:?}",
                        error.kind()
                    );
                    None
                }
            }
        } else {
            None
        };
        self.check_round(control, gate, permit)?;
        let snapshot = if let Some(snapshot) = qad {
            snapshot
        } else if !observers.stun.is_empty() {
            log.event(
                "probe-budget",
                "consumed",
                serde_json::json!({
                    "resource":"stun_observation","family":family_label(family),"requested":observers.stun.len(),
                }),
            );
            let phase = log.phase(
                "observation",
                serde_json::json!({"method":"stun","family":family_label(family)}),
            );
            match endpoint
                .observe_udp_stun_mapping_sequence(&observers.stun)
                .await
            {
                Ok(sequence) => {
                    let samples = sequence.samples.len();
                    let snapshot = Self::mapping_snapshot(sequence, MappingSnapshot::from_sequence);
                    phase.finish_with(
                        if snapshot.is_ok() {
                            "succeeded"
                        } else {
                            "failed"
                        },
                        serde_json::json!({"samples":samples}),
                    );
                    snapshot?
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    phase.finish("failed");
                    return Err(error);
                }
                Err(error) => {
                    phase.finish("failed");
                    let _ = writeln!(
                        std::io::stderr(),
                        "STUN_SEQUENCE_UNAVAILABLE error_kind={:?}",
                        error.kind()
                    );
                    existing_mapping()?
                }
            }
        } else {
            existing_mapping()?
        };
        self.finish_observation(control, gate, family, snapshot)
    }

    fn finish_observation(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
        snapshot: MappingSnapshot,
    ) -> io::Result<MappingSnapshot> {
        let assisted = Self::local_candidates_for_family(control.endpoint(), family);
        let snapshot = snapshot.with_assisted(assisted)?;
        self.check(control, gate)?;
        let _ = writeln!(
            std::io::stderr(),
            "LEGACY_FEATURE family={} feature={:?} socket_generation_current={}",
            family_label(family),
            snapshot.feature(),
            snapshot.is_current()
        );
        Ok(snapshot)
    }

    fn mapping_snapshot(
        sequence: iroh::endpoint::UdpMappingSequence,
        snapshot: impl FnOnce(iroh::endpoint::UdpMappingSequence) -> io::Result<MappingSnapshot>,
    ) -> io::Result<MappingSnapshot> {
        let snapshot = snapshot(sequence.clone())?;
        for (index, sample) in sequence.samples.iter().enumerate() {
            let _ = writeln!(
                std::io::stderr(),
                "LEGACY_SAMPLE order={index} destination={} mapped={} observer={}",
                sample.destination,
                sample.mapped,
                sample.observer
            );
        }
        Ok(snapshot)
    }

    /// Exactly one Analyze and protected plan exchange for this fresh round.
    pub async fn prepare(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
    ) -> io::Result<Attempt> {
        self.prepare_for_family(control, gate, ObservationFamily::Ipv4)
            .await
    }

    /// Prepare a fresh enhanced round for a specific physical address family.
    pub async fn prepare_for_family(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
    ) -> io::Result<Attempt> {
        self.prepare_round(
            control,
            gate,
            family,
            crate::connection_budget::deadline(control.exchange_control().caller_deadline()),
        )
        .await
    }

    async fn prepare_round(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
        deadline: TokioInstant,
    ) -> io::Result<Attempt> {
        self.check(control, gate)?;
        let generation = control.endpoint().udp_network_generation();
        let observers = self.round_observers(control);
        let permit =
            self.acquire_round(control, family, generation, deadline, observers.cost());
        let permit = self
            .settle_round_admission(control, gate, deadline, permit)
            .await?;
        let operation = async {
            self.check_round(control, gate, &permit)?;
            let agreement = control
                .diagnostic()
                .phase("punch-round-agreement", serde_json::Value::Null)
                .run(nat_punch::begin_round(control, gate, true))
                .await?;
            let snapshot = self
                .observe_round(control, gate, family, &permit, observers)
                .await?;
            self.coordinate_round(control, gate, family, &snapshot, agreement, permit)
                .await
        };
        self.within_round(control, deadline, self.guard(control, gate, operation))
            .await
    }

    async fn settle_round_admission(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        deadline: TokioInstant,
        result: io::Result<RoundPermit>,
    ) -> io::Result<RoundPermit> {
        let error = match result {
            Ok(permit) => return Ok(permit),
            Err(error) => error,
        };
        if MaintenanceDeferral::from_error(&error).is_some()
            || LocalNatBudgetError::is_local_limit(&error)
        {
            let notice = nat_punch::begin_round(control, gate, false);
            if let Err(protocol) = self
                .within_round(control, deadline, self.guard(control, gate, notice))
                .await
                && matches!(
                    protocol.kind(),
                    io::ErrorKind::InvalidData
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::Interrupted
                )
            {
                return Err(protocol);
            }
        }
        Err(error)
    }

    pub async fn coordinate(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        snapshot: &MappingSnapshot,
    ) -> io::Result<Attempt> {
        self.check(control, gate)?;
        let generation = control.endpoint().udp_network_generation();
        let caller =
            crate::connection_budget::deadline(control.exchange_control().caller_deadline());
        let (family, permit) = match snapshot.claim_round(
            self.rounds().budget_for(ObservationFamily::Ipv4),
            &generation,
            || self.acquire_round(control, ObservationFamily::Ipv4, generation.clone(), caller, 0),
        ) {
            Ok(permit) => (ObservationFamily::Ipv4, Ok(permit)),
            Err(v4_err) if v4_err.kind() == io::ErrorKind::InvalidInput => {
                match snapshot.claim_round(
                    self.rounds().budget_for(ObservationFamily::Ipv6),
                    &generation,
                    || {
                        self.acquire_round(
                            control,
                            ObservationFamily::Ipv6,
                            generation.clone(),
                            caller,
                            0,
                        )
                    },
                ) {
                    Ok(permit) => (ObservationFamily::Ipv6, Ok(permit)),
                    Err(_) => (ObservationFamily::Ipv4, Err(v4_err)),
                }
            }
            Err(err) => (ObservationFamily::Ipv4, Err(err)),
        };
        let mut permit = self
            .settle_round_admission(control, gate, caller, permit)
            .await?;
        permit.limit_deadline(caller.min(snapshot.expires_at()));
        let deadline = permit.deadline;
        let operation = async {
            self.check_round(control, gate, &permit)?;
            let agreement = nat_punch::begin_round(control, gate, true).await?;
            self.coordinate_round(control, gate, family, snapshot, agreement, permit)
                .await
        };
        self.within_round(control, deadline, self.guard(control, gate, operation))
            .await
    }

    pub async fn coordinate_for_family(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        snapshot: &MappingSnapshot,
        family: ObservationFamily,
    ) -> io::Result<Attempt> {
        self.check(control, gate)?;
        let generation = control.endpoint().udp_network_generation();
        let caller =
            crate::connection_budget::deadline(control.exchange_control().caller_deadline());
        let permit = snapshot.claim_round(
            self.rounds().budget_for(family),
            &generation,
            || self.acquire_round(control, family, generation.clone(), caller, 0),
        );
        let mut permit = self
            .settle_round_admission(control, gate, caller, permit)
            .await?;
        permit.limit_deadline(caller.min(snapshot.expires_at()));
        let deadline = permit.deadline;
        let operation = async {
            self.check_round(control, gate, &permit)?;
            let agreement = nat_punch::begin_round(control, gate, true).await?;
            self.coordinate_round(control, gate, family, snapshot, agreement, permit)
                .await
        };
        self.within_round(control, deadline, self.guard(control, gate, operation))
            .await
    }

    async fn coordinate_round(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        family: ObservationFamily,
        snapshot: &MappingSnapshot,
        agreement: nat_punch::RoundAgreement,
        permit: RoundPermit,
    ) -> io::Result<Attempt> {
        self.check_round(control, gate, &permit)?;
        let operation = nat_punch::coordinate_round(
            control,
            gate,
            snapshot,
            self.rounds().analyzer_for(family),
            agreement,
            permit,
        );
        let attempt = control
            .diagnostic()
            .phase("punch-plan", serde_json::Value::Null)
            .run(operation)
            .await?;
        let _ = writeln!(
            std::io::stderr(),
            "LEGACY_SELECTED mode={} index={} c={:?} v={:?} scores_before={:?} round={} stable_id={} execution={:?} fallback={}",
            attempt.plan().id.mode,
            attempt.plan().id.index,
            attempt.plan().c,
            attempt.plan().v,
            attempt.plan().scores_before,
            attempt.round().encoded(),
            control.stable_id(),
            attempt.execution_status(),
            attempt.plan().fallback
        );
        let _ = writeln!(
            std::io::stderr(),
            "LEGACY_CANDIDATES round={} stable_id={} assisted={:?} mapped={:?}",
            attempt.round().encoded(),
            control.stable_id(),
            attempt.assisted_candidates(),
            attempt.mapped_candidates()
        );
        Ok(attempt)
    }

    /// Execute the entire selected plan and validate its original physical path.
    pub async fn execute(
        &self,
        attempt: &mut Attempt,
        control: &ControlSession,
        gate: &AdmissionGate,
    ) -> io::Result<()> {
        attempt.check_execution(control)?;
        let primary_family = attempt_family(attempt);
        let other_family = match primary_family {
            ObservationFamily::Ipv4 => ObservationFamily::Ipv6,
            ObservationFamily::Ipv6 => ObservationFamily::Ipv4,
        };
        let mut permit = match attempt.take_round(self.rounds().budget_for(primary_family)) {
            Ok(permit) => permit,
            Err(primary_err) if primary_err.kind() == io::ErrorKind::InvalidInput => attempt
                .take_round(self.rounds().budget_for(other_family))
                .map_err(|_| primary_err)?,
            Err(err) => return Err(err),
        };
        let mut execution = ExecutingAttempt {
            attempt,
            completed: false,
        };
        let deadline = permit.deadline.min(crate::connection_budget::deadline(
            control.exchange_control().caller_deadline(),
        ));
        let operation = self.execute_round(execution.attempt, control, gate, &mut permit);
        let result = self.within_round(control, deadline, operation).await;
        execution.completed = result.is_ok();
        result
    }

    async fn execute_round(
        &self,
        attempt: &mut Attempt,
        control: &ControlSession,
        gate: &AdmissionGate,
        permit: &mut RoundPermit,
    ) -> io::Result<()> {
        self.check_round(control, gate, permit)?;
        permit.resume()?;
        let log = control.diagnostic();
        let bound = attempt.peer_datagram_bound();
        let allowance = permit.reserve_peer_plan(bound)?;
        log.event(
            "probe-budget",
            "reserved",
            serde_json::json!({"resource":"punch_datagrams","requested":bound,"remaining":permit.peer_remaining()}),
        );
        let enabled = || self.check(control, gate);
        let phase = log.phase("punch", serde_json::json!({"datagramLimit":bound}));
        let result = async {
            let status = attempt
                .execute_checked(control, gate, &allowance, permit.deadline, &enabled)
                .await?;
            if status != ExecutionStatus::CompleteExecution {
                return Err(io::Error::other(format!("NAT plan {status:?}")));
            }
            Ok(())
        }
        .await;
        phase.finish_with(
            if result.is_ok() { "succeeded" } else { "failed" },
            serde_json::json!({"errorKind":result.as_ref().err().map(|error| format!("{:?}", error.kind()))}),
        );
        result?;
        self.check(control, gate)?;
        log.phase("punch-handoff", serde_json::Value::Null)
            .run(self.guard(control, gate, attempt.prepare_data_path(control, gate)))
            .await?;
        self.check(control, gate)
    }

    /// Retain a prepared path inside typed admission, without returning business.
    pub(crate) async fn retain_prepared_path(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        mut prepared: PreparedUdpPath,
        pending_admission: bool,
    ) -> io::Result<()> {
        let mut cancellation = pending_admission.then(|| control.cancellation_guard());
        self.guard(control, gate, async {
            match &prepared {
                PreparedUdpPath::Direct(path) => path.check(control, gate)?,
                PreparedUdpPath::Punching(attempt) => attempt.verify_winner_path(control, gate)?,
            }
            if pending_admission {
                control.commit_control_path().await?;
            }
            match &mut prepared {
                PreparedUdpPath::Direct(path) => path.check(control, gate)?,
                PreparedUdpPath::Punching(attempt) => attempt.retain_control_path(control, gate)?,
            }
            Ok(())
        })
        .await?;
        if let Some(cancellation) = &mut cancellation {
            cancellation.disarm();
        }
        Ok(())
    }

    pub(crate) async fn prepare_upgrade(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        deadline: n0_future::time::Instant,
    ) -> io::Result<PreparedUdpPath> {
        let deadline = TokioInstant::from(deadline);
        if TokioInstant::now() >= deadline {
            return Err(upgrade_deadline_error());
        }
        self.check(control, gate)?;
        let log = control.diagnostic();
        log.event(
            "probe-budget",
            if self.config.max_rounds > 0 {
                "available"
            } else {
                "denied"
            },
            serde_json::json!({"resource":"punch_rounds","limit":self.config.max_rounds}),
        );
        if self.config.max_rounds == 0 {
            return Err(LocalNatBudgetError::Rounds.into());
        }
        // Direct QUIC validation has a separate bounded maintenance envelope.
        let direct_allowed = self.config.peer_datagrams >= 64;
        log.event(
            "probe-budget",
            if direct_allowed { "reserved" } else { "denied" },
            serde_json::json!({"resource":"direct_datagrams","requested":64}),
        );
        if !direct_allowed {
            return Err(LocalNatBudgetError::Direct.into());
        }
        let enhanced_only = cfg!(feature = "nat-lab-test-hooks")
            && std::env::var("MIOPUNCH_NAT_LAB_ENHANCED_ONLY").as_deref() == Ok("1");
        let direct = if enhanced_only {
            let _ = writeln!(
                std::io::stderr(),
                "NAT_LAB_ENHANCED_ONLY stable_id={}",
                control.stable_id()
            );
            crate::nat_direct::DirectAttempt::Unavailable {
                more_candidates: false,
            }
        } else {
            self.guard(
                control,
                gate,
                crate::nat_direct::attempt(control, gate, deadline),
            )
            .await?
        };
        let more_candidates = match direct {
            crate::nat_direct::DirectAttempt::Ready(direct) => {
                direct.check(control, gate)?;
                let _ = writeln!(
                    std::io::stderr(),
                    "NAT_DIRECT_SUCCESS stable_id={} target={} punching_recommendations=0",
                    control.stable_id(),
                    direct.remote
                );
                return Ok(PreparedUdpPath::Direct(direct));
            }
            crate::nat_direct::DirectAttempt::Unavailable { more_candidates } => more_candidates,
        };
        gate.with_direct_candidates(control.endpoint(), |progress| {
            progress.active_enhanced_only = Some(!more_candidates);
        });
        self.prepare_enhanced_path(control, gate, deadline)
            .await
            .map_err(|error| {
                if more_candidates
                    && matches!(
                        MaintenanceDeferral::from_error(&error),
                        Some(MaintenanceDeferral::LocalBudget { .. })
                    )
                {
                    MaintenanceDeferral::LocalAlternatives.into()
                } else {
                    error
                }
            })
    }

    async fn negotiate_enhanced_schedule(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        deadline: TokioInstant,
    ) -> io::Result<(Vec<ObservationFamily>, u8)> {
        let local_bits = encode_udp_family_bits(&Self::available_families(control));
        let local_rounds = self.config.max_rounds;
        let format = ControlMessageFormat::EndTerminated { maximum: 2 };
        let payload = [local_bits, local_rounds];
        let exchange_fut = async {
            let received = if control.is_dialing_side() {
                let exchange = control.open_control_exchange().await?;
                exchange.send_message(format, &payload).await?;
                exchange.recv_message(format).await?
            } else {
                let exchange = control.accept_control_exchange().await?;
                let received = exchange.recv_message(format).await?;
                exchange.send_message(format, &payload).await?;
                received
            };
            if received.len() != 2
                || (received[0] & !UDP_FAMILY_MASK_VALID) != 0
                || received[1] == 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid UDP enhanced family schedule",
                ));
            }
            Ok((
                negotiate_udp_families(local_bits, received[0]),
                local_rounds.min(received[1]),
            ))
        };
        self.within_round(control, deadline, self.guard(control, gate, exchange_fut))
            .await
    }

    async fn prepare_enhanced_path(
        &self,
        control: &ControlSession,
        gate: &AdmissionGate,
        deadline: TokioInstant,
    ) -> io::Result<PreparedUdpPath> {
        let (families, rounds) = self
            .negotiate_enhanced_schedule(control, gate, deadline)
            .await?;
        let steps = build_enhanced_schedule_steps(&families, rounds);
        if steps.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no common UDP address family",
            ));
        }
        for (idx, (round_number, family)) in steps.iter().copied().enumerate() {
            let _ = writeln!(
                std::io::stderr(),
                "NAT_CONNECTION_ROUND number={} family={} stable_id={}",
                round_number,
                family_label(family),
                control.stable_id()
            );
            // Do not swallow `prepare_round` errors and advance to the next step:
            // once `begin_round(true)` succeeds inside `prepare_round`, a peer may
            // already be waiting in `coordinate_round` for `Frame::Offer`, so
            // starting another step's `Frame::Hello` would desync the shared
            // control stream.
            let mut attempt = self.prepare_round(control, gate, family, deadline).await?;
            match self.execute(&mut attempt, control, gate).await {
                Ok(()) => return Ok(PreparedUdpPath::Punching(attempt)),
                Err(error) => {
                    if !should_continue_enhanced_schedule(&error, idx, steps.len()) {
                        return Err(error);
                    }
                }
            }
        }
        Err(io::Error::other("NAT round allowance exhausted"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netwatch::interfaces::{
        Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net, State,
    };
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[tokio::test]
    async fn round_state_isolates_ipv4_and_ipv6_budgets_and_analyzers() {
        let ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_relay_transports()
            .bind()
            .await
            .unwrap();
        let generation = ep.udp_network_generation();
        let state = RoundState::new(4, 64);
        assert!(
            !Arc::ptr_eq(
                state.analyzer_for(ObservationFamily::Ipv4),
                state.analyzer_for(ObservationFamily::Ipv6),
            ),
            "IPv4 and IPv6 must hold independent analyzers"
        );

        let now = TokioInstant::now();
        let long_deadline = crate::connection_budget::deadline(Some(
            n0_future::time::Instant::now() + Duration::from_secs(180),
        ));
        let v4_permit = state
            .budget_for(ObservationFamily::Ipv4)
            .acquire(
                generation.clone(),
                || now,
                long_deadline,
                Duration::from_secs(30),
                2,
            )
            .expect("IPv4 round permit");
        // F25: accepted 180s caller deadline must not be truncated to 60s.
        assert!(
            v4_permit.deadline.saturating_duration_since(now) > Duration::from_secs(120),
            "long caller deadline should remain intact in permit: {:?}",
            v4_permit.deadline.saturating_duration_since(now)
        );
        assert!(state.budget_for(ObservationFamily::Ipv4).is_occupied());
        assert!(!state.budget_for(ObservationFamily::Ipv6).is_occupied());

        // Occupying IPv4 must NOT block acquiring an IPv6 round permit.
        let v6_permit = state
            .budget_for(ObservationFamily::Ipv6)
            .acquire(
                generation,
                || now,
                long_deadline,
                Duration::from_secs(30),
                2,
            )
            .expect("IPv6 round permit must be independent of IPv4 occupancy");
        assert!(state.budget_for(ObservationFamily::Ipv6).is_occupied());
        drop(v4_permit);
        drop(v6_permit);
        ep.close().await;
    }

    #[test]
    fn filter_local_candidates_for_family_separates_ipv4_ipv6_and_drops_reflected_and_forbidden() {
        let state = State::from_interfaces(
            vec![
                Interface::from_spec(InterfaceSpec {
                    name: "eth0".to_string(),
                    index: 2,
                    is_up: true,
                    addrs: vec![
                        IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 20), 24).unwrap()),
                        IpNet::V6 {
                            net: Ipv6Net::new("fd00:1::20".parse::<Ipv6Addr>().unwrap(), 64)
                                .unwrap(),
                            scope_id: 0,
                            flags: Ipv6AddrFlags::default(),
                        },
                        IpNet::V6 {
                            net: Ipv6Net::new("2001:db9::20".parse::<Ipv6Addr>().unwrap(), 64)
                                .unwrap(),
                            scope_id: 0,
                            flags: Ipv6AddrFlags::default(),
                        },
                        IpNet::V6 {
                            net: Ipv6Net::new("fe80::20".parse::<Ipv6Addr>().unwrap(), 64)
                                .unwrap(),
                            scope_id: 2,
                            flags: Ipv6AddrFlags::default(),
                        },
                    ],
                    kind: InterfaceKind::Regular,
                    is_default_route: true,
                    ..Default::default()
                }),
            ],
            Some("eth0".to_string()),
        );
        let bound = [
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 5000)),
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 5001)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 5001)),
        ];
        let reflected = [SocketAddr::from((
            "2001:db9::20".parse::<Ipv6Addr>().unwrap(),
            5001,
        ))];

        let v6 = filter_local_candidates_for_family(
            &bound,
            &state,
            &reflected,
            ObservationFamily::Ipv6,
        );
        assert_eq!(
            v6,
            vec![SocketAddr::from((
                "fd00:1::20".parse::<Ipv6Addr>().unwrap(),
                5001
            ))],
            "IPv6 local candidates must include ULA, exclude loopback/link-local/IPv4/reflected"
        );

        let v4 = filter_local_candidates_for_family(
            &bound,
            &state,
            &reflected,
            ObservationFamily::Ipv4,
        );
        assert_eq!(
            v4,
            vec![SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 5000))]
        );
    }

    #[test]
    fn available_families_and_family_from_addrs_distinguish_single_and_dual_stack() {
        let v4 = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 10), 4000));
        let v6 = SocketAddr::from(("fd00:1::10".parse::<Ipv6Addr>().unwrap(), 4001));

        assert_eq!(
            available_families_from_addrs(&[v4], &[]),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(
            available_families_from_addrs(&[v6], &[]),
            vec![ObservationFamily::Ipv6]
        );
        assert_eq!(
            available_families_from_addrs(&[v6, v4], &[]),
            vec![ObservationFamily::Ipv4, ObservationFamily::Ipv6]
        );
        assert_eq!(
            available_families_from_addrs(&[], &[]),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(family_from_addrs(&[v4]), ObservationFamily::Ipv4);
        assert_eq!(family_from_addrs(&[v6]), ObservationFamily::Ipv6);
    }

    #[test]
    fn negotiate_udp_families_is_symmetric_across_single_and_dual_stack_peers() {
        let dual = encode_udp_family_bits(&[ObservationFamily::Ipv4, ObservationFamily::Ipv6]);
        let v4_only = encode_udp_family_bits(&[ObservationFamily::Ipv4]);
        let v6_only = encode_udp_family_bits(&[ObservationFamily::Ipv6]);

        assert_eq!(
            negotiate_udp_families(dual, dual),
            vec![ObservationFamily::Ipv4, ObservationFamily::Ipv6]
        );
        assert_eq!(
            negotiate_udp_families(dual, v6_only),
            vec![ObservationFamily::Ipv6]
        );
        assert_eq!(
            negotiate_udp_families(v6_only, dual),
            vec![ObservationFamily::Ipv6]
        );
        assert_eq!(
            negotiate_udp_families(dual, v4_only),
            vec![ObservationFamily::Ipv4]
        );
        assert_eq!(
            negotiate_udp_families(v4_only, dual),
            vec![ObservationFamily::Ipv4]
        );
        assert!(negotiate_udp_families(v4_only, v6_only).is_empty());
        assert!(negotiate_udp_families(v6_only, v4_only).is_empty());

        assert!(is_fatal_enhanced_error(&io::Error::new(
            io::ErrorKind::InvalidData,
            "bad frame"
        )));
        assert!(is_fatal_enhanced_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "scope changed"
        )));
        assert!(is_fatal_enhanced_error(&io::Error::new(
            io::ErrorKind::Interrupted,
            "cancelled"
        )));
        assert!(!is_fatal_enhanced_error(&io::Error::new(
            io::ErrorKind::TimedOut,
            "phase timed out"
        )));
        assert!(!is_fatal_enhanced_error(&io::Error::other(
            "NAT plan Disabled"
        )));
    }

    #[test]
    fn enhanced_schedule_steps_and_continuation_are_deterministic_and_symmetric() {
        let steps = build_enhanced_schedule_steps(
            &[ObservationFamily::Ipv4, ObservationFamily::Ipv6],
            2,
        );
        assert_eq!(
            steps,
            vec![
                (1, ObservationFamily::Ipv4),
                (1, ObservationFamily::Ipv6),
                (2, ObservationFamily::Ipv4),
                (2, ObservationFamily::Ipv6),
            ]
        );
        assert!(build_enhanced_schedule_steps(&[], 2).is_empty());

        let timeout = io::Error::new(io::ErrorKind::TimedOut, "round timed out");
        let other = io::Error::other("transient non-fatal error");
        let fatal = io::Error::new(io::ErrorKind::InvalidData, "protocol mismatch");

        // Both non-fatal error kinds behave identically so peers do not split on
        // TimedOut vs Other before the final step.
        assert!(should_continue_enhanced_schedule(&timeout, 0, steps.len()));
        assert!(should_continue_enhanced_schedule(&other, 0, steps.len()));
        assert!(!should_continue_enhanced_schedule(&fatal, 0, steps.len()));
        assert!(!should_continue_enhanced_schedule(
            &timeout,
            steps.len() - 1,
            steps.len()
        ));
    }
}

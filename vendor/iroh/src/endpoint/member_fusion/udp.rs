//! Enhanced UDP coordination on the protected, already admitted original.

use std::{
    fmt,
    future::pending,
    io,
    sync::{Arc, Mutex},
    time::Instant as StdInstant,
};

use iroh_relay::{
    RelayMap,
    client::{relay_diagnostic, relay_diagnostics_enabled},
};
use n0_watcher::Watcher as _;
#[cfg(feature = "miocube-test-hooks")]
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

use super::{
    Activity, CancellationToken, Connection, ControlExchange, Duration, Endpoint, Instant, PathId,
    StreamKind, time,
};
use crate::{
    RelayUrl,
    endpoint::{
        ControlMessageFormat, ObservationValidity, UdpMappingSample, UdpMappingSequence,
        nat_plan::{MAX_OBSERVATIONS, PhasePlan, SNAPSHOT_LIFETIME, SnapshotWire, make_plan},
        nat_selector::{
            Analyzer, BehaviorId, LearningScope, Recommendation, behaviors, initial_scores,
        },
    },
    socket::remote_map::MemberUdpPathWork,
};

mod execute;
mod slot;
mod wire;
pub use execute::MemberUdpTraversalReport;
use slot::{Priority, Reservation, Slot};
use wire::{Hello, Round};

const WRAP: ControlMessageFormat = ControlMessageFormat::LengthPrefixed16 { maximum: 4096 };
const CONTROL_WAIT: Duration = Duration::from_secs(5);

type MemberUdpSourcesFn =
    Arc<dyn Fn() -> (Vec<RelayUrl>, RelayMap, Vec<RelayUrl>) + Send + Sync>;

/// Native resources and ceilings for a single coordinated UDP traversal round.
#[derive(Clone)]
pub struct MemberUdpConfig {
    /// Allow enhanced observation and coordination for this endpoint.
    pub enabled: bool,
    /// Configured encrypted HTTP/3 (`udp_http3`) main-socket observers.
    pub https: Vec<RelayUrl>,
    /// Codec used to frame and decode HTTP/3 main-socket observer requests.
    pub https_codec: Option<Arc<dyn crate::endpoint::MemberHttpsUdpCodec>>,
    /// Optional live `(https, qad, stun)` source supplier consulted per round.
    pub live_sources: Option<MemberUdpSourcesFn>,
    /// Configured QUIC address-discovery observers.
    pub qad: RelayMap,
    /// Configured UDP STUN observers.
    pub stun: Vec<RelayUrl>,
    /// Maximum number of observation requests reserved for this round.
    pub observations: usize,
    /// Maximum datagrams the local phase may send.
    pub peer_datagrams: usize,
    /// Local maximum for the entire round, including observation and coordination.
    pub round_timeout: Duration,
    /// Minimum separation between physical rounds on this node after one starts work.
    pub round_interval: Duration,
    /// Local pacing for business and periodic maintenance requests.
    pub quality_interval: Duration,
}

impl std::fmt::Debug for MemberUdpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemberUdpConfig")
            .field("enabled", &self.enabled)
            .field("https", &self.https)
            .field("has_https_codec", &self.https_codec.is_some())
            .field("has_live_sources", &self.live_sources.is_some())
            .field("qad", &self.qad)
            .field("stun", &self.stun)
            .field("observations", &self.observations)
            .field("peer_datagrams", &self.peer_datagrams)
            .field("round_timeout", &self.round_timeout)
            .field("round_interval", &self.round_interval)
            .field("quality_interval", &self.quality_interval)
            .finish()
    }
}

/// The single agreed frp plan and the local phase on the admitted original.
#[derive(Debug, Clone)]
pub struct MemberUdpPlan {
    /// Protected round identifier, the same at both ends.
    pub round: [u8; 16],
    /// The mode and index selected by the receiving coordinator.
    pub id: BehaviorId,
    /// Whether either peer could only provide candidate evidence.
    pub fallback: bool,
    /// Whether neither peer supplied a usable candidate.
    pub disabled: bool,
    /// Local role, targets, send delay and phase limits.
    pub local_phase: PhasePlan,
    /// Validated packet and phase limits of the peer.
    pub peer_phase: PhasePlan,
    /// Agreed maximum runtime for the two phases, bounded by the original round.
    pub execution_budget: Duration,
    /// Local absolute deadline for this plan on the original connection.
    pub deadline: Instant,
    /// Side of the protected planning stream that selected the behavior.
    pub coordinator: bool,
    evidence: Evidence,
    scope: RoundScope,
}

impl MemberUdpPlan {
    /// Valid samples used on this endpoint, in arrival order.
    pub fn local_samples(&self) -> &[UdpMappingSample] {
        self.evidence
            .sequence
            .as_ref()
            .map_or(&[], |value| &value.samples)
    }
}

struct RoundTrace {
    stable_id: usize,
    role: &'static str,
    kind: StreamKind,
    started: StdInstant,
    round: Option<u128>,
    phase: &'static str,
}

impl RoundTrace {
    fn new(connection: &Connection, role: &'static str, kind: StreamKind) -> Self {
        Self {
            stable_id: connection.stable_id(),
            role,
            kind,
            started: StdInstant::now(),
            round: None,
            phase: "control",
        }
    }

    fn start(&mut self, round: Round) {
        if self.kind != StreamKind::UdpPlan && relay_diagnostics_enabled() {
            self.round = Some(u128::from_be_bytes(round.0));
            self.step("control");
        }
    }

    fn step(&mut self, phase: &'static str) {
        self.phase = phase;
        self.log(phase, format_args!(""));
    }

    fn log(&self, event: &'static str, detail: fmt::Arguments<'_>) {
        if let Some(round) = self.round {
            relay_diagnostic(format_args!(
                "member-udp stable_id={} round={round:032x} role={} kind={:?} elapsed_ms={} event={event}{detail}",
                self.stable_id,
                self.role,
                self.kind,
                self.started.elapsed().as_millis(),
            ));
        }
    }

    fn samples(&self, sequence: Option<&UdpMappingSequence>) {
        if self.round.is_none() {
            return;
        }
        let samples = sequence.map_or(&[][..], |sequence| sequence.samples.as_slice());
        let stun = samples
            .iter()
            .filter(|sample| sample.observer.starts_with("stun://"))
            .count();
        self.log(
            "samples-ready",
            format_args!(
                " samples={} stun={stun} qad={}",
                samples.len(),
                samples.len() - stun
            ),
        );
    }

    fn finish<T>(&mut self, result: &io::Result<T>) {
        match result {
            Ok(_) => self.log("finish", format_args!(" phase={} result=ok", self.phase)),
            Err(error) => self.log(
                "finish",
                format_args!(
                    " phase={} result=error error_kind={:?} error={error:?}",
                    self.phase,
                    error.kind()
                ),
            ),
        }
        self.round = None;
    }
}

impl Drop for RoundTrace {
    fn drop(&mut self) {
        self.log(
            "finish",
            format_args!(" phase={} result=cancelled", self.phase),
        );
    }
}

#[derive(Debug)]
pub(super) struct Planner {
    analyzer: [Mutex<Analyzer>; 2],
    slot: Arc<Slot>,
    slots: Mutex<
        std::collections::HashMap<
            crate::socket::binding_scope::BindingScope,
            std::sync::Weak<Slot>,
        >,
    >,
    #[cfg(feature = "miocube-test-hooks")]
    reservation_barrier: Mutex<Option<(Arc<tokio::sync::Barrier>, Arc<AtomicBool>)>>,
    #[cfg(feature = "miocube-test-hooks")]
    background_disabled: AtomicBool,
}

impl Default for Planner {
    fn default() -> Self {
        Self {
            analyzer: std::array::from_fn(|_| Mutex::new(Analyzer::new(StdInstant::now()))),
            slot: Arc::default(),
            slots: Mutex::default(),
            #[cfg(feature = "miocube-test-hooks")]
            reservation_barrier: Mutex::default(),
            #[cfg(feature = "miocube-test-hooks")]
            background_disabled: AtomicBool::new(false),
        }
    }
}

impl Planner {
    pub(super) fn foreground(&self) -> watch::Receiver<bool> {
        self.slot.foreground()
    }

    pub(super) fn business_changed(&self, connection: usize, active: bool) {
        let mut slots = self.slots.lock().expect("UDP interface slots");
        let business = self.slot.business_changed(connection, active);
        slots.retain(|_, slot| {
            let Some(slot) = slot.upgrade() else {
                return false;
            };
            slot.set_business(business.clone());
            true
        });
    }

    fn slot_for(&self, exit: crate::socket::binding_scope::BindingScope) -> Arc<Slot> {
        let mut slots = self.slots.lock().expect("UDP interface slots");
        if let Some(slot) = slots.get(&exit).and_then(std::sync::Weak::upgrade) {
            return slot;
        }
        // Reservations own the strong reference; never replace a live slot.
        slots.retain(|_, slot| slot.strong_count() != 0);
        let slot = Arc::new(Slot::default());
        slot.set_business(self.slot.business_snapshot());
        slots.insert(exit, Arc::downgrade(&slot));
        slot
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn test_coordinate_reservation(
        &self,
        barrier: Arc<tokio::sync::Barrier>,
    ) -> Arc<AtomicBool> {
        let reached = Arc::new(AtomicBool::new(false));
        *self
            .reservation_barrier
            .lock()
            .expect("UDP reservation barrier") = Some((barrier, reached.clone()));
        reached
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn test_disable_background(&self) {
        self.background_disabled.store(true, Ordering::Release);
    }
}

#[derive(Debug)]
pub(in super::super) struct Planning {
    families: Vec<Arc<FamilyPlanning>>,
    path_work: Arc<MemberUdpPathWork>,
}
impl Planning {
    pub(super) fn new(
        endpoint: &Endpoint,
        connection: &Connection,
        owner: Arc<Planner>,
        retention: super::MemberRetention,
    ) -> Option<Arc<Self>> {
        let path_work = Arc::new(MemberUdpPathWork::default());
        let families = [
            iroh_relay::ObservationFamily::Ipv4,
            iroh_relay::ObservationFamily::Ipv6,
        ]
        .into_iter()
        .filter(|family| {
            endpoint
                .bound_sockets()
                .iter()
                .any(|addr| family.matches(*addr))
        })
        .filter_map(|family| {
            FamilyPlanning::new(
                endpoint,
                connection,
                owner.clone(),
                retention,
                family,
                path_work.clone(),
            )
        })
        .collect::<Vec<_>>();
        (!families.is_empty()).then(|| {
            Arc::new(Self {
                families,
                path_work,
            })
        })
    }
    fn family(&self, family: iroh_relay::ObservationFamily) -> io::Result<&FamilyPlanning> {
        self.families
            .iter()
            .find(|planning| planning.family == family)
            .map(Arc::as_ref)
            .ok_or_else(|| io::ErrorKind::Unsupported.into())
    }
    pub(in super::super) fn path_work(&self) -> Option<Arc<MemberUdpPathWork>> {
        self.families
            .iter()
            .any(|planning| planning.can_maintain())
            .then(|| self.path_work.clone())
    }
    pub(super) async fn bootstrap_requested(&self, family: iroh_relay::ObservationFamily) -> bool {
        match self.family(family) {
            Ok(planning) => planning.bootstrap_requested().await,
            Err(_) => false,
        }
    }
    pub(super) async fn bootstrap(
        &self,
        family: iroh_relay::ObservationFamily,
        exchange: ControlExchange,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<PathId> {
        self.family(family)?
            .bootstrap(exchange, deadline, cancel)
            .await
    }
    pub(super) fn request_maintenance(&self) {
        for planning in &self.families {
            planning.request_maintenance();
        }
    }
    pub(super) fn reset_cooldown(&self) {
        for planning in &self.families {
            planning.reset_cooldown();
        }
    }
    pub(super) async fn maintain(&self, activity: &Activity) {
        futures_util::future::join_all(
            self.families
                .iter()
                .map(|planning| planning.maintain(activity)),
        )
        .await;
    }
    pub(super) fn current(&self) -> Option<MemberUdpPlan> {
        self.families.iter().find_map(|planning| planning.current())
    }
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn current_family(
        &self,
        family: iroh_relay::ObservationFamily,
    ) -> Option<MemberUdpPlan> {
        self.family(family).ok()?.current()
    }
    pub(super) fn traversal(&self) -> Option<MemberUdpTraversalReport> {
        self.families
            .iter()
            .filter_map(|planning| planning.traversal())
            .max_by_key(|report| report.started)
    }
    pub(super) async fn initiate(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
        kind: StreamKind,
    ) -> io::Result<MemberUdpPlan> {
        self.families
            .first()
            .ok_or(io::ErrorKind::Unsupported)?
            .initiate(deadline, cancel, kind)
            .await
    }
    pub(super) async fn initiate_family(
        &self,
        family: iroh_relay::ObservationFamily,
        deadline: Instant,
        cancel: &CancellationToken,
        kind: StreamKind,
    ) -> io::Result<MemberUdpPlan> {
        self.family(family)?.initiate(deadline, cancel, kind).await
    }
    pub(super) fn traversal_family(
        &self,
        family: iroh_relay::ObservationFamily,
    ) -> Option<MemberUdpTraversalReport> {
        self.family(family).ok()?.traversal()
    }
    pub(super) async fn respond(
        &self,
        stream: ControlExchange,
        activity: &Activity,
        kind: StreamKind,
    ) {
        let Some(first) = self.families.first() else {
            return;
        };
        let deadline = Instant::now() + first.config.round_timeout;
        let revision = first.authorization_revision();
        let result = async {
            let hello = revision
                .read_hello(
                    &stream,
                    deadline.min(Instant::now() + first.control_timeout()),
                )
                .await?;
            self.family(hello.family)?
                .respond_until(
                    &stream,
                    Some(activity),
                    kind,
                    deadline,
                    revision,
                    Some(hello),
                )
                .await
        }
        .await;
        if let Err(error) = result {
            let _ = time::timeout_at(deadline, report_error(&stream, &error, false)).await;
        }
    }
    pub(in super::super) async fn arm_business(
        &self,
        round: [u8; 16],
        stream: &super::RecvStream,
    ) -> Option<(noq::StreamReceivePath, tokio::sync::oneshot::Sender<()>)> {
        for planning in &self.families {
            if planning
                .traversal()
                .is_some_and(|report| report.round == round)
            {
                return planning.arm_business(round, stream).await;
            }
        }
        None
    }
}

#[derive(Debug)]
pub(in super::super) struct FamilyPlanning {
    endpoint: Endpoint,
    connection: Connection,
    config: MemberUdpConfig,
    owner: Arc<Planner>,
    retention: super::MemberRetention,
    retry_base: Duration,
    path_work: Arc<MemberUdpPathWork>,
    family: iroh_relay::ObservationFamily,
    maintenance: watch::Sender<Option<Instant>>,
    latest: Mutex<Option<MemberUdpPlan>>,
    last_work: Arc<Mutex<Option<(ObservationValidity, Instant)>>>,
    round_generation: Arc<Mutex<u64>>,
    traversal: Mutex<Option<Arc<execute::Execution>>>,
}

impl FamilyPlanning {
    pub(super) fn new(
        endpoint: &Endpoint,
        connection: &Connection,
        owner: Arc<Planner>,
        retention: super::MemberRetention,
        family: iroh_relay::ObservationFamily,
        path_work: Arc<MemberUdpPathWork>,
    ) -> Option<Arc<Self>> {
        let policy = endpoint.inner.static_config.admission.as_ref()?;
        let config = policy.member_udp_config()?.clone();
        Some(Arc::new(Self {
            endpoint: endpoint.clone(),
            connection: connection.clone(),
            config,
            owner,
            retry_base: policy.member_path_retry_base(),
            retention,
            path_work,
            family,
            maintenance: watch::Sender::default(),
            latest: Mutex::new(None),
            last_work: Arc::new(Mutex::new(None)),
            round_generation: Arc::new(Mutex::new(0)),
            traversal: Mutex::new(None),
        }))
    }

    fn index(&self) -> usize {
        usize::from(self.family == iroh_relay::ObservationFamily::Ipv6)
    }

    fn can_maintain(&self) -> bool {
        self.endpoint
            .bound_sockets()
            .iter()
            .any(|addr| self.family.matches(*addr))
            && self.config.enabled
    }

    pub(super) async fn bootstrap_requested(&self) -> bool {
        self.can_maintain()
            && self.scope().is_ok()
            && self.sources().is_ok()
            && self.path_work.needed[self.index()]
                .subscribe()
                .wait_for(|needed| *needed)
                .await
                .is_ok()
    }

    pub(super) async fn bootstrap(
        &self,
        exchange: ControlExchange,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<PathId> {
        // Reuse the same physical round as online improvement. Both sides need
        // its actual selected path, but cannot confirm business during admission.
        let kind = StreamKind::UdpImprovement;
        if self.connection.side().is_client() {
            self.initiate_on(deadline, cancel, kind, Some(exchange))
                .await?;
        } else {
            tokio::select! { biased;
                _ = cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                result = self.respond_until(
                    &exchange, None, kind, deadline, self.authorization_revision(), None,
                ) => result?,
            }
        }
        self.traversal()
            .and_then(|report| report.validated.map(|(path, _)| path))
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    pub(super) fn request_maintenance(&self) {
        if self.can_maintain() {
            self.maintenance.send_replace(Some(Instant::now()));
        }
    }

    pub(super) async fn maintain(&self, activity: &Activity) {
        if !self.can_maintain() {
            return pending().await;
        }
        let mut needed = self.path_work.needed[self.index()].subscribe();
        let mut active = activity.business_activity();
        let mut maintenance = self.maintenance.subscribe();
        let mut permitted = activity.path_activity();
        let cancel = CancellationToken::new();
        let interval = self.config.quality_interval;
        // First eligible active work shares the current search opportunity.
        // Subsequent rounds keep the configured quality pacing below.
        let mut active_at = Instant::now();
        let mut maintenance_at = Instant::now();
        let mut automatic_at = Instant::now() + interval;
        let mut failures = 0u32;
        let mut last_check = None;
        let standby = matches!(self.retention, super::MemberRetention::Standby(_));
        let mut generation = self
            .endpoint
            .inner
            .family_network_generation(self.family == iroh_relay::ObservationFamily::Ipv6);
        loop {
            if standby && !generation.is_current() {
                generation = self
                    .endpoint
                    .inner
                    .family_network_generation(self.family == iroh_relay::ObservationFamily::Ipv6);
                failures = 0;
                automatic_at = Instant::now();
                maintenance_at = automatic_at;
            }
            let idle_since = activity.idle_since();
            let request = *maintenance.borrow_and_update();
            let eligible = *needed.borrow_and_update();
            #[cfg(feature = "miocube-test-hooks")]
            let eligible = eligible && !self.owner.background_disabled.load(Ordering::Acquire);
            let (due, deadline, kind) = if let Some(since) = idle_since {
                let fresh_check = request.is_some_and(|at| at >= since && last_check != request);
                let (deadline, due) = match self.retention {
                    super::MemberRetention::Standby(_) => {
                        let ready = *permitted.borrow_and_update();
                        let due = if fresh_check {
                            Some(maintenance_at)
                        } else if self.connection.side().is_client() {
                            Some(automatic_at)
                        } else {
                            None
                        };
                        (
                            Instant::now() + self.config.round_timeout,
                            due.filter(|_| ready),
                        )
                    }
                    super::MemberRetention::IdleTimeout(timeout) => {
                        (since + timeout, fresh_check.then_some(maintenance_at))
                    }
                };
                (
                    due.filter(|_| eligible),
                    deadline,
                    StreamKind::UdpMaintenance,
                )
            } else {
                (
                    eligible.then_some(active_at),
                    Instant::now() + self.config.round_timeout,
                    StreamKind::UdpImprovement,
                )
            };
            let cooldown = self.cooldown();
            let due = due.map(|at| cooldown.as_ref().map_or(at, |(_, until)| at.max(*until)));
            if let Some(due) = due.filter(|due| *due <= Instant::now())
                && due < deadline
                && deadline > Instant::now()
            {
                if kind == StreamKind::UdpMaintenance {
                    maintenance_at = Instant::now() + interval;
                    last_check = request;
                    let result = if standby {
                        self.initiate(Instant::now() + self.config.round_timeout, &cancel, kind)
                            .await
                    } else {
                        self.initiate(deadline, &cancel, kind).await
                    };
                    match result {
                        Ok(_) => failures = 0,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => failures = (failures + 1).min(5),
                    }
                    automatic_at = Instant::now() + self.retry_base * (1 << failures);
                    if standby {
                        maintenance_at = automatic_at;
                    }
                } else {
                    active_at = Instant::now() + interval;
                    // Cancel only when path eligibility ends (`IdleTimeout` / `Standby(0)` / close),
                    // never merely because a short business stream closed while `Standby` stays active.
                    let disallowed = permitted.wait_for(|allowed| !*allowed);
                    let result = tokio::select! { biased;
                        _ = disallowed => Err(io::ErrorKind::WouldBlock.into()),
                        result = self.initiate(deadline, &cancel, kind) => result,
                    };
                    match result {
                        Ok(_) => failures = 0,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => failures = (failures + 1).min(5),
                    }
                    active_at = Instant::now() + interval.max(self.retry_base * (1 << failures));
                }
                continue;
            }
            tokio::select! {
                _ = self.endpoint.inner.wait_network_generation_change(&generation), if standby => {},
                _ = async {
                    if let Some((generation, _)) = &cooldown {
                        self.endpoint.inner.wait_for_binding_loss(generation).await;
                    }
                }, if cooldown.is_some() => {},
                _ = active.changed() => {},
                _ = needed.changed() => {},
                _ = permitted.changed() => {},
                _ = maintenance.changed() => {},
                _ = async {
                    match due {
                        Some(due) if standby || (due < deadline && deadline > Instant::now()) => time::sleep_until(due).await,
                        _ => pending().await,
                    }
                } => {}
            }
        }
    }

    pub(super) fn current(&self) -> Option<MemberUdpPlan> {
        let plan = self.latest.lock().expect("member UDP plan").clone()?;
        (Instant::now() < plan.deadline
            && self.check_scope(&plan.scope).is_ok()
            && plan.evidence.check().is_ok())
        .then_some(plan)
    }

    fn reset_cooldown(&self) {
        *self.last_work.lock().expect("peer UDP pacing") = None;
    }

    fn cooldown(&self) -> Option<(ObservationValidity, Instant)> {
        let (generation, started) = self.last_work.lock().expect("peer UDP pacing").clone()?;
        let until = cooldown_deadline(
            started,
            self.config.round_interval,
            generation.is_current(),
            Instant::now(),
        )?;
        Some((generation, until))
    }

    fn scope(&self) -> io::Result<LearningScope> {
        if !self.config.enabled {
            return Err(denied("enhanced UDP observation denied"));
        }
        if self.connection.close_reason().is_some() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_udp_scope(&self.connection))
            .ok_or_else(|| denied("current member authorization required for enhanced UDP"))
    }

    fn authorization_revision(&self) -> RoundRevision {
        RoundRevision(
            self.endpoint
                .inner
                .static_config
                .admission
                .as_ref()
                .and_then(|policy| policy.member_udp_revision(&self.connection)),
        )
    }

    async fn round_scope(
        &self,
        revision: RoundRevision,
        authorization: LearningScope,
        deadline: Instant,
    ) -> io::Result<RoundScope> {
        let sources = self.sources()?;
        let observers = sources
            .https
            .iter()
            .cloned()
            .map(|url| (url, 443))
            .chain(sources.stun.iter().cloned().map(|url| (url, 3478)))
            .chain(sources.qad.relays::<Vec<_>>().into_iter().map(|observer| {
                (
                    observer.url.clone(),
                    observer.quic.as_ref().map_or(7842, |quic| quic.port),
                )
            }))
            .collect::<Vec<_>>();
        let fallback_destination = match self.family {
            iroh_relay::ObservationFamily::Ipv4 => {
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1)), 443)
            }
            iroh_relay::ObservationFamily::Ipv6 => std::net::SocketAddr::new(
                std::net::IpAddr::V6(std::net::Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
                443,
            ),
        };
        let endpoint_inner = &self.endpoint.inner;
        let family = self.family;
        let binding = async move {
            if !observers.is_empty() {
                match super::physical::observer_binding(
                    endpoint_inner,
                    family,
                    observers,
                    None,
                    deadline,
                )
                .await
                {
                    Ok(found) => return Ok(found),
                    Err(err) if err.kind() == io::ErrorKind::AddrNotAvailable => {
                        let has_public_local = endpoint_inner
                            .local_addr()
                            .into_iter()
                            .filter_map(|addr| match addr {
                                crate::socket::transports::Addr::Ip(addr) => Some(addr),
                                _ => None,
                            })
                            .filter(|addr| family.matches(*addr) && !addr.ip().is_unspecified())
                            .any(|addr| {
                                crate::address_scope::classify_ip_scope(addr.ip())
                                    == Some(netwatch::AddressScope::Public)
                            });
                        if !has_public_local {
                            return Err(err);
                        }
                    }
                    Err(_) => {}
                }
            }
            let bound = time::timeout_at(
                deadline,
                endpoint_inner.udp_punching_binding_for(fallback_destination),
            )
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
            endpoint_inner.punching_scope(bound, false)?;
            Ok::<_, io::Error>((bound, fallback_destination))
        };
        let (binding, destination) = tokio::select! { biased;
            error = revision.revoked() => return Err(error),
            result = binding => result?,
        };
        Ok(RoundScope {
            revision,
            binding,
            authorization,
            generation: self
                .endpoint
                .binding_route_generation(binding, destination)?,
            sources,
        })
    }

    fn check_scope(&self, scope: &RoundScope) -> io::Result<()> {
        if !scope.generation.is_current() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "UDP network changed",
            ));
        }
        scope.revision.check()?;
        if scope.authorization != self.scope()? {
            return Err(denied("member scope changed during UDP coordination"));
        }
        let had_sources = !scope.sources.https.is_empty()
            || !scope.sources.qad_urls.is_empty()
            || !scope.sources.stun.is_empty();
        let any_source_allowed = scope.sources.https.iter().any(|url| self.allows(url))
            || scope.sources.qad_urls.iter().any(|url| self.allows(url))
            || scope.sources.stun.iter().any(|url| self.allows(url));
        if had_sources && !any_source_allowed {
            return Err(denied("UDP observation permission changed"));
        }
        Ok(())
    }

    async fn guarded<T>(
        &self,
        deadline: Instant,
        scope: &RoundScope,
        work: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        self.check_scope(scope)?;
        let scope_changed = async {
            if scope.revision.0.is_some() {
                return Err(scope.revision.revoked().await);
            }
            loop {
                time::sleep(Duration::from_millis(10)).await;
                self.check_scope(scope)?;
            }
        };
        tokio::select! { biased;
            _ = self.endpoint.inner.wait_for_binding_loss(&scope.generation) => Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = scope_changed => result,
            result = work => {
                self.check_scope(scope)?;
                result
            }
        }
    }

    pub(super) async fn initiate(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
        kind: StreamKind,
    ) -> io::Result<MemberUdpPlan> {
        self.initiate_on(deadline, cancel, kind, None).await
    }

    async fn initiate_on(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
        kind: StreamKind,
        exchange: Option<ControlExchange>,
    ) -> io::Result<MemberUdpPlan> {
        let deadline = deadline.min(Instant::now() + self.config.round_timeout);
        let traverse = kind != StreamKind::UdpPlan;
        let check_pacing = || {
            if traverse && self.cooldown().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "member UDP round cooling down",
                ));
            }
            Ok(())
        };
        let scope = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(deadline) => return Err(io::ErrorKind::TimedOut.into()),
            scope = async {
                let revision = self.authorization_revision();
                let authorization = self.scope()?;
                check_pacing()?;
                self.round_scope(revision, authorization, deadline).await
            } => scope?,
        };
        check_pacing()?;
        self.check_scope(&scope)?;

        let priority = if kind == StreamKind::UdpMaintenance {
            Priority::Maintenance
        } else {
            Priority::Business
        };
        let fusion = self
            .endpoint
            .inner
            .static_config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_fusion())
            .expect("member fusion");
        let binding = scope.binding;
        let exit = self.endpoint.inner.punching_scope(binding, false)?;
        let physical = fusion
            .building
            .physical
            .try_acquire(exit.clone(), self.connection.remote_id())
            .ok_or_else(busy)?;
        let slot_owner = self.owner.slot_for(exit);
        let slot = slot_owner.reserve(
            physical,
            &scope.authorization,
            self.connection.stable_id(),
            true,
            priority,
            deadline,
        )?;
        check_pacing()?;
        let mut trace = RoundTrace::new(&self.connection, "initiator", kind);
        let mut exchange = exchange;
        let plan_published = std::sync::atomic::AtomicBool::new(false);
        let work = async {
            let fusion = self
                .endpoint
                .inner
                .static_config
                .admission
                .as_ref()
                .and_then(|policy| policy.member_fusion())
                .expect("member fusion");
            let _position = fusion
                .building
                .try_acquire(self.connection.remote_id())
                .ok_or_else(busy)?;
            let mut running = None;
            #[cfg(feature = "miocube-test-hooks")]
            {
                let barrier = self
                    .owner
                    .reservation_barrier
                    .lock()
                    .expect("UDP reservation barrier")
                    .take();
                if let Some((barrier, reached)) = barrier {
                    reached.store(true, Ordering::Release);
                    self.guarded(deadline, &scope, async {
                        barrier.wait().await;
                        Ok(())
                    })
                    .await?;
                }
            }
            if exchange.is_none() {
                exchange = Some(
                    self.guarded(deadline, &scope, async {
                        let (mut send, recv) =
                            self.connection.open_bi().await.map_err(io::Error::other)?;
                        send.write_all(&[kind as u8])
                            .await
                            .map_err(io::Error::other)?;
                        Ok(ControlExchange::from_streams(send, recv))
                    })
                    .await?,
                );
            }
            let stream = exchange.as_ref().expect("open UDP exchange");
            let plan = self
                .guarded(
                    deadline,
                    &scope,
                    self.offer(
                        stream,
                        &scope,
                        deadline,
                        kind,
                        &slot,
                        &mut running,
                        &mut trace,
                    ),
                )
                .await?;
            self.publish(&plan);
            plan_published.store(true, std::sync::atomic::Ordering::Release);
            if traverse {
                self.execute(stream, &plan, None, &slot, kind, &mut trace)
                    .await?;
            }
            Ok(plan)
        };
        let result = tokio::select! { biased;
            _ = cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            _ = slot.yielded().cancelled() => Err(busy()),
            result = work => result,
        };
        if matches!(&result, Err(err) if err.kind() == io::ErrorKind::PermissionDenied) {
            *self.last_work.lock().expect("peer UDP pacing") = None;
        }
        trace.finish(&result);
        drop(slot);
        if let (Some(stream), Err(error)) = (exchange, &result) {
            // The local failure is already settled. Give the peer the remaining
            // time to receive the stop without replacing that failure at expiry.
            let confirm = error.kind() == io::ErrorKind::Interrupted;
            let _ = time::timeout_at(deadline, report_error(&stream, error, confirm)).await;
        }
        result
    }

    fn control_timeout(&self) -> Duration {
        CONTROL_WAIT.min(self.config.round_timeout)
    }

    async fn respond_until(
        &self,
        stream: &ControlExchange,
        activity: Option<&Activity>,
        kind: StreamKind,
        deadline: Instant,
        revision: RoundRevision,
        hello: Option<Hello>,
    ) -> io::Result<()> {
        let started = Instant::now();
        let deadline = deadline.min(started + self.config.round_timeout);
        let traverse = kind != StreamKind::UdpPlan;
        let priority = if kind == StreamKind::UdpMaintenance {
            Priority::Maintenance
        } else {
            Priority::Business
        };
        let mut trace = RoundTrace::new(&self.connection, "responder", kind);
        let plan_published = std::sync::atomic::AtomicBool::new(false);
        let work = async {
            let hello = if let Some(hello) = hello {
                hello
            } else {
                revision
                    .read_hello(stream, deadline.min(started + self.control_timeout()))
                    .await?
            };
            if hello.family != self.family {
                return Err(invalid("UDP round family changed"));
            }
            revision.check()?;
            let scope = self.scope()?;
            hello.check(&scope)?;
            let mut deadline = deadline.min(started + hello.budget);
            if priority == Priority::Maintenance {
                match self.retention {
                    super::MemberRetention::IdleTimeout(timeout) => {
                        let since = activity.and_then(Activity::idle_since).ok_or_else(busy)?;
                        deadline = deadline.min(since + timeout);
                    }
                    super::MemberRetention::Standby(_) => {
                        if !activity.is_some_and(Activity::permits_path_work) {
                            return Err(busy());
                        }
                    }
                }
            }
            let needed = || {
                !kind.automatically_improves_path()
                    || (self.can_maintain() && *self.path_work.needed[self.index()].borrow())
            };
            if !needed() {
                return Err(busy());
            }
            let scope = self.round_scope(revision, scope, deadline).await?;
            if !needed() {
                return Err(busy());
            }
            self.check_scope(&scope)?;
            let fusion = self
                .endpoint
                .inner
                .static_config
                .admission
                .as_ref()
                .and_then(|policy| policy.member_fusion())
                .expect("member fusion");
            let binding = scope.binding;
            let exit = self.endpoint.inner.punching_scope(binding, false)?;
            let physical = fusion
                .building
                .physical
                .try_acquire(exit.clone(), self.connection.remote_id())
                .ok_or_else(busy)?;
            let slot_owner = self.owner.slot_for(exit);
            let slot = slot_owner.reserve(
                physical,
                &scope.authorization,
                self.connection.stable_id(),
                false,
                priority,
                deadline,
            )?;
            let work = async {
                let fusion = self
                    .endpoint
                    .inner
                    .static_config
                    .admission
                    .as_ref()
                    .and_then(|policy| policy.member_fusion())
                    .expect("member fusion");
                let _position = fusion
                    .building
                    .try_acquire(self.connection.remote_id())
                    .ok_or_else(busy)?;
                let mut running = None;
                let (plan, recommendation) = self
                    .guarded(
                        deadline,
                        &scope,
                        self.choose(
                            &stream,
                            &scope,
                            deadline,
                            kind,
                            &slot,
                            &mut running,
                            &mut trace,
                        ),
                    )
                    .await?;
                self.publish(&plan);
                plan_published.store(true, std::sync::atomic::Ordering::Release);
                if traverse {
                    self.execute(&stream, &plan, recommendation, &slot, kind, &mut trace)
                        .await?;
                }
                Ok(())
            };
            tokio::select! { biased;
                _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
                _ = slot.yielded().cancelled() => Err(busy()),
                result = work => result,
            }
        };
        let result = work.await;
        if matches!(&result, Err(err) if err.kind() == io::ErrorKind::PermissionDenied) {
            *self.last_work.lock().expect("peer UDP pacing") = None;
        }
        trace.finish(&result);
        if let Err(error) = &result {
            let _ = time::timeout_at(deadline, report_error(&stream, error, false)).await;
        }
        result
    }

    fn start_probes(&self, kind: StreamKind) -> io::Result<Option<RunningPath<'_>>> {
        if kind == StreamKind::UdpPlan {
            return Ok(None);
        }
        // The protected OBSERVE agreement has already committed this round.
        // QNT may clear its request while refreshing candidates or finding TCP;
        // that changes eligibility for a new round, not this round's lifetime.
        let mut running = self.path_work.running[self.index()]
            .lock()
            .expect("member UDP path work");
        if *running == 0 {
            self.connection
                .set_nat_traversal_probes_paused(self.family, true);
        }
        *running += 1;
        Ok(Some(RunningPath {
            work: &self.path_work,
            connection: &self.connection,
            family: self.family,
        }))
    }

    fn publish(&self, plan: &MemberUdpPlan) {
        *self.latest.lock().expect("member UDP plan") = Some(plan.clone());
    }

    async fn offer<'a>(
        &'a self,
        stream: &ControlExchange,
        scope: &RoundScope,
        deadline: Instant,
        kind: StreamKind,
        slot: &Reservation,
        running: &mut Option<RunningPath<'a>>,
        trace: &mut RoundTrace,
    ) -> io::Result<MemberUdpPlan> {
        send(
            stream,
            &Hello::new(&scope.authorization, remaining(deadline)?, self.family)?.encode(),
        )
        .await?;
        let challenge = receive(stream).await?;
        let round = Round::decode(&challenge, wire::CHALLENGE)?;
        trace.start(round);
        slot.commit()?;
        send(
            stream,
            &round.with_budget(wire::OBSERVE, remaining(deadline)?)?,
        )
        .await?;
        round.check(&receive(stream).await?, wire::OBSERVE)?;
        *running = self.start_probes(kind)?;
        let traverse = kind != StreamKind::UdpPlan;
        trace.step("observation");
        let (local, proposal) = tokio::try_join!(
            async {
                let local = self.observe(scope, traverse, trace, deadline).await?;
                trace.step("peer-plan");
                local.check()?;
                self.check_scope(scope)?;
                send(stream, &round.offer(&local.wire)).await?;
                Ok::<_, io::Error>(local)
            },
            async { round.proposal(&receive(stream).await?) },
        )?;
        trace.step("plan-commit");
        let (local_phase, peer_phase, fallback, disabled) =
            phases(proposal.id, &proposal.evidence, &local.wire, false)?;
        if proposal.packet_limits != packet_limits(&peer_phase, &local_phase) {
            return Err(invalid("inconsistent UDP packet limits"));
        }
        if proposal.budget > phase_window([&local_phase, &peer_phase]) {
            return Err(invalid("UDP plan exceeds the legacy phase window"));
        }
        self.check_limits(&local_phase)?;
        let bound = deadline.min(local.expires_at());
        let accepted =
            Duration::from_millis(proposal.budget.min(remaining(bound)?).as_millis() as u64);
        check_phase_time(accepted, [&local_phase, &peer_phase])?;
        local.check()?;
        self.check_scope(scope)?;
        send(stream, &round.with_budget(wire::ACCEPT, accepted)?).await?;
        // Send FIN without resetting bytes the peer has yet to read.
        if !traverse {
            stream.finish_send().await?;
        }
        round.check(&receive(stream).await?, wire::COMMITTED)?;
        check_phase_time(accepted.min(remaining(bound)?), [&local_phase, &peer_phase])?;
        local.check()?;
        Ok(MemberUdpPlan {
            round: round.0,
            id: proposal.id,
            fallback,
            disabled,
            local_phase,
            peer_phase,
            execution_budget: accepted,
            deadline: bound.min(Instant::now() + accepted),
            coordinator: false,
            evidence: local,
            scope: scope.clone(),
        })
    }

    async fn choose<'a>(
        &'a self,
        stream: &ControlExchange,
        scope: &RoundScope,
        deadline: Instant,
        kind: StreamKind,
        slot: &Reservation,
        running: &mut Option<RunningPath<'a>>,
        trace: &mut RoundTrace,
    ) -> io::Result<(MemberUdpPlan, Option<Recommendation>)> {
        let round = Round(rand::random());
        trace.start(round);
        let challenged_at = Instant::now();
        send(stream, &round.message(wire::CHALLENGE)).await?;
        let caller_remaining = round.read_budget(&receive(stream).await?, wire::OBSERVE)?;
        // The caller measured its remaining time after receiving our challenge.
        // Anchor it to the send, so time in transit cannot extend its deadline.
        let deadline = deadline.min(challenged_at + caller_remaining);
        slot.commit()?;
        *running = self.start_probes(kind)?;
        send(stream, &round.message(wire::OBSERVE)).await?;
        let traverse = kind != StreamKind::UdpPlan;
        trace.step("observation");
        // Dropping or cancelling the visitor's stream stops even a pending observation.
        let (local, remote) = tokio::try_join!(
            async {
                let local =
                    time::timeout_at(deadline, self.observe(scope, traverse, trace, deadline))
                        .await
                        .map_err(|_| io::ErrorKind::TimedOut)??;
                trace.step("peer-samples");
                Ok::<_, io::Error>(local)
            },
            async { round.evidence(&receive(stream).await?) },
        )?;
        trace.step("plan-commit");
        local.check()?;
        self.check_scope(scope)?;
        let (plan, recommendation) = make_plan(
            &mut self.owner.analyzer[self.index()]
                .lock()
                .expect("member UDP analyzer"),
            scope.authorization.clone(),
            &local.wire,
            &remote,
        );
        let (local_phase, peer_phase, fallback, disabled) =
            phases(plan.id, &local.wire, &remote, true)?;
        self.check_limits(&local_phase)?;
        let bound = deadline.min(local.expires_at());
        let budget = remaining(bound)?.min(phase_window([&local_phase, &peer_phase]));
        check_phase_time(budget, [&local_phase, &peer_phase])?;
        send(
            stream,
            &round.plan(
                &local.wire,
                plan.id,
                packet_limits(&local_phase, &peer_phase),
                budget,
            )?,
        )
        .await?;
        let accepted = round.read_budget(&receive(stream).await?, wire::ACCEPT)?;
        if accepted > budget {
            return Err(invalid("UDP plan acknowledgement exceeds proposed time"));
        }
        check_phase_time(accepted.min(remaining(bound)?), [&local_phase, &peer_phase])?;
        local.check()?;
        self.check_scope(scope)?;
        let deadline = bound.min(Instant::now() + accepted);
        send(stream, &round.message(wire::COMMITTED)).await?;
        if !traverse {
            stream.finish_send().await?;
        }
        Ok((
            MemberUdpPlan {
                round: round.0,
                id: plan.id,
                fallback,
                disabled,
                local_phase,
                peer_phase,
                execution_budget: accepted,
                deadline,
                coordinator: true,
                evidence: local,
                scope: scope.clone(),
            },
            recommendation,
        ))
    }

    fn check_limits(&self, phase: &PhasePlan) -> io::Result<()> {
        if packet_limit(phase) > self.config.peer_datagrams {
            return Err(busy());
        }
        Ok(())
    }

    fn allows(&self, url: &RelayUrl) -> bool {
        self.endpoint
            .inner
            .static_config
            .relay_resource_policy
            .allows(url, crate::endpoint::RelayResourceUse::Observation)
    }

    fn sources(&self) -> io::Result<Sources> {
        let limit = self.config.observations.min(MAX_OBSERVATIONS);
        let (raw_https, raw_qad, raw_stun) = match &self.config.live_sources {
            Some(provider) => provider(),
            None => (
                self.config.https.clone(),
                self.config.qad.clone(),
                self.config.stun.clone(),
            ),
        };
        let https: Vec<_> = if self.config.https_codec.is_some() {
            raw_https
                .iter()
                .filter(|url| self.allows(url))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let qad = RelayMap::from_iter(
            raw_qad
                .relays::<Vec<_>>()
                .into_iter()
                .filter(|relay| self.allows(&relay.url)),
        );
        let stun: Vec<_> = raw_stun
            .iter()
            .filter(|url| self.allows(url))
            .cloned()
            .collect();
        let count = https.len() + qad.len() + stun.len();
        if count == 0 && (!raw_https.is_empty() || !raw_qad.is_empty() || !raw_stun.is_empty()) {
            return Err(denied("no configured UDP observation source is permitted"));
        }
        if limit == 0 || self.config.peer_datagrams == 0 {
            return Err(busy());
        }
        Ok(Sources {
            https,
            qad_urls: qad.urls(),
            qad,
            stun,
        })
    }

    async fn observe(
        &self,
        scope: &RoundScope,
        traverse: bool,
        trace: &RoundTrace,
        deadline: Instant,
    ) -> io::Result<Evidence> {
        let sources = &scope.sources;
        let on_work = || {
            if traverse {
                *self.last_work.lock().expect("peer UDP pacing") =
                    Some((scope.generation.clone(), Instant::now()));
            }
        };
        let last_work = self.last_work.clone();
        let generation = scope.generation.clone();
        let qad_submission = crate::socket::transports::QadSubmission::new(move || {
            if traverse {
                *last_work.lock().expect("peer UDP pacing") = Some((generation, Instant::now()));
            }
        });
        let endpoint = &self.endpoint;
        let local_assisted = endpoint
            .inner
            .udp_local_candidates_for_binding(self.family, scope.binding);
        let has_loopback_ipv6_test_observer = self.family == iroh_relay::ObservationFamily::Ipv6
            && (scope.binding.ip().is_loopback()
                || endpoint
                    .bound_sockets()
                    .iter()
                    .any(|addr| self.family.matches(*addr) && addr.ip().is_loopback())
                || sources
                    .https
                    .iter()
                    .chain(&sources.qad_urls)
                    .chain(&sources.stun)
                    .any(|url| {
                        url.host_str() == Some("localhost")
                            || matches!(url.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback())
                    }));
        let has_usable_ipv6_local = self.family == iroh_relay::ObservationFamily::Ipv6
            && (has_loopback_ipv6_test_observer
                || local_assisted.iter().any(|addr| {
                    addr.ip().is_loopback()
                        || endpoint.classify_ip_scope(addr.ip()) == Some(crate::AddressScope::Public)
                }));
        let has_existing_fallback =
            SnapshotWire::existing_for_family(endpoint.udp_observation().get(), self.family)
                .is_ok_and(|w| !w.mapped.is_empty())
                || has_usable_ipv6_local;
        if self.family == iroh_relay::ObservationFamily::Ipv6 && !has_existing_fallback {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no global or loopback IPv6 interface for enhanced UDP traversal",
            ));
        }
        let sequence =
            if sources.https.is_empty() && sources.qad.is_empty() && sources.stun.is_empty() {
                None
            } else {
                let now = Instant::now();
                let total_remaining = deadline.saturating_duration_since(now);
                // Reserve ample round budget (>= 2.5s when available) for control offer/choose
                // and punch execution so blocked QAD/STUN servers (e.g. transparent proxy TUN)
                // cannot starve `HttpsObserve` / global-IPv6 fallback candidates.
                let max_obs_budget = if has_existing_fallback {
                    (total_remaining / 2).min(Duration::from_millis(2800))
                } else if total_remaining > Duration::from_secs(5) {
                    total_remaining
                        .saturating_sub(Duration::from_millis(2500))
                        .max(total_remaining / 2)
                        .min(Duration::from_millis(3200))
                } else {
                    total_remaining
                };
                let obs_deadline = (now + max_obs_budget).min(deadline);
                match endpoint
                    .inner
                    .observe_udp_mapping_round_for_family_with_https(
                        &sources.https,
                        self.config.https_codec.as_deref(),
                        &sources.qad,
                        &sources.stun,
                        self.family,
                        &on_work,
                        Some((
                            scope.binding,
                            scope.generation.clone(),
                            qad_submission,
                            Some(&self.round_generation),
                        )),
                        self.config.observations.min(MAX_OBSERVATIONS),
                        obs_deadline,
                    )
                    .await
                {
                    Ok(sequence) => Some(sequence),
                    Err(error) => ordered(Err(error))?,
                }
            };
        let (mut wire, observed) = match sequence.as_ref() {
            Some(sequence) => SnapshotWire::from_samples(sequence, 1)?,
            None => {
                let mut fallback = SnapshotWire::existing_for_family(
                    endpoint.udp_observation().get(),
                    self.family,
                )?;
                if fallback.mapped.is_empty()
                    && self.family == iroh_relay::ObservationFamily::Ipv6
                {
                    for candidate in &local_assisted {
                        if endpoint.classify_ip_scope(candidate.ip())
                            == Some(crate::AddressScope::Public)
                        {
                            fallback.mapped.push(*candidate);
                            if !fallback.local_ips.contains(&candidate.ip()) {
                                fallback.local_ips.push(candidate.ip());
                            }
                            break;
                        }
                    }
                }
                (fallback, StdInstant::now())
            }
        };
        wire.assisted = local_assisted;
        wire.validate()?;
        trace.samples(sequence.as_ref());
        tracing::debug!(
            stable_id = self.connection.stable_id(),
            samples = sequence
                .as_ref()
                .map_or(0, |sequence| sequence.samples.len()),
            "member UDP observation finished"
        );
        Ok(Evidence {
            wire,
            sequence,
            observed,
        })
    }
}

struct RunningPath<'a> {
    work: &'a MemberUdpPathWork,
    connection: &'a Connection,
    family: iroh_relay::ObservationFamily,
}

impl Drop for RunningPath<'_> {
    fn drop(&mut self) {
        let mut running = self.work.running
            [usize::from(self.family == iroh_relay::ObservationFamily::Ipv6)]
        .lock()
        .expect("member UDP path work");
        *running -= 1;
        if *running == 0 {
            self.connection
                .set_nat_traversal_probes_paused(self.family, false);
            self.work
                .unpaused
                .send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }
}

fn cooldown_deadline(
    started: Instant,
    interval: Duration,
    current: bool,
    now: Instant,
) -> Option<Instant> {
    let deadline = started.checked_add(interval)?;
    (current && now < deadline).then_some(deadline)
}

// Never advance this receiver: every stage and retained plan must compare
// against the same subscription, even if permission was restored in between.
#[derive(Debug, Clone)]
struct RoundRevision(Option<watch::Receiver<u64>>);

impl RoundRevision {
    fn check(&self) -> io::Result<()> {
        if let Some(rx) = &self.0
            && !matches!(rx.has_changed(), Ok(false))
        {
            return Err(denied("UDP authorization revision changed"));
        }
        Ok(())
    }

    async fn revoked(&self) -> io::Error {
        let Some(mut rx) = self.0.clone() else {
            return pending().await;
        };
        // Closing the authority also invalidates the round.
        let _ = rx.changed().await;
        denied("UDP authorization revision changed")
    }

    async fn read_hello(&self, stream: &ControlExchange, deadline: Instant) -> io::Result<Hello> {
        tokio::select! { biased;
            error = self.revoked() => Err(error),
            result = time::timeout_at(deadline, receive(stream)) => Hello::decode(&result??),
        }
    }
}

#[tokio::test]
async fn revision_and_closed_authority_cancel_without_polling() {
    let (tx, rx) = watch::channel(0);
    let round = RoundRevision(Some(rx));
    round.check().unwrap();
    tx.send_replace(1);
    tx.send_replace(2);
    let next_stage = round.clone();
    assert_eq!(
        round.revoked().await.kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        next_stage.check().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let fresh = RoundRevision(Some(tx.subscribe()));
    fresh.check().unwrap();
    drop(tx);
    assert_eq!(
        fresh.revoked().await.kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        fresh.check().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn cooldown_expires_at_the_work_deadline_or_binding_loss() {
    let start = Instant::now();
    let interval = Duration::from_secs(30);
    assert_eq!(
        cooldown_deadline(start, interval, true, start),
        Some(start + interval)
    );
    assert_eq!(cooldown_deadline(start, interval, false, start), None);
    assert_eq!(
        cooldown_deadline(start, interval, true, start + interval),
        None
    );
}

#[test]
fn live_interface_slot_survives_pruning() {
    let planner = Planner::default();
    let state = netwatch::interfaces::State::fake();
    let scope = crate::socket::binding_scope::BindingScope::for_binding(
        "192.168.0.189:2345".parse().unwrap(),
        false,
        &state,
    )
    .unwrap();
    let slot = planner.slot_for(scope.clone());
    planner.business_changed(1, true);
    assert_eq!(slot.business_count(), 1);
    assert!(Arc::ptr_eq(&slot, &planner.slot_for(scope)));
    drop(slot);
    planner.business_changed(1, false);
    assert!(planner.slots.lock().unwrap().is_empty());
}

fn ordered(result: io::Result<UdpMappingSequence>) -> io::Result<Option<UdpMappingSequence>> {
    match result {
        Ok(sequence) => Ok(Some(sequence)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
            ) =>
        {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Clone)]
struct RoundScope {
    revision: RoundRevision,
    authorization: LearningScope,
    binding: std::net::SocketAddr,
    generation: ObservationValidity,
    sources: Sources,
}

#[derive(Debug, Clone)]
struct Sources {
    https: Vec<RelayUrl>,
    qad_urls: Vec<RelayUrl>,
    qad: RelayMap,
    stun: Vec<RelayUrl>,
}

#[derive(Debug, Clone)]
struct Evidence {
    wire: SnapshotWire,
    sequence: Option<UdpMappingSequence>,
    observed: StdInstant,
}

impl Evidence {
    fn expires_at(&self) -> Instant {
        let end = self.observed + SNAPSHOT_LIFETIME;
        self.sequence
            .as_ref()
            .and_then(UdpMappingSequence::traversal_deadline)
            .map_or(end, |sample_end| end.min(sample_end.into()))
            .into()
    }

    fn check(&self) -> io::Result<()> {
        remaining(self.expires_at())?;
        if self
            .sequence
            .as_ref()
            .is_some_and(|sequence| !sequence.is_current_generation())
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "UDP observations changed",
            ));
        }
        Ok(())
    }
}

fn phases(
    id: BehaviorId,
    c_wire: &SnapshotWire,
    v_wire: &SnapshotWire,
    coordinator: bool,
) -> io::Result<(PhasePlan, PhasePlan, bool, bool)> {
    let paired = SnapshotWire::paired_views(c_wire, v_wire);
    let (c_feature, v_feature) = match &paired {
        Some((cv, vv)) => (Some(cv.feature()), Some(vv.feature())),
        None => (
            c_wire.view().map(|view| view.feature()),
            v_wire.view().map(|view| view.feature()),
        ),
    };
    let (c, v, fallback, disabled) = match (c_feature, v_feature) {
        (Some(c), Some(v)) => {
            if !initial_scores(c, v).iter().any(|entry| entry.id == id) {
                return Err(invalid(
                    "UDP mode and index do not apply to the round observations",
                ));
            }
            let (c, v) = behaviors(id, c, v).ok_or_else(|| invalid("unknown UDP behavior"))?;
            (c, v, false, false)
        }
        _ => {
            let expected = crate::endpoint::nat_plan::basic_plan(c_wire, v_wire);
            if id != expected.id {
                return Err(invalid(
                    "UDP mode and index do not apply to candidate-only evidence",
                ));
            }
            (expected.c, expected.v, true, expected.disabled)
        }
    };
    let c = PhasePlan::new(
        c,
        v.send_delay_ms,
        &v_wire.mapped,
        &v_wire.assisted,
        v_feature.map_or(0, |f| f.ports_difference),
    );
    let v = PhasePlan::new(
        v,
        c.behavior.send_delay_ms,
        &c_wire.mapped,
        &c_wire.assisted,
        c_feature.map_or(0, |f| f.ports_difference),
    );
    let (local, peer) = if coordinator { (c, v) } else { (v, c) };
    Ok((local, peer, fallback, disabled))
}

fn check_phase_time(budget: Duration, phases: [&PhasePlan; 2]) -> io::Result<()> {
    if phases
        .iter()
        .any(|phase| budget <= Duration::from_millis(phase.behavior.send_delay_ms.into()))
    {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "UDP plan delay exceeds remaining round",
        ));
    }
    Ok(())
}

fn phase_window([local, peer]: [&PhasePlan; 2]) -> Duration {
    Duration::from_millis(local.total_budget_ms.max(peer.total_budget_ms).into())
}

fn packet_limit(phase: &PhasePlan) -> usize {
    phase.peer_datagram_bound(usize::from(phase.behavior.listen_random) + 1)
}

fn packet_limits(c: &PhasePlan, v: &PhasePlan) -> [usize; 2] {
    [packet_limit(c), packet_limit(v)]
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

async fn send(stream: &ControlExchange, bytes: &[u8]) -> io::Result<()> {
    stream.send_message(WRAP, bytes).await
}

async fn receive(stream: &ControlExchange) -> io::Result<Vec<u8>> {
    let bytes = stream.recv_message(WRAP).await?;
    wire::check_error(&bytes)?;
    Ok(bytes)
}

async fn report_error(stream: &ControlExchange, error: &io::Error, confirm: bool) {
    if send(stream, &wire::error(error.kind())).await.is_ok() {
        if confirm {
            let _ = stream.finish_send_confirmed().await;
        } else {
            let _ = stream.finish_send().await;
        }
    }
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "enhanced UDP round allowance unavailable",
    )
}

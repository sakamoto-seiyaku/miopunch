//! Shared strict member connection coordination. Platform adapters own their
//! gates and candidate resources; this module owns negotiation and release.
use crate::control_protocol::AuthenticatedControl;
use futures_util::{
    FutureExt,
    future::{Either, FusedFuture},
};
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, ControlExchange, ControlMessageFormat},
};
use std::{
    future::{Future, poll_fn},
    io,
    pin::Pin,
    task::Poll,
};

#[doc(hidden)]
#[path = "connection_diagnostic.rs"]
pub mod connection_diagnostic;
use connection_diagnostic::AttemptLog;
use serde_json::{Value, json};

pub const MEMBER_ALPN: &[u8] = b"miopunch/session/member/1";
pub const ADMISSION_REQUEST_ALPN: &[u8] = b"miopunch/session/admission/1";
pub const PRECODE_REQUEST_ALPN: &[u8] = b"miopunch/session/precode/1";
pub const ADMISSION_RECEIPT_ALPN: &[u8] = b"miopunch/session/admission-receipt/1";
/// Restricted control for improvement or repair of an already living ordinary
/// member session. Both operations use the same binding/probe/commit exchange;
/// this control session never returns an ordinary handle.
pub const ACTIVE_IMPROVEMENT_ALPN: &[u8] = b"miopunch/session/improve/1";
pub const REPLICA_ALPN: &[u8] = b"miopunch/session/replica/1";
const FRAME_LEN: usize = 28;
pub const UDP: u8 = 1;
pub const TCP: u8 = 2;
pub const RELAY: u8 = 4;
pub const RTC: u8 = 8;
const CAPABILITIES: u8 = UDP | TCP | RELAY | RTC;

fn has_permitted_data_path(
    original: &Connection,
    permits: impl Fn(&TransportAddr) -> bool,
) -> bool {
    original
        .paths()
        .iter()
        .any(|path| permits(path.remote_addr()))
}

fn close_without_data_path(
    original: &Connection,
    log: AttemptLog,
    owner: &'static str,
    cause: &'static str,
) {
    let prior = original
        .close_with_previous_reason(0u32.into(), b"member connection has no permitted data path");
    log.event(
        "close",
        "invoked",
        json!({
            "owner":owner,"reason":cause,
            "priorCloseReason":connection_diagnostic::close_reason(prior.as_ref()),
        }),
    );
    if let Some(prior) = prior {
        log.connection_ended(&prior, None);
    } else {
        let reason = original
            .close_reason()
            .expect("connection was closed synchronously");
        log.connection_ended(&reason, Some(owner));
    }
}

#[cfg(any(feature = "rtc-probe", target_arch = "wasm32"))]
pub fn settle_path_withdrawal(
    original: &Connection,
    permits: impl Fn(&TransportAddr) -> bool,
    owner: &'static str,
    cause: &'static str,
) {
    if original.close_reason().is_none() && !has_permitted_data_path(original, permits) {
        let mut log = AttemptLog::new(AttemptRole::initial(original), cause);
        log.original = Some(original.stable_id());
        close_without_data_path(original, log, owner, cause);
    }
}

pub enum RepairFailure {
    Deferred,
    Retryable,
    Terminal,
}

/// Settle while the caller still owns the original M's repair reservation.
/// An open, permitted carrier can survive an outage longer than this attempt.
/// Fresh ACKs still belong to the separate path commit protocol.
pub fn settle_failed_repair(
    original: &Connection,
    attempt: &AttemptContext,
    failure: &io::Error,
    permits: impl Fn(&TransportAddr) -> bool,
    log: AttemptLog,
    owner: &'static str,
) -> RepairFailure {
    if let Some(reason) = original.close_reason() {
        log.connection_ended(&reason, None);
        return RepairFailure::Terminal;
    }
    if attempt.cancellation.is_cancelled()
        || crate::session_maintenance::MaintenanceDeferral::from_error(failure).is_some()
    {
        return RepairFailure::Deferred;
    }
    let has_data = has_permitted_data_path(original, permits);
    if let Some(reason) = original.close_reason() {
        log.connection_ended(&reason, None);
        RepairFailure::Terminal
    } else if has_data {
        RepairFailure::Retryable
    } else if attempt.cancellation.is_cancelled() {
        RepairFailure::Deferred
    } else {
        close_without_data_path(original, log, owner, "repair_no_surviving_data_path");
        RepairFailure::Terminal
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SessionPurpose {
    MemberBusiness = 1,
    AdmissionRequest = 2,
    Replica = 3,
    ActiveImprovement = 4,
}
impl SessionPurpose {
    pub fn alpn(self) -> &'static [u8] {
        match self {
            Self::MemberBusiness => MEMBER_ALPN,
            Self::AdmissionRequest => ADMISSION_REQUEST_ALPN,
            Self::Replica => REPLICA_ALPN,
            Self::ActiveImprovement => ACTIVE_IMPROVEMENT_ALPN,
        }
    }
    pub fn from_alpn(alpn: &[u8]) -> Option<Self> {
        match alpn {
            MEMBER_ALPN
            | crate::member_service::FUSED_MEMBER_ALPN
            | crate::file_transfer::FILE_ALPN
            | crate::forwarding::TCP_ALPN
            | crate::forwarding::UDP_ALPN
            | crate::web::WEB_ALPN
            | crate::terminal::TERMINAL_ALPN
            | crate::service_policy::POLICY_ALPN
            | crate::device_operation::DEVICE_ALPN
            | crate::credential_custody::CUSTODY_ALPN => Some(Self::MemberBusiness),
            other if crate::clipboard::CLIPBOARD_ALPNS.contains(&other) => {
                Some(Self::MemberBusiness)
            }
            ADMISSION_REQUEST_ALPN | PRECODE_REQUEST_ALPN | ADMISSION_RECEIPT_ALPN => {
                Some(Self::AdmissionRequest)
            }
            REPLICA_ALPN => Some(Self::Replica),
            ACTIVE_IMPROVEMENT_ALPN => Some(Self::ActiveImprovement),
            _ => None,
        }
    }
    pub(crate) fn requires_data(self) -> bool {
        !matches!(self, Self::AdmissionRequest | Self::ActiveImprovement)
    }
    fn label(self) -> &'static str {
        match self {
            Self::MemberBusiness => "member-business",
            Self::AdmissionRequest => "admission-request",
            Self::Replica => "replica",
            Self::ActiveImprovement => "active-improvement",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Platform {
    Native = 1,
    Browser = 2,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AttemptRole {
    Initiator = 1,
    Responder = 2,
}
impl AttemptRole {
    pub fn initial(connection: &(impl AuthenticatedControl + ?Sized)) -> Self {
        if connection.side().is_client() {
            Self::Initiator
        } else {
            Self::Responder
        }
    }
    fn opposite(self) -> Self {
        match self {
            Self::Initiator => Self::Responder,
            Self::Responder => Self::Initiator,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RtcRole {
    None = 0,
    Offerer = 1,
    Answerer = 2,
}
impl RtcRole {
    pub fn for_attempt(role: AttemptRole, supported: bool) -> Self {
        if !supported {
            Self::None
        } else {
            match role {
                AttemptRole::Initiator => Self::Offerer,
                AttemptRole::Responder => Self::Answerer,
            }
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct RuntimeCapabilities {
    pub runtime: Platform,
    pub supported: u8,
    pub permitted: u8,
    pub rtc_role: RtcRole,
}
impl RuntimeCapabilities {
    fn validate(self, role: AttemptRole) -> io::Result<()> {
        if self.supported & !CAPABILITIES != 0
            || self.permitted & !self.supported != 0
            || (self.supported & RTC == 0 && self.rtc_role != RtcRole::None)
            || (self.supported & RTC != 0 && self.rtc_role != RtcRole::for_attempt(role, true))
            || (self.runtime == Platform::Browser && self.supported & (UDP | TCP) != 0)
        {
            return Err(ControlFailure::InvalidControl.into_io());
        }
        Ok(())
    }
}

/// Private negotiation identity for one attempt on one original M. Initial
/// connect uses its initiator; future improvements can pass another role.
#[derive(Clone, Copy, Debug)]
pub struct ProtectedAttempt {
    id: [u8; 16],
    pub role: AttemptRole,
    pub rtc_role: RtcRole,
    pub local_runtime: Platform,
    pub peer_runtime: Platform,
    pub mutual: u8,
    pub log: AttemptLog,
    pub deadline: n0_future::time::Instant,
}
impl ProtectedAttempt {
    pub fn id_hex(self) -> String {
        hex::encode(self.id)
    }
    pub fn matches(self, id: &str) -> bool {
        id == self.id_hex()
    }
    pub(crate) fn quic_dialer(
        self,
        endpoint: &Endpoint,
        connection: &Connection,
    ) -> iroh_base::EndpointId {
        self.quic_dialer_for(endpoint.id(), connection)
    }
    pub fn quic_dialer_for(
        self,
        local: iroh_base::EndpointId,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> iroh_base::EndpointId {
        if connection.side().is_client() {
            local
        } else {
            connection.remote_id()
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum PathPlan {
    ExistingDirect,
    ExistingRelay,
    Rtc,
    Relay,
    Native { tcp: bool, udp: bool },
}
impl ProtectedAttempt {
    fn plans(
        self,
        connection: &(impl AuthenticatedControl + ?Sized),
        direct: Option<&(TransportAddr, u8)>,
        relay: Option<&TransportAddr>,
    ) -> io::Result<Vec<PathPlan>> {
        let _ = connection;
        if direct.is_some_and(|(_, capability)| self.mutual & capability != 0) {
            return Ok(vec![PathPlan::ExistingDirect]);
        }
        if self.mutual & RELAY != 0 && relay.is_some() {
            return Ok(vec![PathPlan::ExistingRelay]);
        }
        let mut plans = Vec::new();
        if self.mutual & RELAY != 0 {
            plans.push(PathPlan::Relay);
        }
        if self.local_runtime == Platform::Native && self.peer_runtime == Platform::Native {
            if self.mutual & (UDP | TCP) != 0 {
                plans.push(PathPlan::Native {
                    tcp: self.mutual & TCP != 0,
                    udp: self.mutual & UDP != 0,
                });
            }
        } else if self.mutual & RTC != 0 {
            plans.push(PathPlan::Rtc);
        }
        if plans.is_empty() {
            Err(ControlFailure::DataPathUnavailable.into_io())
        } else {
            Ok(plans)
        }
    }
}

/// Platform adapter seam. Capability and authorization checks do not grant
/// membership. Preparation returns an exact, connection-owned candidate.
pub trait MemberPathAdapter<C: AuthenticatedControl + ?Sized = Connection> {
    fn capabilities(&self, role: AttemptRole) -> RuntimeCapabilities;
    /// Installed one-hop relay clients can be learned from this exact M,
    /// without advertising an uninstalled transport as a node capability.
    fn capabilities_for(&self, _connection: &C, role: AttemptRole) -> RuntimeCapabilities {
        self.capabilities(role)
    }
    fn existing_relay(&self, connection: &C) -> Option<TransportAddr> {
        connection
            .paths()
            .iter()
            .filter(|path| path.is_relay())
            .max_by_key(|path| path.is_selected())
            .map(|path| path.remote_addr().clone())
    }
    fn authorization_revision(&self, connection: &C, purpose: SessionPurpose) -> io::Result<u64>;
    fn committed(&self, _connection: &C, _report: serde_json::Value) {}
    // Bounded local diagnostics only; this callback cannot influence commit.
    fn active_diagnostic(&self, _original: &C, _control: &C, _stage: &'static str) {}
    /// An optional Native fixture yield after real authenticated Ready input.
    /// Default adapters introduce no hold and no change to the wire protocol.
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miopunch-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    fn after_actual_ready_input_fixture<'a>(
        &'a self,
        _original: usize,
        _control: usize,
        _stream: String,
        _frame: &'a [u8],
        _deadline: n0_future::time::Instant,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        async { Ok(()) }
    }
    /// Register a successfully released ordinary M with the existing
    /// maintenance owner.  Implementations store only a weak handle.
    fn register_original(&self, _connection: &C) {}
    fn existing_direct(&self, connection: &C) -> Option<(TransportAddr, u8)> {
        let paths = connection.paths();
        paths
            .iter()
            .filter(|path| path.is_ip())
            .max_by_key(|path| path.is_selected())
            .map(|path| (path.remote_addr().clone(), UDP))
    }
    fn check<'a>(
        &'a self,
        connection: &'a C,
        purpose: SessionPurpose,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a;
    fn prepare<'a>(
        &'a self,
        endpoint: Option<&'a Endpoint>,
        connection: &'a C,
        attempt: ProtectedAttempt,
        plan: PathPlan,
    ) -> impl Future<Output = io::Result<PreparedPath>> + Send + 'a;

    /// Prepare a candidate on an existing M while signalling on the distinct
    /// restricted C.  Native/browser adapters override this for RTC; the
    /// default keeps future direct adapters on the same exact-M seam.
    fn prepare_active<'a>(
        &'a self,
        endpoint: Option<&'a Endpoint>,
        original: &'a C,
        control: &'a C,
        attempt: ProtectedAttempt,
        plan: PathPlan,
    ) -> impl Future<Output = io::Result<PreparedPath>> + Send + 'a {
        let _ = (endpoint, original, control, attempt, plan);
        async { Err(ControlFailure::DataPathUnavailable.into_io()) }
    }
}

type Retain = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> + Send>;
/// A live exact route and fresh original-M proof, with candidate-only rollback.
/// Native preparation may defer its retain until bilateral readiness. RTC
/// adapters retain their existing lease behavior and return their sealed probe.
pub struct PreparedPath {
    stable_id: usize,
    pub route: TransportAddr,
    pub path_id: Option<String>,
    watermark: u64,
    pub acknowledged: Option<Box<dyn Fn() -> io::Result<bool> + Send + Sync>>,
    current: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
    retain: Option<Retain>,
    pub rollback: Option<Box<dyn FnOnce() + Send>>,
    commit: Option<Box<dyn FnOnce() + Send>>,
    pub log: Option<AttemptLog>,
}
impl PreparedPath {
    pub fn candidate(
        connection: &(impl AuthenticatedControl + ?Sized),
        route: TransportAddr,
        current: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            stable_id: connection.stable_id(),
            route,
            path_id: None,
            watermark: 0,
            acknowledged: None,
            current: Box::new(current),
            retain: None,
            rollback: None,
            commit: None,
            log: None,
        }
    }
    pub fn with_proof(
        mut self,
        path_id: String,
        watermark: u64,
        acknowledged: impl Fn() -> io::Result<bool> + Send + Sync + 'static,
    ) -> Self {
        self.path_id = Some(path_id);
        self.watermark = watermark;
        self.acknowledged = Some(Box::new(acknowledged));
        self
    }
    pub fn with_exact_path_id(mut self, path_id: String) -> Self {
        self.path_id = Some(path_id);
        self
    }
    pub fn with_retain(
        mut self,
        retain: impl FnOnce() -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> + Send + 'static,
    ) -> Self {
        self.retain = Some(Box::new(retain));
        self
    }
    pub fn with_rollback(mut self, rollback: impl FnOnce() + Send + 'static) -> Self {
        self.rollback = Some(Box::new(rollback));
        self
    }
    pub fn with_commit(mut self, commit: impl FnOnce() + Send + 'static) -> Self {
        self.commit = Some(Box::new(commit));
        self
    }
    fn committed(&mut self) {
        if let Some(commit) = self.commit.take() {
            commit();
        }
        self.rollback = None;
    }
    pub fn check(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        require_ack: bool,
    ) -> io::Result<()> {
        if connection.stable_id() != self.stable_id || connection.close_reason().is_some() {
            return Err(ControlFailure::DataPathUnavailable.into_io());
        }
        (self.current)()?;
        if !connection.paths().iter().any(|path| {
            path.remote_addr() == &self.route
                && self
                    .path_id
                    .as_ref()
                    .is_none_or(|id| path.id().to_string() == *id)
        }) {
            return Err(ControlFailure::DataPathUnavailable.into_io());
        }
        if require_ack && !matches!(self.acknowledged.as_ref().map(|ack| ack()), Some(Ok(true))) {
            return Err(ControlFailure::DataPathUnavailable.into_io());
        }
        Ok(())
    }
}
impl Drop for PreparedPath {
    fn drop(&mut self) {
        if let Some(rollback) = self.rollback.take() {
            let phase = self
                .log
                .map(|log| log.phase("rollback", json!({"pathId":self.path_id})));
            rollback();
            if let Some(phase) = phase {
                phase.finish("invoked");
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AttemptContext {
    pub deadline: n0_future::time::Instant,
    pub cancellation: tokio_util::sync::CancellationToken,
}
impl AttemptContext {
    pub fn new(
        deadline: n0_future::time::Instant,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            deadline,
            cancellation,
        }
    }
    fn child(&self) -> Self {
        Self::new(self.deadline, self.cancellation.child_token())
    }

    fn child_with_deadline(&self, deadline: n0_future::time::Instant) -> Self {
        Self::new(deadline.min(self.deadline), self.cancellation.child_token())
    }

    pub async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, ConnectError>>,
    ) -> Result<T, ConnectError> {
        let cancelled = self.cancellation.cancelled().fuse();
        let work = work.fuse();
        futures_util::pin_mut!(cancelled, work);
        n0_future::time::timeout(self.deadline.saturating_duration_since(n0_future::time::Instant::now()),async {
            futures_util::select_biased! { _=cancelled => Err(ConnectError::Cancelled), result=work=>result }
        }).await.unwrap_or(Err(ConnectError::DeadlineExceeded))
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("identity or admission rejected")]
    IdentityOrAdmissionRejected,
    #[error("unified connection protocol unsupported")]
    ProtocolUnsupported,
    #[error("invalid protected connection control")]
    InvalidControl,
    #[error("no currently permitted data path")]
    DataPathUnavailable,
    #[error("enhanced path preparation deferred (peer={remote})")]
    PathDeferred { remote: bool },
    #[error("local NAT budget rejected path preparation: {0}")]
    LocalNatBudget(String),
    #[error("connection deadline exceeded")]
    DeadlineExceeded,
    #[error("connection attempt cancelled")]
    Cancelled,
    #[error("connection transport failed: {0}")]
    Transport(String),
}
impl ConnectError {
    fn from_connecting(error: iroh::endpoint::ConnectingError) -> Self {
        use iroh::endpoint::ConnectingError;
        match error {
            ConnectingError::AttemptCancelled { .. } => Self::Cancelled,
            ConnectingError::AttemptTimedOut { .. } => Self::DeadlineExceeded,
            ConnectingError::ConnectionError {
                source: iroh::endpoint::ConnectionError::ApplicationClosed(_),
                ..
            } => Self::DataPathUnavailable,
            ConnectingError::LocallyRejected { .. } => Self::IdentityOrAdmissionRejected,
            ConnectingError::AdmissionFailed { reason, .. }
            | ConnectingError::DataPathUnavailable { reason, .. } => Self::from_admission(&reason),
            _ => Self::Transport(error.to_string()),
        }
    }

    fn from_admission(error: &io::Error) -> Self {
        use crate::session_maintenance::{LocalNatBudgetError, MaintenanceDeferral};

        if let Some(cause) = MaintenanceDeferral::from_error(error) {
            return Self::PathDeferred {
                remote: matches!(cause, MaintenanceDeferral::Remote),
            };
        }
        if LocalNatBudgetError::is_local_limit(error) {
            return Self::LocalNatBudget(error.to_string());
        }
        match ControlFailure::from_io(error) {
            Some(ControlFailure::ProtocolUnsupported) => Self::ProtocolUnsupported,
            Some(ControlFailure::InvalidControl) => Self::InvalidControl,
            Some(ControlFailure::IdentityOrAdmissionRejected) => Self::IdentityOrAdmissionRejected,
            Some(ControlFailure::DeadlineExceeded) => Self::DeadlineExceeded,
            Some(ControlFailure::DataPathUnavailable | ControlFailure::Active(_)) => {
                Self::DataPathUnavailable
            }
            None => match error.kind() {
                io::ErrorKind::TimedOut => Self::DeadlineExceeded,
                io::ErrorKind::Interrupted => Self::Cancelled,
                io::ErrorKind::PermissionDenied => Self::IdentityOrAdmissionRejected,
                _ => Self::DataPathUnavailable,
            },
        }
    }
}
pub enum ContactDialFailure {
    Unavailable(ConnectError),
    Terminal(ConnectError),
}
impl ContactDialFailure {
    pub fn error(&self) -> &ConnectError {
        match self {
            Self::Terminal(error) | Self::Unavailable(error) => error,
        }
    }

    fn into_error(self) -> ConnectError {
        match self {
            Self::Unavailable(error) | Self::Terminal(error) => error,
        }
    }
}
// The two platform owners share contact selection without widening the
// restricted endpoint into an ordinary endpoint.
#[derive(Clone)]
enum EndpointAccess {
    Ordinary(Endpoint),
    Restricted(iroh::endpoint::RestrictedEndpoint),
}
impl EndpointAccess {
    fn custom_addrs(&self) -> Vec<iroh_base::CustomAddr> {
        match self {
            Self::Ordinary(e) => e.custom_addrs(),
            Self::Restricted(e) => e.custom_addrs(),
        }
    }
    async fn remote_info(&self, id: iroh::EndpointId) -> Option<iroh::endpoint::RemoteInfo> {
        match self {
            Self::Ordinary(e) => e.remote_info(id).await,
            Self::Restricted(e) => e.remote_info(id).await,
        }
    }
}

pub enum ConnectionDelivery {
    Business(Connection),
    Control(crate::control_protocol::ControlOwner),
}
impl ConnectionDelivery {
    pub fn stable_id(&self) -> usize {
        match self {
            Self::Business(c) => c.stable_id(),
            Self::Control(c) => c.stable_id(),
        }
    }

    pub fn business(self) -> Result<Connection, ConnectError> {
        match self {
            Self::Business(c) => Ok(c),
            Self::Control(c) => {
                c.close(0u32.into(), b"business delivery required");
                Err(ConnectError::InvalidControl)
            }
        }
    }
    pub fn control(self) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        match self {
            Self::Control(c) => Ok(c),
            Self::Business(c) => {
                c.close(0u32.into(), b"control delivery required");
                Err(ConnectError::InvalidControl)
            }
        }
    }
    fn alpn(&self) -> &[u8] {
        match self {
            Self::Business(c) => c.alpn(),
            Self::Control(c) => c.alpn(),
        }
    }
    pub fn close(&self, reason: &[u8]) {
        match self {
            Self::Business(c) => c.close(0u32.into(), reason),
            Self::Control(c) => c.close(0u32.into(), reason),
        }
    }
}

#[doc(hidden)]
pub struct QualifiedRoute {
    pub delivery: ConnectionDelivery,
    pub log: AttemptLog,
}

impl QualifiedRoute {
    fn deliver(self, purpose: SessionPurpose) -> ConnectionDelivery {
        self.log.event(
            "dial-delivered",
            "succeeded",
            json!({"purpose":purpose.label()}),
        );
        self.delivery
    }

    fn discard(self) {
        self.delivery.close(b"qualified route not selected");
        self.log.event("dial-discarded", "cancelled", Value::Null);
    }
}

/// Poll both groups before choosing. A terminal rejection takes precedence
/// over a ready success, and two ready successes favor the first group.
fn stage_budget_share(
    attempt: &AttemptContext,
    later_stages: u32,
    now: n0_future::time::Instant,
) -> Result<(n0_future::time::Instant, Option<std::time::Duration>), ContactDialFailure> {
    if attempt.cancellation.is_cancelled() {
        return Err(ContactDialFailure::Terminal(ConnectError::Cancelled));
    }
    let remaining = attempt.deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded));
    }
    if later_stages == 0 {
        return Ok((attempt.deadline, None));
    }
    let share = remaining / later_stages.saturating_add(1);
    if share.is_zero() {
        return Err(ContactDialFailure::Unavailable(
            ConnectError::DeadlineExceeded,
        ));
    }
    Ok((now + share, Some(share)))
}

async fn run_contact_stage<T, F, Fut>(
    attempt: &AttemptContext,
    later_stages: u32,
    work: F,
) -> Result<T, ContactDialFailure>
where
    F: FnOnce(AttemptContext) -> Fut,
    Fut: Future<Output = Result<T, ContactDialFailure>>,
{
    let now = n0_future::time::Instant::now();
    let (stage_deadline, share) = stage_budget_share(attempt, later_stages, now)?;
    let stage_attempt = attempt.child_with_deadline(stage_deadline);
    let cancellation = stage_attempt.cancellation.drop_guard_ref();
    let stage_future = work(stage_attempt.clone());
    let outcome = match share {
        Some(limit) => match n0_future::time::timeout(limit, stage_future).await {
            Ok(result) => result,
            Err(_) => {
                if attempt.cancellation.is_cancelled() {
                    Err(ContactDialFailure::Terminal(ConnectError::Cancelled))
                } else if n0_future::time::Instant::now() >= attempt.deadline {
                    Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded))
                } else {
                    Err(ContactDialFailure::Unavailable(
                        ConnectError::DeadlineExceeded,
                    ))
                }
            }
        },
        None => stage_future.await,
    };
    match outcome {
        Ok(value) => {
            cancellation.disarm();
            Ok(value)
        }
        Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded))
            if later_stages > 0
                && !attempt.cancellation.is_cancelled()
                && n0_future::time::Instant::now() < attempt.deadline =>
        {
            Err(ContactDialFailure::Unavailable(
                ConnectError::DeadlineExceeded,
            ))
        }
        Err(error) => Err(error),
    }
}

#[doc(hidden)]
pub async fn race_contact_routes(
    (active_attempt, active): (
        &AttemptContext,
        impl Future<Output = Result<QualifiedRoute, ContactDialFailure>>,
    ),
    (relay_attempt, relay): (
        &AttemptContext,
        impl Future<Output = Result<QualifiedRoute, ContactDialFailure>>,
    ),
) -> Result<QualifiedRoute, ContactDialFailure> {
    use ContactDialFailure::{Terminal, Unavailable};
    use Poll::{Pending, Ready};

    let active_cancel = active_attempt.cancellation.drop_guard_ref();
    let relay_cancel = relay_attempt.cancellation.drop_guard_ref();
    let active = active.fuse();
    let relay = relay.fuse();
    futures_util::pin_mut!(active, relay);
    let mut last_unavailable = None;
    let selected = poll_fn(|cx| {
        let active_result = active.as_mut().poll(cx);
        if let Ready(Err(Terminal(error))) = active_result {
            return Ready(Err(Terminal(error)));
        }
        match (active_result, relay.as_mut().poll(cx)) {
            (active_result, Ready(Err(Terminal(error)))) => {
                if let Ready(Ok(route)) = active_result {
                    route.discard();
                }
                Ready(Err(Terminal(error)))
            }
            (Ready(Ok(active)), relay_result) => {
                if let Ready(Ok(relay)) = relay_result {
                    relay.discard();
                }
                Ready(Ok(Either::Left(active)))
            }
            (_, Ready(Ok(relay))) => Ready(Ok(Either::Right(relay))),
            (active_result, relay_result) => {
                for result in [active_result, relay_result] {
                    if let Ready(Err(Unavailable(error))) = result {
                        last_unavailable = Some(error);
                    }
                }
                if active.is_terminated() && relay.is_terminated() {
                    Ready(Err(Unavailable(
                        last_unavailable
                            .take()
                            .unwrap_or(ConnectError::DataPathUnavailable),
                    )))
                } else {
                    Pending
                }
            }
        }
    })
    .await?;
    Ok(match selected {
        Either::Left(route) => {
            active_cancel.disarm();
            route
        }
        Either::Right(route) => {
            relay_cancel.disarm();
            route
        }
    })
}

/// An incoming attempt from either platform owner, preserving its capability.
/// Neither variant exposes an early connection or converts between endpoints.
pub enum CoordinatedIncoming {
    Ordinary(iroh::endpoint::Incoming),
    Restricted(iroh::endpoint::RestrictedIncoming),
}
impl From<iroh::endpoint::Incoming> for CoordinatedIncoming {
    fn from(v: iroh::endpoint::Incoming) -> Self {
        Self::Ordinary(v)
    }
}
impl From<iroh::endpoint::RestrictedIncoming> for CoordinatedIncoming {
    fn from(v: iroh::endpoint::RestrictedIncoming) -> Self {
        Self::Restricted(v)
    }
}
impl CoordinatedIncoming {
    fn accept(self) -> Result<CoordinatedAccepting, iroh::endpoint::ConnectionError> {
        match self {
            Self::Ordinary(i) => i.accept().map(CoordinatedAccepting::Ordinary),
            Self::Restricted(i) => i.accept().map(CoordinatedAccepting::Restricted),
        }
    }
}
/// TLS classification preserves the original incoming deadline and capability.
pub enum CoordinatedAccepting {
    Ordinary(iroh::endpoint::Accepting),
    Restricted(iroh::endpoint::RestrictedAccepting),
}
impl From<iroh::endpoint::Accepting> for CoordinatedAccepting {
    fn from(v: iroh::endpoint::Accepting) -> Self {
        Self::Ordinary(v)
    }
}
impl From<iroh::endpoint::RestrictedAccepting> for CoordinatedAccepting {
    fn from(v: iroh::endpoint::RestrictedAccepting) -> Self {
        Self::Restricted(v)
    }
}
impl CoordinatedAccepting {
    fn with_attempt(self, attempt: &AttemptContext) -> Self {
        match self {
            Self::Ordinary(a) => Self::Ordinary(
                a.with_caller_deadline(attempt.deadline)
                    .with_attempt_cancellation(attempt.cancellation.clone()),
            ),
            Self::Restricted(a) => Self::Restricted(
                a.with_caller_deadline(attempt.deadline)
                    .with_attempt_cancellation(attempt.cancellation.clone()),
            ),
        }
    }
    async fn alpn(&mut self) -> Result<Vec<u8>, iroh::endpoint::AlpnError> {
        match self {
            Self::Ordinary(a) => a.alpn().await,
            Self::Restricted(a) => a.alpn().await,
        }
    }
    async fn deliver(
        self,
        control_only: bool,
    ) -> Result<ConnectionDelivery, iroh::endpoint::ConnectingError> {
        use crate::control_protocol::OwnedControl;
        match self {
            Self::Ordinary(a) => a.await.map(|c| {
                if control_only {
                    ConnectionDelivery::Control(c.retain_control())
                } else {
                    ConnectionDelivery::Business(c)
                }
            }),
            Self::Restricted(a) if control_only => a
                .into_control()
                .await
                .map(|c| ConnectionDelivery::Control(std::sync::Arc::new(c).retain_control())),
            Self::Restricted(a) => a.await.map(ConnectionDelivery::Business),
        }
    }
}

#[derive(Clone)]
pub struct BackgroundRelayRace {
    pub preferred: Option<TransportAddr>,
}

/// Native contact hints consulted and updated by the shared coordinator.
#[cfg(not(target_arch = "wasm32"))]
pub trait MemberContactBook: Send + Sync {
    fn candidates(
        self: std::sync::Arc<Self>,
        peer: iroh::EndpointId,
    ) -> Pin<
        Box<
            dyn Future<Output = io::Result<Vec<(TransportAddr, iroh::endpoint::MemberDialSource)>>>
                + Send,
        >,
    >;

    fn observe_async<'a>(
        self: std::sync::Arc<Self>,
        connection: &'a Connection,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

#[derive(Clone)]
pub struct ConnectionCoordinator {
    endpoint: EndpointAccess,
    permitted: u8,
    contact_ids: Vec<u64>,
    member_contact_id: Option<u64>,
    member_data_id: Option<u64>,
    member_relay_fallbacks: Option<Vec<TransportAddr>>,
    background_relay_race: Option<BackgroundRelayRace>,
    #[cfg(not(target_arch = "wasm32"))]
    migration: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    #[cfg(not(target_arch = "wasm32"))]
    member_contacts: Option<std::sync::Arc<dyn MemberContactBook>>,
}
impl ConnectionCoordinator {
    /// Explicit laboratory owner for an independently admitted Native endpoint.
    /// Endpoint admission hooks and resource checks still qualify every route.
    /// This does not install a scheduler or change normal SDK startup defaults.
    #[cfg(feature = "nat-lab-test-hooks")]
    pub fn relay_comparison_fixture(
        endpoint: iroh::endpoint::RestrictedEndpoint,
        udp_enabled: bool,
    ) -> Self {
        Self::new_restricted(endpoint, RELAY | if udp_enabled { UDP } else { 0 }, vec![])
    }

    pub(crate) fn new(endpoint: Endpoint, permitted: u8, contact_ids: Vec<u64>) -> Self {
        Self {
            endpoint: EndpointAccess::Ordinary(endpoint),
            permitted,
            contact_ids,
            member_contact_id: None,
            member_data_id: None,
            member_relay_fallbacks: None,
            background_relay_race: None,
            #[cfg(not(target_arch = "wasm32"))]
            migration: None,
            #[cfg(not(target_arch = "wasm32"))]
            member_contacts: None,
        }
    }
    pub fn new_restricted(
        endpoint: iroh::endpoint::RestrictedEndpoint,
        permitted: u8,
        contact_ids: Vec<u64>,
    ) -> Self {
        Self {
            endpoint: EndpointAccess::Restricted(endpoint),
            permitted,
            contact_ids,
            member_contact_id: None,
            member_data_id: None,
            member_relay_fallbacks: None,
            background_relay_race: None,
            #[cfg(not(target_arch = "wasm32"))]
            migration: None,
            #[cfg(not(target_arch = "wasm32"))]
            member_contacts: None,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_member_contacts(
        mut self,
        contacts: Option<std::sync::Arc<dyn MemberContactBook>>,
    ) -> Self {
        self.member_contacts = contacts;
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_migration(
        mut self,
        context: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        self.migration = context;
        self
    }

    /// The native resource owner supplies the installed member contact carrier.
    /// Browser callers have no member adapter and retain None.
    pub fn with_member_contact(mut self, id: u64) -> Self {
        self.member_contact_id = Some(id);
        self
    }
    /// Separate from member signaling: only an installed, currently
    /// advertised data adapter may enter the relay tier.
    pub fn with_member_data(mut self, id: u64) -> Self {
        if self.permitted & RELAY != 0
            && self
                .endpoint
                .custom_addrs()
                .iter()
                .any(|address| address.id() == id)
        {
            self.member_data_id = Some(id);
            if !self.contact_ids.contains(&id) {
                self.contact_ids.push(id);
            }
        }
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_member_relay_fallbacks(mut self, routes: Vec<TransportAddr>) -> Self {
        self.member_relay_fallbacks = Some(routes);
        self
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_background_relay_race(mut self, race: Option<BackgroundRelayRace>) -> Self {
        self.background_relay_race = race;
        self
    }
    #[doc(hidden)]
    pub async fn dial(
        &self,
        target: iroh::EndpointAddr,
        purpose: SessionPurpose,
        attempt: &AttemptContext,
        wire_alpn: &[u8],
        control_only: bool,
        log: AttemptLog,
    ) -> Result<QualifiedRoute, ContactDialFailure> {
        self.dial_with_caller_deadline(
            target,
            purpose,
            attempt,
            wire_alpn,
            control_only,
            log,
            attempt.deadline,
        )
        .await
    }

    async fn dial_with_caller_deadline(
        &self,
        target: iroh::EndpointAddr,
        purpose: SessionPurpose,
        attempt: &AttemptContext,
        wire_alpn: &[u8],
        control_only: bool,
        mut log: AttemptLog,
        caller_deadline: n0_future::time::Instant,
    ) -> Result<QualifiedRoute, ContactDialFailure> {
        if SessionPurpose::from_alpn(wire_alpn) != Some(purpose) {
            return Err(ContactDialFailure::Terminal(
                ConnectError::ProtocolUnsupported,
            ));
        }
        if attempt.cancellation.is_cancelled() {
            return Err(ContactDialFailure::Terminal(ConnectError::Cancelled));
        }
        if n0_future::time::Instant::now() >= attempt.deadline {
            return Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded));
        }
        // Public contact may supply a set of transports for one QUIC dial.
        // Do not print relay URLs or arbitrary custom transport addresses.
        let routes: Vec<_> = target
            .addrs
            .iter()
            .map(|address| match address {
                TransportAddr::Ip(address) => json!({"kind":"ip","address":address}),
                TransportAddr::Relay(url) => {
                    json!({"kind":"relay","host":url.host_str(),"port":url.port_or_known_default()})
                }
                TransportAddr::Custom(route) => json!({
                    "kind":if Some(route.id()) == self.member_data_id { "member_data" }
                        else if Some(route.id()) == self.member_contact_id { "member_contact" }
                        else { "custom" },
                    "transportId":route.id().to_string(),
                }),
                _ => json!({"kind":"unknown"}),
            })
            .collect();
        let phase = log.phase("route-dial", json!({
            "routeMode":if routes.len() == 1 {"explicit"} else {"mapped_contact"},
            "routeHints":routes,
            "purpose":purpose.label(),
            "budgetMs":attempt.deadline.saturating_duration_since(n0_future::time::Instant::now()).as_millis() as u64,
        }));
        use iroh::endpoint::{ConnectWithOptsError, ConnectingError};
        let mut options = iroh::endpoint::ConnectOptions::new()
            // Route scheduling can use a shorter share, while the connection
            // retains the caller's original absolute deadline.
            .with_caller_deadline(caller_deadline)
            .with_attempt_cancellation(attempt.cancellation.clone())
            .with_diagnostic_dial(log.local_id, phase.id());
        if wire_alpn == crate::clipboard::CLIPBOARD_ALPNS[0] {
            options = options.with_additional_alpns(
                crate::clipboard::CLIPBOARD_ALPNS[1..]
                    .iter()
                    .map(|alpn| alpn.to_vec())
                    .collect(),
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(context) = &self.migration {
            options = options.with_application_context(context.clone());
        }
        if let Some(route) = target.addrs.iter().next()
            && target.addrs.len() == 1
        {
            options = options.with_bootstrap_route(route.clone());
        }
        use crate::control_protocol::OwnedControl;
        let setup_error = |error: ConnectWithOptsError| match error {
            ConnectWithOptsError::LocallyRejected { .. } => {
                ContactDialFailure::Terminal(ConnectError::IdentityOrAdmissionRejected)
            }
            ConnectWithOptsError::NoAddress { .. } => {
                ContactDialFailure::Unavailable(ConnectError::Transport(error.to_string()))
            }
            _ => ContactDialFailure::Terminal(ConnectError::Transport(error.to_string())),
        };
        let connecting_error = |error: ConnectingError| {
            // Only QUIC setup reachability failures may move to another contact.
            // Protected gate/control/data failures have an authenticated M and
            // must never be turned into a new membership attempt.
            let unavailable = matches!(&error,
                ConnectingError::ConnectionError { source, .. }
                if matches!(source, iroh::endpoint::ConnectionError::TimedOut
                    | iroh::endpoint::ConnectionError::Reset)
                    || (self.member_relay_fallbacks.is_some()
                        && matches!(source, iroh::endpoint::ConnectionError::ConnectionClosed(close)
                            if close.error_code == iroh::endpoint::TransportErrorCode::CONNECTION_REFUSED)));
            let error = ConnectError::from_connecting(error);
            if unavailable {
                ContactDialFailure::Unavailable(error)
            } else {
                ContactDialFailure::Terminal(error)
            }
        };
        let result = match &self.endpoint {
            EndpointAccess::Ordinary(endpoint) => {
                match endpoint.connect_with_opts(target, wire_alpn, options).await {
                    Ok(connecting) => connecting
                        .await
                        .map(|connection| {
                            if control_only {
                                ConnectionDelivery::Control(connection.retain_control())
                            } else {
                                ConnectionDelivery::Business(connection)
                            }
                        })
                        .map_err(connecting_error),
                    Err(error) => Err(setup_error(error)),
                }
            }
            EndpointAccess::Restricted(endpoint) if control_only => match endpoint
                .connect_control_with_opts(target, wire_alpn, options)
                .await
            {
                Ok(connecting) => connecting
                    .await
                    .map(|connection| {
                        ConnectionDelivery::Control(
                            std::sync::Arc::new(connection).retain_control(),
                        )
                    })
                    .map_err(connecting_error),
                Err(error) => Err(setup_error(error)),
            },
            EndpointAccess::Restricted(endpoint) => {
                match endpoint.connect_with_opts(target, wire_alpn, options).await {
                    Ok(connecting) => connecting
                        .await
                        .map(ConnectionDelivery::Business)
                        .map_err(connecting_error),
                    Err(error) => Err(setup_error(error)),
                }
            }
        };
        match result {
            Ok(delivery) => {
                let id = delivery.stable_id();
                log.route_phase_id = Some(phase.id());
                if control_only {
                    log.control = Some(id);
                } else {
                    log.original = Some(id);
                }
                phase.finish_with("succeeded", json!({"qualifiedStableId":id}));
                Ok(QualifiedRoute { delivery, log })
            }
            Err(error) => {
                let (result, reason) = match error.error() {
                    ConnectError::Cancelled => ("cancelled", "cancelled"),
                    ConnectError::DeadlineExceeded => ("failed", "deadline"),
                    ConnectError::IdentityOrAdmissionRejected => ("failed", "admission"),
                    ConnectError::ProtocolUnsupported => ("failed", "protocol_unsupported"),
                    ConnectError::InvalidControl => ("failed", "invalid_control"),
                    ConnectError::DataPathUnavailable => ("failed", "data_path_unavailable"),
                    ConnectError::PathDeferred { .. } => ("deferred", "enhanced_path_budget"),
                    ConnectError::LocalNatBudget(_) => ("denied", "local_nat_budget"),
                    ConnectError::Transport(_) => ("failed", "transport"),
                };
                phase.finish_with(result, json!({"reason":reason}));
                Err(error)
            }
        }
    }

    /// Give each candidate a share of the original caller's remaining time.
    /// Each dial still scopes its bootstrap packets to exactly one route.
    async fn dial_ordered_routes(
        &self,
        id: iroh::EndpointId,
        routes: &[&TransportAddr],
        purpose: SessionPurpose,
        attempt: &AttemptContext,
        wire_alpn: &[u8],
        control_only: bool,
        log: AttemptLog,
        caller_deadline: n0_future::time::Instant,
    ) -> Result<QualifiedRoute, ContactDialFailure> {
        let mut last_unavailable = None;
        for (index, route) in routes.iter().enumerate() {
            let now = n0_future::time::Instant::now();
            let remaining = attempt.deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded));
            }
            let share = remaining / u32::try_from(routes.len() - index).unwrap_or(u32::MAX);
            if share.is_zero() {
                return Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded));
            }
            let route_attempt = attempt.child_with_deadline(now + share);
            let cancellation = route_attempt.cancellation.drop_guard_ref();
            let data = iroh::EndpointAddr::new(id).with_addrs([(*route).clone()]);
            let mut work = Box::pin(self.dial_with_caller_deadline(
                data,
                purpose,
                &route_attempt,
                wire_alpn,
                control_only,
                log,
                caller_deadline,
            ));
            match n0_future::time::timeout(share, &mut work).await {
                Ok(Ok(connection)) => {
                    cancellation.disarm();
                    return Ok(connection);
                }
                Ok(Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded)))
                    if index + 1 < routes.len()
                        && !attempt.cancellation.is_cancelled()
                        && n0_future::time::Instant::now() < attempt.deadline =>
                {
                    last_unavailable = Some(ConnectError::DeadlineExceeded);
                }
                Ok(Err(ContactDialFailure::Terminal(error))) => {
                    return Err(ContactDialFailure::Terminal(error));
                }
                Ok(Err(ContactDialFailure::Unavailable(error))) => {
                    last_unavailable = Some(error);
                }
                Err(_) => {
                    last_unavailable = Some(ConnectError::DeadlineExceeded);
                }
            }
        }
        Err(ContactDialFailure::Unavailable(
            last_unavailable.unwrap_or(ConnectError::DataPathUnavailable),
        ))
    }

    async fn dial_staggered_relays(
        &self,
        id: iroh::EndpointId,
        routes: Vec<&TransportAddr>,
        purpose: SessionPurpose,
        wire_alpn: &[u8],
        attempt: &AttemptContext,
        log: AttemptLog,
        caller_deadline: n0_future::time::Instant,
    ) -> Result<QualifiedRoute, ContactDialFailure> {
        let control_only = purpose == SessionPurpose::ActiveImprovement;
        if routes.len() < 2 {
            return self
                .dial_ordered_routes(
                    id,
                    &routes,
                    purpose,
                    attempt,
                    wire_alpn,
                    control_only,
                    log,
                    caller_deadline,
                )
                .await;
        }
        // Stagger two lanes. Each lane reserves time for its later candidates,
        // even if both of the first relay registrations are unreachable.
        let (mut preferred, mut alternate) = (Vec::new(), Vec::new());
        for (index, route) in routes.into_iter().enumerate() {
            if index % 2 == 0 {
                preferred.push(route);
            } else {
                alternate.push(route);
            }
        }
        let first = attempt.child();
        let second = attempt.child();
        let delay = (attempt
            .deadline
            .saturating_duration_since(n0_future::time::Instant::now())
            / 4)
        .min(std::time::Duration::from_millis(250));
        let primary = Box::pin(self.dial_ordered_routes(
            id,
            &preferred,
            purpose,
            &first,
            wire_alpn,
            control_only,
            log,
            caller_deadline,
        ));
        let backup = Box::pin(async {
            n0_future::time::sleep(delay).await;
            self.dial_ordered_routes(
                id,
                &alternate,
                purpose,
                &second,
                wire_alpn,
                control_only,
                log,
                caller_deadline,
            )
            .await
        });
        race_contact_routes((&first, primary), (&second, backup)).await
    }
    pub async fn connect(
        &self,
        target: iroh::EndpointAddr,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<Connection, ConnectError> {
        self.connect_alpn(target, purpose.alpn(), attempt).await
    }
    /// Establish only the constrained control scope for this purpose.
    pub async fn connect_control(
        &self,
        target: iroh::EndpointAddr,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        self.connect_delivery(target, purpose.alpn(), attempt, true)
            .await?
            .control()
    }
    pub async fn connect_control_alpn(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        attempt: AttemptContext,
    ) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        self.connect_delivery(target, alpn, attempt, true)
            .await?
            .control()
    }
    pub async fn connect_active_control(
        &self,
        target: iroh::EndpointAddr,
        attempt: AttemptContext,
        log: AttemptLog,
    ) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        self.connect_delivery_logged(target, ACTIVE_IMPROVEMENT_ALPN, attempt, true, log)
            .await?
            .control()
    }
    pub async fn connect_alpn(
        &self,
        target: iroh::EndpointAddr,
        wire_alpn: &[u8],
        attempt: AttemptContext,
    ) -> Result<Connection, ConnectError> {
        self.connect_alpn_classified(target, wire_alpn, attempt)
            .await
            .map_err(ContactDialFailure::into_error)
    }

    /// Internal recovery keeps reachability separate from protected failures;
    /// public connection entry points retain their original error variants.
    pub async fn connect_alpn_classified(
        &self,
        target: iroh::EndpointAddr,
        wire_alpn: &[u8],
        attempt: AttemptContext,
    ) -> Result<Connection, ContactDialFailure> {
        self.connect_delivery_classified(
            target,
            wire_alpn,
            attempt,
            false,
            AttemptLog::new(AttemptRole::Initiator, "connect"),
        )
        .await?
        .business()
        .map_err(ContactDialFailure::Terminal)
    }
    pub fn connect_delivery(
        &self,
        target: iroh::EndpointAddr,
        wire_alpn: &[u8],
        attempt: AttemptContext,
        control_only: bool,
    ) -> impl Future<Output = Result<ConnectionDelivery, ConnectError>> {
        self.connect_delivery_logged(
            target,
            wire_alpn,
            attempt,
            control_only,
            AttemptLog::new(AttemptRole::Initiator, "connect"),
        )
    }

    async fn connect_delivery_logged(
        &self,
        target: iroh::EndpointAddr,
        wire_alpn: &[u8],
        attempt: AttemptContext,
        control_only: bool,
        log: AttemptLog,
    ) -> Result<ConnectionDelivery, ConnectError> {
        self.connect_delivery_classified(target, wire_alpn, attempt, control_only, log)
            .await
            .map_err(ContactDialFailure::into_error)
    }

    async fn connect_delivery_classified(
        &self,
        mut target: iroh::EndpointAddr,
        wire_alpn: &[u8],
        attempt: AttemptContext,
        control_only: bool,
        log: AttemptLog,
    ) -> Result<ConnectionDelivery, ContactDialFailure> {
        let purpose = SessionPurpose::from_alpn(wire_alpn).ok_or(ContactDialFailure::Terminal(
            ConnectError::ProtocolUnsupported,
        ))?;
        // The caller clock classifies cancellation/deadline as terminal while
        // the route result retains the existing reachability classification.
        let caller_deadline = attempt.deadline;
        let qualified = attempt
            .run(async {
                let routes = async {
                    #[allow(unused_mut)]
                    let mut recent_routes: Vec<TransportAddr> = Vec::new();
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(contacts) = &self.member_contacts {
                        for (address, source) in
                            contacts.clone().candidates(target.id).await.map_err(|e| {
                                ContactDialFailure::Terminal(ConnectError::Transport(e.to_string()))
                            })?
                        {
                            if matches!(source, iroh::endpoint::MemberDialSource::Recent) {
                                recent_routes.push(address.clone());
                            }
                            target.addrs.insert(address);
                        }
                    }
                    if purpose.requires_data() && self.permitted == 0 {
                        return Err(ContactDialFailure::Terminal(
                            ConnectError::DataPathUnavailable,
                        ));
                    }
                    target.addrs.retain(|address| match address {
                        TransportAddr::Ip(_) => self.permitted & UDP != 0,
                        TransportAddr::Relay(_) => self.permitted & RELAY != 0,
                        TransportAddr::Custom(address) => self.contact_ids.contains(&address.id()),
                        _ => false,
                    });
                    let mut active_ips = Vec::new();
                    if let Some(info) = self.endpoint.remote_info(target.id).await {
                        for entry in info.addrs() {
                            if self.permitted & UDP != 0
                                && matches!(
                                    entry.usage(),
                                    iroh::endpoint::TransportAddrUsage::Active
                                )
                                && let TransportAddr::Ip(address) = entry.addr()
                            {
                                active_ips.push(TransportAddr::Ip(*address));
                            }
                        }
                    }
                    target.addrs.extend(active_ips.iter().cloned());
                    let member_relay_fallbacks = self.member_relay_fallbacks.as_deref();
                    if target.addrs.is_empty() && member_relay_fallbacks.is_none_or(<[_]>::is_empty)
                    {
                        return Err(ContactDialFailure::Terminal(
                            ConnectError::DataPathUnavailable,
                        ));
                    }
                    let is_active_ip = |address: &TransportAddr| {
                        matches!(address, TransportAddr::Ip(_))
                            && active_ips.iter().any(|active| active == address)
                    };
                    // A currently open IP path is the strongest direct hint. Relay
                    // routes remain eligible on first contact, even without a
                    // cached peer path. Unverified or inactive IP announcements
                    // are held until member/public contact has had its turn.
                    let active_routes: Vec<_> = target
                        .addrs
                        .iter()
                        .filter(|address| is_active_ip(address))
                        .collect();
                    let mut relay_routes: Vec<_> = target
                        .addrs
                        .iter()
                        .filter(|address| {
                            matches!(address, TransportAddr::Relay(_))
                                || matches!(address, TransportAddr::Custom(route)
                            if Some(route.id()) == self.member_data_id)
                        })
                        .collect();
                    let background_race = self
                        .background_relay_race
                        .as_ref()
                        .filter(|_| purpose == SessionPurpose::ActiveImprovement && control_only);
                    if let Some(fallbacks) = member_relay_fallbacks {
                        relay_routes.sort_by_key(|route| {
                            recent_routes
                                .iter()
                                .position(|preferred| preferred == *route)
                                .unwrap_or(usize::MAX)
                        });
                        relay_routes.extend(
                            fallbacks
                                .iter()
                                .filter(|route| !target.addrs.contains(*route)),
                        );
                    } else if let Some(race) = background_race {
                        relay_routes.sort_by_key(|route| race.preferred.as_ref() != Some(*route));
                    } else {
                        relay_routes.sort_by_key(|route| !recent_routes.contains(route));
                    }
                    let dial_group =
                        async |routes: Vec<&TransportAddr>, route_attempt: &AttemptContext| {
                            self.dial_ordered_routes(
                                target.id,
                                &routes,
                                purpose,
                                route_attempt,
                                wire_alpn,
                                control_only,
                                log,
                                caller_deadline,
                            )
                            .await
                        };
                    let mut public_contact = target.clone();
                    public_contact.addrs.retain(|address| {
                        !matches!(address, TransportAddr::Ip(_) | TransportAddr::Relay(_))
                            && !matches!(address, TransportAddr::Custom(route)
                            if Some(route.id()) == self.member_data_id)
                    });
                    let member_contact_routes: Vec<_> =
                        if let Some(member_id) = self.member_contact_id {
                            public_contact.addrs.retain(|address| {
                                !matches!(address,
                        TransportAddr::Custom(route) if route.id() == member_id)
                            });
                            if self
                                .endpoint
                                .custom_addrs()
                                .iter()
                                .any(|local| local.id() == member_id)
                            {
                                target
                                    .addrs
                                    .iter()
                                    .filter_map(|address| match address {
                                        TransportAddr::Custom(route) if route.id() == member_id => {
                                            Some(route)
                                        }
                                        _ => None,
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        };
                    // Cold direct-only targets still need their announced IP
                    // fallback. When a contact alternative exists, this comes
                    // after member signaling and configured public contact.
                    let mut inactive_ips: Vec<_> = target
                        .addrs
                        .iter()
                        .filter(|address| {
                            matches!(address, TransportAddr::Ip(_)) && !is_active_ip(address)
                        })
                        .collect();
                    // A recently working address is still a hint. Give it the
                    // first bounded share, preserving time for current caller
                    // candidates if that old address has become unreachable.
                    inactive_ips.sort_by_key(|route| !recent_routes.contains(route));

                    let has_relay_routes = !relay_routes.is_empty();
                    let has_preferred = !active_routes.is_empty() || has_relay_routes;
                    let has_member_contact = !member_contact_routes.is_empty();
                    let has_public_contact = !public_contact.addrs.is_empty();
                    let has_inactive_ips = !inactive_ips.is_empty();
                    let later_after_preferred = u32::from(has_member_contact)
                        + u32::from(has_public_contact)
                        + u32::from(has_inactive_ips);
                    let later_after_member =
                        u32::from(has_public_contact) + u32::from(has_inactive_ips);
                    let later_after_public = u32::from(has_inactive_ips);

                    let race_relays = background_race.is_some() && active_routes.is_empty();
                    let dial_relays = async |route_attempt: &AttemptContext| {
                        if member_relay_fallbacks.is_some() {
                            return self
                                .dial_staggered_relays(
                                    target.id,
                                    relay_routes,
                                    purpose,
                                    wire_alpn,
                                    route_attempt,
                                    log,
                                    caller_deadline,
                                )
                                .await;
                        }
                        if race_relays {
                            let (network, other): (Vec<_>, Vec<_>) = relay_routes
                                .iter()
                                .copied()
                                .partition(|route| matches!(route, TransportAddr::Relay(_)));
                            if network.len() >= 2 {
                                let phase = log.phase(
                                    "background-relay-race",
                                    json!({"routeCount":network.len()}),
                                );
                                let result = self
                                    .dial_staggered_relays(
                                        target.id,
                                        network,
                                        purpose,
                                        wire_alpn,
                                        route_attempt,
                                        log,
                                        caller_deadline,
                                    )
                                    .await;
                                match &result {
                                    Ok(winner) => phase.finish_with(
                                        "succeeded",
                                        json!({
                                            "winnerRoutePhaseId":winner.log.route_phase_id,
                                        }),
                                    ),
                                    Err(ContactDialFailure::Unavailable(_)) => {
                                        phase.finish("unavailable")
                                    }
                                    Err(ContactDialFailure::Terminal(_)) => phase.finish("failed"),
                                }
                                return match result {
                                    Err(ContactDialFailure::Unavailable(_))
                                        if !other.is_empty() =>
                                    {
                                        dial_group(other, route_attempt).await
                                    }
                                    result => result,
                                };
                            }
                        }
                        dial_group(relay_routes, route_attempt).await
                    };
                    let mut last_unavailable = ConnectError::DataPathUnavailable;
                    if has_preferred {
                        let preferred = run_contact_stage(
                            &attempt,
                            later_after_preferred,
                            |stage_attempt| async move {
                                if active_routes.is_empty() {
                                    dial_relays(&stage_attempt).await
                                } else if !has_relay_routes {
                                    dial_group(active_routes, &stage_attempt).await
                                } else {
                                    let active_attempt = stage_attempt.child();
                                    let relay_attempt = stage_attempt.child();
                                    race_contact_routes(
                                        (
                                            &active_attempt,
                                            Box::pin(dial_group(active_routes, &active_attempt)),
                                        ),
                                        (&relay_attempt, Box::pin(dial_relays(&relay_attempt))),
                                    )
                                    .await
                                }
                            },
                        )
                        .await;
                        match preferred {
                            Ok(route) => return Ok(route),
                            Err(error @ ContactDialFailure::Terminal(_)) => return Err(error),
                            Err(ContactDialFailure::Unavailable(error)) => last_unavailable = error,
                        }
                    }
                    if has_member_contact && let Some(member_id) = self.member_contact_id {
                        let member_routes = &member_contact_routes;
                        let member_result = run_contact_stage(
                            &attempt,
                            later_after_member,
                            |stage_attempt| async move {
                                let mut stage_unavailable = None;
                                for (index, route) in member_routes.iter().enumerate() {
                                    // A withdrawn local member registration is actual
                                    // unavailability, including an endpoint/link retirement
                                    // since this coordinator was constructed.
                                    if !self
                                        .endpoint
                                        .custom_addrs()
                                        .iter()
                                        .any(|local| local.id() == member_id)
                                    {
                                        break;
                                    }
                                    let later_routes =
                                        u32::try_from(member_routes.len() - index - 1).unwrap_or(0);
                                    let member = iroh::EndpointAddr::new(target.id)
                                        .with_addrs([TransportAddr::Custom((*route).clone())]);
                                    match run_contact_stage(
                                        &stage_attempt,
                                        later_routes,
                                        |route_attempt| async move {
                                            self.dial_with_caller_deadline(
                                                member,
                                                purpose,
                                                &route_attempt,
                                                wire_alpn,
                                                control_only,
                                                log,
                                                caller_deadline,
                                            )
                                            .await
                                        },
                                    )
                                    .await
                                    {
                                        Ok(connection) => return Ok(connection),
                                        Err(error @ ContactDialFailure::Terminal(_)) => {
                                            return Err(error);
                                        }
                                        Err(ContactDialFailure::Unavailable(error)) => {
                                            stage_unavailable = Some(error);
                                        }
                                    }
                                }
                                Err(ContactDialFailure::Unavailable(
                                    stage_unavailable.unwrap_or(ConnectError::DataPathUnavailable),
                                ))
                            },
                        )
                        .await;
                        match member_result {
                            Ok(connection) => return Ok(connection),
                            Err(error @ ContactDialFailure::Terminal(_)) => return Err(error),
                            Err(ContactDialFailure::Unavailable(error)) => last_unavailable = error,
                        }
                    }
                    if has_public_contact {
                        let public_result = run_contact_stage(
                            &attempt,
                            later_after_public,
                            |stage_attempt| async move {
                                self.dial_with_caller_deadline(
                                    public_contact,
                                    purpose,
                                    &stage_attempt,
                                    wire_alpn,
                                    control_only,
                                    log,
                                    caller_deadline,
                                )
                                .await
                            },
                        )
                        .await;
                        match public_result {
                            Ok(connection) => return Ok(connection),
                            Err(error @ ContactDialFailure::Terminal(_)) => return Err(error),
                            Err(ContactDialFailure::Unavailable(error)) => last_unavailable = error,
                        }
                    }
                    if has_inactive_ips {
                        let inactive_result =
                            run_contact_stage(&attempt, 0, |stage_attempt| async move {
                                self.dial_ordered_routes(
                                    target.id,
                                    &inactive_ips,
                                    purpose,
                                    &stage_attempt,
                                    wire_alpn,
                                    control_only,
                                    log,
                                    caller_deadline,
                                )
                                .await
                            })
                            .await;
                        match inactive_result {
                            Ok(connection) => return Ok(connection),
                            Err(error @ ContactDialFailure::Terminal(_)) => return Err(error),
                            Err(ContactDialFailure::Unavailable(error)) => last_unavailable = error,
                        }
                    }
                    Err(ContactDialFailure::Unavailable(last_unavailable))
                };
                Ok(routes.await)
            })
            .await
            .map_err(ContactDialFailure::Terminal)??;
        let learning = attempt
            .run(async {
                #[cfg(not(target_arch = "wasm32"))]
                if let (Some(contacts), ConnectionDelivery::Business(connection)) =
                    (&self.member_contacts, &qualified.delivery)
                {
                    if let Err(error) = contacts.clone().observe_async(connection).await {
                        tracing::warn!(%error, "member contact persistence failed");
                        log.event(
                            "contact-persistence",
                            "warning",
                            json!({"error": error.to_string()}),
                        );
                    }
                }
                Ok(())
            })
            .await;
        if let Err(error) = learning {
            qualified.discard();
            return Err(ContactDialFailure::Terminal(error));
        }
        if attempt.cancellation.is_cancelled() {
            qualified.discard();
            return Err(ContactDialFailure::Terminal(ConnectError::Cancelled));
        }
        if n0_future::time::Instant::now() >= attempt.deadline {
            qualified.discard();
            return Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded));
        }
        Ok(qualified.deliver(purpose))
    }
    pub async fn accept(
        &self,
        incoming: impl Into<CoordinatedIncoming>,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<Connection, ConnectError> {
        self.accept_delivery(incoming.into(), purpose, attempt, false)
            .await?
            .business()
    }
    /// Receive a control-only admission without an ordinary handle.
    pub async fn accept_control(
        &self,
        incoming: impl Into<CoordinatedIncoming>,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        self.accept_delivery(incoming.into(), purpose, attempt, true)
            .await?
            .control()
    }
    async fn accept_delivery(
        &self,
        incoming: CoordinatedIncoming,
        purpose: SessionPurpose,
        attempt: AttemptContext,
        control_only: bool,
    ) -> Result<ConnectionDelivery, ConnectError> {
        attempt
            .run(async {
                let accepting = incoming
                    .accept()
                    .map_err(|e| ConnectError::Transport(e.to_string()))?;
                self.accept_inner(accepting, purpose, &attempt, control_only)
                    .await
            })
            .await
    }
    /// Route a pending TLS attempt under its original clock and cancellation.
    pub async fn accept_accepting(
        &self,
        accepting: impl Into<CoordinatedAccepting>,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<Connection, ConnectError> {
        attempt
            .run(self.accept_inner(accepting.into(), purpose, &attempt, false))
            .await?
            .business()
    }
    pub async fn accept_control_accepting(
        &self,
        accepting: impl Into<CoordinatedAccepting>,
        purpose: SessionPurpose,
        attempt: AttemptContext,
    ) -> Result<crate::control_protocol::ControlOwner, ConnectError> {
        attempt
            .run(self.accept_inner(accepting.into(), purpose, &attempt, true))
            .await?
            .control()
    }
    async fn accept_inner(
        &self,
        accepting: CoordinatedAccepting,
        purpose: SessionPurpose,
        attempt: &AttemptContext,
        control_only: bool,
    ) -> Result<ConnectionDelivery, ConnectError> {
        let mut accepting = accepting.with_attempt(attempt);
        let alpn = accepting
            .alpn()
            .await
            .map_err(|e| ConnectError::Transport(e.to_string()))?;
        if SessionPurpose::from_alpn(&alpn) != Some(purpose) {
            return Err(ConnectError::ProtocolUnsupported);
        }
        let connection = accepting
            .deliver(control_only)
            .await
            .map_err(ConnectError::from_connecting)?;
        if SessionPurpose::from_alpn(connection.alpn()) != Some(purpose) {
            connection.close(b"unified protocol required");
            return Err(ConnectError::ProtocolUnsupported);
        }
        Ok(connection)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ControlFailure {
    #[error("unified/ProtocolUnsupported")]
    ProtocolUnsupported,
    #[error("unified/InvalidControl")]
    InvalidControl,
    #[error("unified/IdentityOrAdmissionRejected")]
    IdentityOrAdmissionRejected,
    #[error("unified/DataPathUnavailable")]
    DataPathUnavailable,
    #[error("unified/DeadlineExceeded")]
    DeadlineExceeded,
    #[error("unified/active/{0:?}")]
    Active(crate::session_maintenance::MaintenanceError),
}

// Browser API exceptions can disqualify the RTC candidate. Protected protocol
// failures are generated as ControlFailure by the negotiation itself.
#[cfg(all(target_arch = "wasm32", feature = "rtc-probe"))]
impl From<wasm_bindgen::JsValue> for ControlFailure {
    fn from(_: wasm_bindgen::JsValue) -> Self {
        Self::DataPathUnavailable
    }
}

impl ControlFailure {
    pub fn into_io(self) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, self)
    }

    pub fn from_io(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }
}
struct PendingMember(Option<iroh::endpoint::WeakControlConnection>);
impl Drop for PendingMember {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            connection.close(0u32.into(), b"unified pending member retired");
        }
    }
}

/// One shared protected protocol and release path on both platforms. The
/// endpoint's original admission hook still owns identity/proof verification.
pub(crate) struct ControlOffer {
    pub(crate) peer: [u8; FRAME_LEN],
    pub(crate) attempt: ProtectedAttempt,
    exchange: ControlExchange,
    nonce: [u8; 16],
}
impl ControlOffer {
    pub async fn confirm(self) -> io::Result<()> {
        let mut ready = [0; 17];
        ready[0] = 1;
        ready[1..].copy_from_slice(&self.peer[12..]);
        let format = ControlMessageFormat::EndTerminated { maximum: 17 };
        self.exchange.send_message(format, &ready).await?;
        let ack = self.exchange.recv_message(format).await?;
        if ack.len() != 17 || ack[0] != 1 || ack[1..] != self.nonce {
            return Err(ControlFailure::InvalidControl.into_io());
        }
        Ok(())
    }
}

pub(crate) async fn prepare_control_offer(
    connection: &(impl AuthenticatedControl + ?Sized),
    purpose: SessionPurpose,
    local: RuntimeCapabilities,
    deadline: n0_future::time::Instant,
) -> io::Result<ControlOffer> {
    let role = AttemptRole::initial(connection);
    let mut log = AttemptLog::for_dial(role, connection.diagnostic_dial());
    if purpose == SessionPurpose::MemberBusiness {
        log.original = Some(connection.stable_id());
    } else {
        log.control = Some(connection.stable_id());
    }
    local.validate(role)?;
    let exchange = log
        .phase("control-establishment", json!({"purpose":purpose.label()}))
        .run(async {
            if connection.side().is_client() {
                connection.open_control_exchange().await
            } else {
                connection.accept_control_exchange().await
            }
        })
        .await?;
    log.phase("hello", json!({"purpose":purpose.label()}))
        .run(prepare_control_hello(
            purpose, local, role, log, exchange, deadline,
        ))
        .await
}

async fn prepare_control_hello(
    purpose: SessionPurpose,
    local: RuntimeCapabilities,
    role: AttemptRole,
    log: AttemptLog,
    exchange: ControlExchange,
    deadline: n0_future::time::Instant,
) -> io::Result<ControlOffer> {
    let nonce: [u8; 16] = rand::random();
    let mut frame = [0; FRAME_LEN];
    frame[..4].copy_from_slice(b"MUC1");
    frame[4..11].copy_from_slice(&[
        1,
        purpose as u8,
        local.runtime as u8,
        role as u8,
        local.supported,
        local.permitted,
        local.rtc_role as u8,
    ]);
    frame[12..].copy_from_slice(&nonce);
    exchange
        .send_message(
            ControlMessageFormat::LengthPrefixed16 { maximum: FRAME_LEN },
            &frame,
        )
        .await?;
    let length = exchange
        .recv_message(ControlMessageFormat::Fixed { length: 2 })
        .await?;
    if usize::from(u16::from_be_bytes(length.try_into().unwrap())) != FRAME_LEN {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    let peer: [u8; FRAME_LEN] = exchange
        .recv_message(ControlMessageFormat::Fixed { length: FRAME_LEN })
        .await?
        .try_into()
        .unwrap();
    if &peer[..4] != b"MUC1" || peer[4] != 1 {
        return Err(ControlFailure::ProtocolUnsupported.into_io());
    }
    if peer[5] != frame[5] || peer[7] != role.opposite() as u8 || peer[11] != 0 {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    let peer_runtime = match peer[6] {
        1 => Platform::Native,
        2 => Platform::Browser,
        _ => return Err(ControlFailure::InvalidControl.into_io()),
    };
    let peer_rtc = match peer[10] {
        0 => RtcRole::None,
        1 => RtcRole::Offerer,
        2 => RtcRole::Answerer,
        _ => return Err(ControlFailure::InvalidControl.into_io()),
    };
    RuntimeCapabilities {
        runtime: peer_runtime,
        supported: peer[8],
        permitted: peer[9],
        rtc_role: peer_rtc,
    }
    .validate(role.opposite())?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"miopunch/unified-attempt/1");
    if role == AttemptRole::Initiator {
        hasher.update(&nonce);
        hasher.update(&peer[12..]);
    } else {
        hasher.update(&peer[12..]);
        hasher.update(&nonce);
    }
    let id: [u8; 16] = hasher.finalize().as_bytes()[..16].try_into().unwrap();
    let log = log.with_shared(id);
    log.event(
        "attempt-associated",
        "succeeded",
        json!({"purpose":purpose.label()}),
    );
    Ok(ControlOffer {
        exchange,
        nonce,
        peer,
        attempt: ProtectedAttempt {
            id,
            role,
            rtc_role: local.rtc_role,
            local_runtime: local.runtime,
            peer_runtime,
            mutual: local.permitted & peer[9],
            log,
            deadline,
        },
    })
}

pub struct PreparedAdmission {
    purpose: SessionPurpose,
    original: usize,
    original_binding: [u8; 32],
    revision: u64,
    local: RuntimeCapabilities,
    offer: ControlOffer,
    prepared: Option<PreparedPath>,
    cancellation: PendingMember,
}
impl PreparedAdmission {
    /// Assemble delivery while the prepared path still belongs to this attempt.
    /// The endpoint runs the owned bilateral confirmation on the live control.
    pub async fn into_outcome(
        self,
        connection: &iroh::endpoint::ControlConnection,
        allowed_carriers: impl FnOnce() -> Vec<u64>,
        confirm: impl FnOnce(Self) -> iroh::endpoint::ControlConfirmation,
    ) -> io::Result<iroh::endpoint::AdmissionOutcome> {
        use iroh::endpoint::AdmissionOutcome;
        if self.purpose.requires_data() {
            let permit = connection
                .qualify_data_path(self.path_id(connection)?, allowed_carriers())
                .await?;
            Ok(AdmissionOutcome::AcceptWithConfirmation {
                permit,
                confirmation: confirm(self),
            })
        } else {
            Ok(AdmissionOutcome::ControlOnlyWithConfirmation(confirm(self)))
        }
    }

    fn path_id(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> io::Result<iroh::endpoint::PathId> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
        connection
            .paths()
            .iter()
            .find(|path| {
                path.remote_addr() == &prepared.route
                    && prepared
                        .path_id
                        .as_ref()
                        .is_none_or(|id| path.id().to_string() == *id)
            })
            .map(|path| path.id())
            .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())
    }
    pub async fn confirm<C: AuthenticatedControl + ?Sized, A: MemberPathAdapter<C>>(
        mut self,
        connection: &C,
        adapter: &A,
    ) -> io::Result<()> {
        let Self {
            purpose,
            original,
            original_binding,
            revision,
            local,
            offer,
            ..
        } = &self;
        let (purpose, original, original_binding, revision, local) =
            (*purpose, *original, *original_binding, *revision, *local);
        let peer = offer.peer;
        let attempt = offer.attempt;
        let peer_runtime = attempt.peer_runtime;
        let role = attempt.role;
        adapter.check(connection, purpose).await?;
        if adapter.authorization_revision(connection, purpose)? != revision
            || connection.stable_id() != original
            || crate::connection_recovery_core::binding(connection)? != original_binding
        {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        let offer = self.offer;
        if purpose == SessionPurpose::AdmissionRequest {
            attempt
                .log
                .phase("ready", Value::Null)
                .run(offer.confirm())
                .await?;
            return attempt.log.phase("commit", Value::Null).run(async {
            adapter.check(connection, purpose).await?;
            if adapter.authorization_revision(connection, purpose)? != revision
                || connection.stable_id() != original
                || crate::connection_recovery_core::binding(connection)? != original_binding
            {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            }
            let report = serde_json::json!({"event":"unified-control-ready","version":1,
                "purpose":purpose.label(),"purposeCode":purpose as u8,"stableId":original,"restricted":true,
                "role":if role==AttemptRole::Initiator{"initiator"}else{"responder"},
                "runtime":format!("{:?}",local.runtime),"peerRuntime":format!("{:?}",peer_runtime),
                "supported":local.supported,"permitted":local.permitted,"peerSupported":peer[8],"peerPermitted":peer[9],
                "ordinaryHandle":false,"dataReleased":false,"freshAck":null,
                "stableUnchanged":true,"bindingUnchanged":true,"sourceRevision":revision});
            adapter.committed(connection, report.clone());
            tracing::debug!(report = %report, "unified control ready");
            self.cancellation.0 = None;
            Ok(())
            }).await;
        }
        let mut prepared = self
            .prepared
            .take()
            .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
        attempt
            .log
            .phase("ready", Value::Null)
            .run(offer.confirm())
            .await?;
        attempt.log.phase("commit", json!({"pathId":prepared.path_id})).run(async {
        adapter.check(connection, purpose).await?;
        if adapter.authorization_revision(connection, purpose)? != revision {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        prepared.check(connection, true)?;
        if let Some(retain) = prepared.retain.take() {
            retain().await?;
        }
        adapter.check(connection, purpose).await?;
        if adapter.authorization_revision(connection, purpose)? != revision {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        prepared.check(connection, true)?;
        let paths = connection.paths();
        let report = serde_json::json!({"event":"unified-path-ready","version":1,"purpose":purpose.label(),"purposeCode":purpose as u8,"stableId":original,
            "stableUnchanged":connection.stable_id()==original,"bindingUnchanged":crate::connection_recovery_core::binding(connection)?==original_binding,
            "runtime":format!("{:?}",local.runtime),"peerRuntime":format!("{:?}",peer_runtime),
            "supported":local.supported,"permitted":local.permitted,"peerSupported":peer[8],"peerPermitted":peer[9],
            "role":if role==AttemptRole::Initiator{"initiator"}else{"responder"},"rtcRole":format!("{:?}",attempt.rtc_role),
            "freshAck":true,"route":prepared.route.to_string(),"pathId":prepared.path_id,
            "selected":paths.iter().any(|path|path.remote_addr()==&prepared.route && path.is_selected()),
            "selectedRoute":paths.iter().find(|path|path.is_selected()).map(|path|path.remote_addr().to_string()),
            "probeWatermark":prepared.watermark,"authorizationRevision":revision});
        adapter.committed(connection, report.clone());
        tracing::debug!(report = %report, "unified path ready");
        prepared.committed();
        self.cancellation.0 = None;
        Ok(())
        }).await
    }
}
pub async fn prepare_control_session<C: AuthenticatedControl + ?Sized, A: MemberPathAdapter<C>>(
    endpoint: Option<&Endpoint>,
    connection: &C,
    adapter: &A,
) -> io::Result<PreparedAdmission> {
    let purpose = SessionPurpose::from_alpn(connection.alpn())
        .ok_or_else(|| ControlFailure::ProtocolUnsupported.into_io())?;
    prepare_control_session_for_purpose(endpoint, connection, adapter, purpose).await
}

/// Prepare a registered member protocol whose initial route is signaling-only.
#[doc(hidden)]
pub async fn prepare_registered_member_session<
    C: AuthenticatedControl + ?Sized,
    A: MemberPathAdapter<C>,
>(
    endpoint: Option<&Endpoint>,
    connection: &C,
    adapter: &A,
) -> io::Result<PreparedAdmission> {
    prepare_control_session_for_purpose(
        endpoint,
        connection,
        adapter,
        SessionPurpose::MemberBusiness,
    )
    .await
}

fn fresh_ack_before_deadline(
    deadline: n0_future::time::Instant,
    check: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    if n0_future::time::Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "unified caller deadline exceeded",
        ));
    }
    check()
}

async fn prepare_control_session_for_purpose<
    C: AuthenticatedControl + ?Sized,
    A: MemberPathAdapter<C>,
>(
    endpoint: Option<&Endpoint>,
    connection: &C,
    adapter: &A,
    purpose: SessionPurpose,
) -> io::Result<PreparedAdmission> {
    if purpose != SessionPurpose::MemberBusiness && connection.caller_deadline().is_none() {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    let original = connection.stable_id();
    let original_binding = crate::connection_recovery_core::binding(connection)?;
    let cancellation = PendingMember(Some(connection.revocation_handle()));
    adapter.check(connection, purpose).await?;
    let revision = adapter.authorization_revision(connection, purpose)?;
    let role = AttemptRole::initial(connection);
    let mut local = adapter.capabilities_for(connection, role);
    if purpose == SessionPurpose::AdmissionRequest {
        // Actual support remains visible, but A permits no data carrier.
        local.permitted = 0;
    }
    let deadline = connection
        .caller_deadline()
        .unwrap_or_else(|| crate::connection_budget::deadline(None));
    let offer = prepare_control_offer(connection, purpose, local, deadline).await?;
    let peer = offer.peer;
    let attempt = offer.attempt;
    if purpose == SessionPurpose::AdmissionRequest {
        if peer[9] != 0 {
            return Err(ControlFailure::InvalidControl.into_io());
        }
        return Ok(PreparedAdmission {
            purpose,
            original,
            original_binding,
            revision,
            local,
            offer,
            prepared: None,
            cancellation,
        });
    }
    let direct = adapter.existing_direct(connection);
    let relay = adapter.existing_relay(connection);
    let plans = attempt.plans(connection, direct.as_ref(), relay.as_ref())?;
    let mut prepared = None;
    let mut budget_failure = None;
    for plan in plans {
        let candidate = attempt
            .log
            .phase("candidate", json!({"plan":format!("{plan:?}")}))
            .run(async {
                match plan {
                    PathPlan::ExistingDirect => Ok(PreparedPath::candidate(
                        connection,
                        direct
                            .as_ref()
                            .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?
                            .0
                            .clone(),
                        || Ok(()),
                    )),
                    _ => adapter.prepare(endpoint, connection, attempt, plan).await,
                }
            })
            .await;
        match candidate {
            Ok(mut candidate) => {
                candidate.log = Some(attempt.log);
                prepared = Some(candidate);
                break;
            }
            Err(error) => {
                adapter.check(connection, purpose).await?;
                if adapter.authorization_revision(connection, purpose)? != revision {
                    return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                }
                if matches!(
                    ControlFailure::from_io(&error),
                    Some(
                        ControlFailure::InvalidControl
                            | ControlFailure::ProtocolUnsupported
                            | ControlFailure::IdentityOrAdmissionRejected
                    )
                ) {
                    return Err(error);
                }
                if n0_future::time::Instant::now() >= attempt.deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "unified caller deadline exceeded",
                    ));
                }
                if crate::session_maintenance::MaintenanceDeferral::from_error(&error).is_some()
                    || crate::session_maintenance::LocalNatBudgetError::is_local_limit(&error)
                {
                    budget_failure = Some(error);
                }
                // The original absolute context remains in force for the next
                // permitted candidate; failed RTC does not mark its node offline.
            }
        }
    }
    let mut prepared = prepared.ok_or_else(|| {
        budget_failure.unwrap_or_else(|| ControlFailure::DataPathUnavailable.into_io())
    })?;
    let phase = attempt.log.phase("fresh-ack", Value::Null);
    let qualification = n0_future::time::timeout(
        deadline.saturating_duration_since(n0_future::time::Instant::now()),
        async {
            prepared.check(connection, false)?;
            if prepared.acknowledged.is_none() {
                let paths = connection.paths();
                let path = paths
                    .iter()
                    .find(|path| {
                        path.remote_addr() == &prepared.route
                            && prepared
                                .path_id
                                .as_ref()
                                .is_none_or(|id| path.id().to_string() == *id)
                    })
                    .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
                let probe = path.start_scoped_probe()?;
                prepared.path_id = Some(path.id().to_string());
                prepared.watermark = probe.watermark();
                let stats = path.stats();
                attempt.log.event(
                    "fresh-ack-probe",
                    "queued",
                    json!({"pathId":prepared.path_id,"relay":path.is_relay(),
                    "rttMs":stats.rtt.as_millis(),"lostPackets":stats.lost_packets,
                    "watermark":prepared.watermark}),
                );
                prepared.acknowledged = Some(Box::new(move || {
                    probe.is_acknowledged().map_err(io::Error::other)
                }));
            }
            loop {
                if n0_future::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "unified caller deadline exceeded",
                    ));
                }
                adapter.check(connection, purpose).await?;
                if adapter.authorization_revision(connection, purpose)? != revision {
                    return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                }
                prepared.check(connection, false)?;
                if fresh_ack_before_deadline(deadline, || {
                    prepared
                        .acknowledged
                        .as_ref()
                        .map_or(Ok(false), |ack| ack())
                })? {
                    break;
                }
                n0_future::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Ok(())
        },
    )
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "unified caller deadline exceeded",
        ))
    });
    phase.finish_with(
        if qualification.is_ok() {
            "succeeded"
        } else {
            "failed"
        },
        json!({"pathId":prepared.path_id}),
    );
    qualification?;
    Ok(PreparedAdmission {
        purpose,
        original,
        original_binding,
        revision,
        local,
        offer,
        prepared: Some(prepared),
        cancellation,
    })
}
pub(crate) async fn coordinate_session<A: MemberPathAdapter>(
    endpoint: Option<&Endpoint>,
    connection: &Connection,
    adapter: &A,
) -> io::Result<()> {
    let Some(purpose) = SessionPurpose::from_alpn(connection.alpn()) else {
        return Ok(());
    };
    let operation = async {
        prepare_control_session(endpoint, connection, adapter)
            .await?
            .confirm(connection, adapter)
            .await
    };
    let result = if let Some(deadline) = connection.caller_deadline() {
        n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            operation,
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "unified caller deadline exceeded"))?
    } else {
        operation.await
    };
    if result.is_ok() && purpose == SessionPurpose::MemberBusiness {
        adapter.register_original(connection);
    }
    result
}

const ACTIVE_MAGIC: &[u8; 4] = b"MIA1";
const ACTIVE_VERSION: u8 = 1;
const ACTIVE_HELLO_KIND: u8 = 1;
const ACTIVE_READY_KIND: u8 = 2;
const ACTIVE_COMMITTED_KIND: u8 = 3;
// magic4 + version1 + kind1 + role1 + runtime1 + supported1 + permitted1
// + rtc-role1 + nonce16 + exporter binding32.
const ACTIVE_HELLO_LEN: usize = 59;
const ACTIVE_READY_LEN: usize = 30;
const ACTIVE_MAX_FRAME: usize = 96;

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct ActiveHello {
    role: AttemptRole,
    runtime: Platform,
    supported: u8,
    permitted: u8,
    rtc_role: RtcRole,
    nonce: [u8; 16],
    pub binding: [u8; 32],
}

#[doc(hidden)]
pub fn active_hello(
    capabilities: RuntimeCapabilities,
    role: AttemptRole,
    binding: [u8; 32],
) -> ActiveHello {
    ActiveHello {
        role,
        runtime: capabilities.runtime,
        supported: capabilities.supported,
        permitted: capabilities.permitted,
        rtc_role: capabilities.rtc_role,
        nonce: rand::random(),
        binding,
    }
}

fn encode_active_hello(hello: ActiveHello) -> [u8; ACTIVE_HELLO_LEN] {
    let mut frame = [0; ACTIVE_HELLO_LEN];
    frame[..4].copy_from_slice(ACTIVE_MAGIC);
    frame[4] = ACTIVE_VERSION;
    frame[5] = ACTIVE_HELLO_KIND;
    frame[6] = hello.role as u8;
    frame[7] = hello.runtime as u8;
    frame[8] = hello.supported;
    frame[9] = hello.permitted;
    frame[10] = hello.rtc_role as u8;
    frame[11..27].copy_from_slice(&hello.nonce);
    frame[27..59].copy_from_slice(&hello.binding);
    frame
}

fn decode_active_hello(frame: &[u8]) -> io::Result<ActiveHello> {
    if frame.len() != ACTIVE_HELLO_LEN
        || &frame[..4] != ACTIVE_MAGIC
        || frame[4] != ACTIVE_VERSION
        || frame[5] != ACTIVE_HELLO_KIND
    {
        return Err(ControlFailure::ProtocolUnsupported.into_io());
    }
    let role = match frame[6] {
        1 => AttemptRole::Initiator,
        2 => AttemptRole::Responder,
        _ => return Err(ControlFailure::InvalidControl.into_io()),
    };
    let runtime = match frame[7] {
        1 => Platform::Native,
        2 => Platform::Browser,
        _ => return Err(ControlFailure::InvalidControl.into_io()),
    };
    let rtc_role = match frame[10] {
        0 => RtcRole::None,
        1 => RtcRole::Offerer,
        2 => RtcRole::Answerer,
        _ => return Err(ControlFailure::InvalidControl.into_io()),
    };
    Ok(ActiveHello {
        role,
        runtime,
        supported: frame[8],
        permitted: frame[9],
        rtc_role,
        nonce: frame[11..27].try_into().unwrap(),
        binding: frame[27..59].try_into().unwrap(),
    })
}

#[cfg(all(
    feature = "rtc-probe",
    any(test, feature = "miopunch-test-hooks"),
    not(target_arch = "wasm32")
))]
fn observe_actual_active_frame(
    stage: &'static str,
    original: usize,
    control: usize,
    stream: String,
    frame: &[u8],
) {
    // Owned fixture stdout is PRIVATE. This observes SDK bytes; it never gates IO.
    println!(
        "{}",
        serde_json::json!({"event":"actual-common-active-frame",
        "stage":stage,"originalStableId":original,"controlStableId":control,
        "streamId":stream,"kind":frame[5],"frameLength":frame.len(),
        "frameBlake3":blake3::hash(frame).to_hex().to_string(),
        "attemptBlake3":blake3::hash(&frame[6..22]).to_hex().to_string(),
        "monotonicMs":crate::rtc_transport::diagnostic_monotonic_ms()})
    );
}

async fn write_active_frame(
    send: &ControlExchange,
    kind: u8,
    attempt: [u8; 16],
    watermark: u64,
    _original_id: usize,
    _control_id: usize,
) -> io::Result<()> {
    let mut frame = [0; ACTIVE_READY_LEN];
    frame[..4].copy_from_slice(ACTIVE_MAGIC);
    frame[4] = ACTIVE_VERSION;
    frame[5] = kind;
    frame[6..22].copy_from_slice(&attempt);
    frame[22..].copy_from_slice(&watermark.to_be_bytes());
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miopunch-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    observe_actual_active_frame(
        "sdk-frame-generated",
        _original_id,
        _control_id,
        send.id().to_string(),
        &frame,
    );
    send.send_message(
        ControlMessageFormat::LengthPrefixed16 {
            maximum: frame.len(),
        },
        &frame,
    )
    .await?;
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miopunch-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    observe_actual_active_frame(
        "quic-stream-write-accepted",
        _original_id,
        _control_id,
        send.id().to_string(),
        &frame,
    );
    Ok(())
}

async fn read_active_frame<C: AuthenticatedControl + ?Sized, A: MemberPathAdapter<C>>(
    recv: &ControlExchange,
    expected_kind: u8,
    attempt: [u8; 16],
    _original_id: usize,
    _control_id: usize,
    _adapter: &A,
    _deadline: n0_future::time::Instant,
) -> io::Result<u64> {
    let frame = read_active_message(recv, ACTIVE_READY_LEN).await?;
    if &frame[..4] != ACTIVE_MAGIC
        || frame[4] != ACTIVE_VERSION
        || frame[5] != expected_kind
        || frame[6..22] != attempt
    {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miopunch-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    if expected_kind == ACTIVE_READY_KIND {
        _adapter
            .after_actual_ready_input_fixture(
                _original_id,
                _control_id,
                recv.id().to_string(),
                &frame,
                _deadline,
            )
            .await?;
    }
    #[cfg(all(
        feature = "rtc-probe",
        any(test, feature = "miopunch-test-hooks"),
        not(target_arch = "wasm32")
    ))]
    observe_actual_active_frame(
        "peer-frame-parsed-and-attempt-validated",
        _original_id,
        _control_id,
        recv.id().to_string(),
        &frame,
    );
    Ok(u64::from_be_bytes(frame[22..].try_into().unwrap()))
}

#[doc(hidden)]
pub async fn write_active_hello(send: &ControlExchange, hello: ActiveHello) -> io::Result<()> {
    let frame = encode_active_hello(hello);
    send.send_message(
        ControlMessageFormat::LengthPrefixed16 {
            maximum: frame.len(),
        },
        &frame,
    )
    .await?;
    send.finish_send().await?;
    Ok(())
}

async fn read_active_message(exchange: &ControlExchange, length: usize) -> io::Result<Vec<u8>> {
    let header = exchange
        .recv_message(ControlMessageFormat::Fixed { length: 2 })
        .await?;
    if usize::from(u16::from_be_bytes(header.try_into().unwrap())) != length {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    exchange
        .recv_message(ControlMessageFormat::Fixed { length })
        .await
}
#[doc(hidden)]
pub async fn read_active_hello(recv: &ControlExchange) -> io::Result<ActiveHello> {
    decode_active_hello(&read_active_message(recv, ACTIVE_HELLO_LEN).await?)
}

impl ProtectedAttempt {
    fn improvement_plans(self) -> Vec<PathPlan> {
        if self.local_runtime == Platform::Native && self.peer_runtime == Platform::Native {
            if self.mutual & (UDP | TCP) != 0 {
                vec![PathPlan::Native {
                    tcp: self.mutual & TCP != 0,
                    udp: self.mutual & UDP != 0,
                }]
            } else {
                // Native↔native uses its accepted UDP/TCP path family here;
                // RTC is reserved for mixed runtime pairs in this slice.
                Vec::new()
            }
        } else if self.mutual & RTC != 0 {
            vec![PathPlan::Rtc]
        } else {
            Vec::new()
        }
    }
}

#[doc(hidden)]
pub async fn open_active_stream(
    control: &(impl AuthenticatedControl + ?Sized),
) -> io::Result<ControlExchange> {
    if control.side().is_client() {
        control.open_control_exchange().await
    } else {
        control.accept_control_exchange().await
    }
}

/// The original business owner can narrow M while restricted C stays confined.
pub trait ActiveEndpoint: Sync {
    type Session: AuthenticatedControl + Clone;
    fn active_session(&self, original: &Connection) -> Self::Session;
    fn ordinary_endpoint(&self) -> Option<&Endpoint>;
}
impl ActiveEndpoint for Endpoint {
    type Session = Connection;
    fn active_session(&self, original: &Connection) -> Connection {
        original.clone()
    }
    fn ordinary_endpoint(&self) -> Option<&Endpoint> {
        Some(self)
    }
}
impl ActiveEndpoint for iroh::endpoint::RestrictedEndpoint {
    type Session = iroh::endpoint::ControlHandle;
    fn active_session(&self, original: &Connection) -> Self::Session {
        self.control_handle(original)
    }
    fn ordinary_endpoint(&self) -> Option<&Endpoint> {
        None
    }
}

async fn active_session<C: AuthenticatedControl + Clone, A: MemberPathAdapter<C>>(
    endpoint: Option<&Endpoint>,
    original: C,
    control: &C,
    adapter: &A,
    attempt: AttemptContext,
    local: ActiveHello,
    peer_hello: ActiveHello,
    log: AttemptLog,
) -> io::Result<crate::session_maintenance::CommittedPath> {
    // The active control initiator/responder owns RTC offer/answer roles;
    // `ProtectedAttempt::quic_dialer` still derives the original M's QUIC
    // dialing side independently.
    let role = AttemptRole::initial(control);
    let original_binding = crate::connection_recovery_core::binding(&original)?;
    if peer_hello.role != role.opposite()
        || local.role != role
        || local.binding != original_binding
        || peer_hello.binding != original_binding
        || control.remote_id() != original.remote_id()
    {
        return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
    }
    RuntimeCapabilities {
        runtime: local.runtime,
        supported: local.supported,
        permitted: local.permitted,
        rtc_role: local.rtc_role,
    }
    .validate(role)?;
    RuntimeCapabilities {
        runtime: peer_hello.runtime,
        supported: peer_hello.supported,
        permitted: peer_hello.permitted,
        rtc_role: peer_hello.rtc_role,
    }
    .validate(peer_hello.role)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"miopunch/active-improvement/1");
    if role == AttemptRole::Initiator {
        hasher.update(&local.nonce);
        hasher.update(&peer_hello.nonce);
    } else {
        hasher.update(&peer_hello.nonce);
        hasher.update(&local.nonce);
    }
    let id: [u8; 16] = hasher.finalize().as_bytes()[..16].try_into().unwrap();
    let log = log.with_shared(id);
    log.event("attempt-associated", "succeeded", Value::Null);
    let protected = ProtectedAttempt {
        id,
        role,
        rtc_role: local.rtc_role,
        local_runtime: local.runtime,
        peer_runtime: peer_hello.runtime,
        mutual: local.permitted & peer_hello.permitted,
        log,
        deadline: attempt.deadline,
    };
    adapter
        .check(&original, SessionPurpose::MemberBusiness)
        .await?;
    adapter
        .check(control, SessionPurpose::ActiveImprovement)
        .await?;
    let revision = adapter.authorization_revision(&original, SessionPurpose::MemberBusiness)?;
    if adapter.authorization_revision(&original, SessionPurpose::MemberBusiness)? != revision {
        return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
    }
    let plans = protected.improvement_plans();
    if plans.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no permitted direct mechanism",
        ));
    }
    let mut prepared = None;
    for plan in plans {
        match log
            .phase("candidate", json!({"plan":format!("{plan:?}")}))
            .run(adapter.prepare_active(endpoint, &original, control, protected, plan))
            .await
        {
            Ok(mut candidate) => {
                candidate.log = Some(log);
                prepared = Some(candidate);
                break;
            }
            Err(error) => {
                let error = active_control_error(control, error);
                if crate::session_maintenance::MaintenanceDeferral::from_error(&error).is_some() {
                    return Err(error);
                }
                adapter
                    .check(&original, SessionPurpose::MemberBusiness)
                    .await?;
                adapter
                    .check(control, SessionPurpose::ActiveImprovement)
                    .await?;
                if crate::session_maintenance::LocalNatBudgetError::is_local_limit(&error)
                    || matches!(
                        ControlFailure::from_io(&error),
                        Some(
                            ControlFailure::IdentityOrAdmissionRejected
                                | ControlFailure::InvalidControl
                        )
                    )
                {
                    return Err(error);
                }
                if n0_future::time::Instant::now() >= attempt.deadline {
                    return Err(ControlFailure::DeadlineExceeded.into_io());
                }
            }
        }
    }
    let mut prepared = prepared.ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
    prepared.check(&original, false)?;
    let path_id = prepared
        .path_id
        .clone()
        .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
    adapter.active_diagnostic(&original, control, "common-ready-begin");

    // The first C stream is owned by the adapter's bounded candidate protocol.
    // A second strictly framed stream carries the bilateral commit barrier.
    let ready = log
        .phase("ready", json!({"pathId":prepared.path_id}))
        .run(async {
            let ready = n0_future::time::timeout(
                attempt
                    .deadline
                    .saturating_duration_since(n0_future::time::Instant::now()),
                open_active_stream(control),
            )
            .await
            .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
            write_active_frame(
                &ready,
                ACTIVE_READY_KIND,
                protected.id,
                prepared.watermark,
                original.stable_id(),
                control.stable_id(),
            )
            .await?;
            adapter.active_diagnostic(&original, control, "common-ready-sent");
            let _peer_watermark = n0_future::time::timeout(
                attempt
                    .deadline
                    .saturating_duration_since(n0_future::time::Instant::now()),
                read_active_frame::<C, A>(
                    &ready,
                    ACTIVE_READY_KIND,
                    protected.id,
                    original.stable_id(),
                    control.stable_id(),
                    adapter,
                    attempt.deadline,
                ),
            )
            .await
            .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
            adapter.active_diagnostic(&original, control, "common-peer-ready");
            Ok::<_, io::Error>(ready)
        })
        .await?;
    log.phase("commit", json!({"pathId":prepared.path_id}))
        .run(async {
            adapter
                .check(&original, SessionPurpose::MemberBusiness)
                .await?;
            adapter
                .check(control, SessionPurpose::ActiveImprovement)
                .await?;
            if adapter.authorization_revision(&original, SessionPurpose::MemberBusiness)?
                != revision
            {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            }
            prepared.check(&original, true)?;
            if let Some(retain) = prepared.retain.take() {
                adapter.active_diagnostic(&original, control, "common-retain-begin");
                retain().await?;
                adapter.active_diagnostic(&original, control, "common-retain-returned");
            }
            prepared.check(&original, true)?;
            write_active_frame(
                &ready,
                ACTIVE_COMMITTED_KIND,
                protected.id,
                prepared.watermark,
                original.stable_id(),
                control.stable_id(),
            )
            .await?;
            let _peer_final = n0_future::time::timeout(
                attempt
                    .deadline
                    .saturating_duration_since(n0_future::time::Instant::now()),
                read_active_frame::<C, A>(
                    &ready,
                    ACTIVE_COMMITTED_KIND,
                    protected.id,
                    original.stable_id(),
                    control.stable_id(),
                    adapter,
                    attempt.deadline,
                ),
            )
            .await
            .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
            adapter.active_diagnostic(&original, control, "peer-committed-observed");
            // Give the queued COMMITTED bytes a transport acknowledgement
            // before returning to the C owner, which closes C on drop.
            if ready.finish_send_confirmed().await.is_err() {
                adapter.active_diagnostic(&original, control, "post-committed-send-finish-failed");
            }
            adapter
                .check(&original, SessionPurpose::MemberBusiness)
                .await?;
            adapter.active_diagnostic(&original, control, "post-committed-original-checked");
            // Peer COMMITTED completes C's protocol role. Its peer may now close C;
            // only current original-M authorization and candidate proof govern commit.
            if adapter.authorization_revision(&original, SessionPurpose::MemberBusiness)?
                != revision
            {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            }
            prepared.check(&original, true)?;
            prepared.committed();
            adapter.active_diagnostic(&original, control, "rollback-disarmed");
            Ok::<_, io::Error>(())
        })
        .await?;
    adapter.committed(
        &original,
        serde_json::json!({"event":"active-improvement-committed","version":1,
            "stableId":original.stable_id(),"controlStableId":control.stable_id(),
            "pathId":prepared.path_id,"route":prepared.route.to_string(),
            "freshAck":true,"bothReady":true,
            "authorizationRevision":revision}),
    );
    Ok(crate::session_maintenance::CommittedPath {
        stable_id: original.stable_id(),
        address: prepared.route.clone(),
        path_id,
        revision,
    })
}

#[doc(hidden)]
pub const ACTIVE_DEFERRED_CODE: u32 = 0x4d49_4f01;

pub fn close_active_failure(control: &(impl AuthenticatedControl + ?Sized), error: &io::Error) {
    if crate::session_maintenance::MaintenanceDeferral::from_error(error).is_some() {
        control.close(ACTIVE_DEFERRED_CODE.into(), b"active improvement deferred");
    } else {
        control.close(0u32.into(), b"active improvement failed");
    }
}

#[doc(hidden)]
pub fn active_control_error(
    control: &(impl AuthenticatedControl + ?Sized),
    error: io::Error,
) -> io::Error {
    if error.kind() != io::ErrorKind::InvalidData
        && crate::session_maintenance::MaintenanceDeferral::from_error(&error).is_none()
        && matches!(control.close_reason(), Some(iroh::endpoint::ConnectionError::ApplicationClosed(close))
            if close.error_code == ACTIVE_DEFERRED_CODE.into())
    {
        crate::session_maintenance::MaintenanceDeferral::Remote.into()
    } else {
        error
    }
}

/// Run the active improvement protocol on an already connected restricted C.
/// The original M is retained independently; C carries only bounded control.
pub async fn improve_existing<E: ActiveEndpoint, A: MemberPathAdapter<E::Session>>(
    endpoint: &E,
    original: &Connection,
    control: &E::Session,
    adapter: &A,
    attempt: AttemptContext,
    mut log: AttemptLog,
    seal_hello: impl FnOnce() -> io::Result<()>,
) -> io::Result<crate::session_maintenance::CommittedPath> {
    if control.alpn() != ACTIVE_IMPROVEMENT_ALPN
        || original.remote_id() != control.remote_id()
        || original.close_reason().is_some()
    {
        return Err(ControlFailure::DataPathUnavailable.into_io());
    }
    let binding = crate::connection_recovery_core::binding(original)?;
    let role = AttemptRole::initial(control);
    let original = endpoint.active_session(original);
    log.original = Some(original.stable_id());
    log.control = Some(control.stable_id());
    log.route_phase_id = control.diagnostic_dial().map(|(_, route)| route);
    let local = active_hello(adapter.capabilities_for(&original, role), role, binding);
    let exchange = log
        .phase("control-establishment", Value::Null)
        .run(n0_future::time::timeout(
            attempt
                .deadline
                .saturating_duration_since(n0_future::time::Instant::now()),
            open_active_stream(control),
        ))
        .await
        .map_err(|_| ControlFailure::DeadlineExceeded.into_io())?
        .map_err(|error| active_control_error(control, error))?;
    let peer = log
        .phase("hello", Value::Null)
        .run(async {
            write_active_hello(&exchange, local).await?;
            let peer = n0_future::time::timeout(
                attempt
                    .deadline
                    .saturating_duration_since(n0_future::time::Instant::now()),
                read_active_hello(&exchange),
            )
            .await
            .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
            Ok::<_, io::Error>(peer)
        })
        .await
        .map_err(|error| active_control_error(control, error))?;
    seal_hello()?;
    log.phase("active-session", Value::Null)
        .run(active_session(
            endpoint.ordinary_endpoint(),
            original,
            control,
            adapter,
            attempt,
            local,
            peer,
            log,
        ))
        .await
}

/// Fault fixture using the real active hello framing on an authenticated C.
/// A deliberately different original exporter must fail before candidate setup.
#[cfg(all(feature = "rtc-probe", any(test, feature = "miopunch-test-hooks")))]
pub async fn wrong_active_binding_fixture(
    original: &Connection,
    control: &(impl AuthenticatedControl + ?Sized),
    caps: RuntimeCapabilities,
    deadline: n0_future::time::Instant,
) -> io::Result<io::Result<()>> {
    if original.close_reason().is_some()
        || control.close_reason().is_some()
        || control.remote_id() != original.remote_id()
        || control.alpn() != ACTIVE_IMPROVEMENT_ALPN
    {
        return Err(ControlFailure::InvalidControl.into_io());
    }
    let role = AttemptRole::initial(control);
    let mut binding = crate::connection_recovery_core::binding(original)?;
    binding[0] ^= 1;
    n0_future::time::timeout(
        deadline.saturating_duration_since(n0_future::time::Instant::now()),
        async {
            let exchange = open_active_stream(control).await?;
            write_active_hello(&exchange, active_hello(caps, role, binding)).await?;
            // Outer success proves the exact faulty hello was accepted by the
            // actual QUIC stream write; the inner result observes the response.
            Ok(read_active_hello(&exchange).await.map(|_| ()))
        },
    )
    .await
    .map_err(|_| ControlFailure::DeadlineExceeded.into_io())?
}

/// Server-side active-control entry. The hello's exporter binding selects the
/// exact original M from the existing weak registry/gate lookup.
pub async fn serve_active_session<E, A, F>(
    endpoint: &E,
    control: &E::Session,
    adapter: &A,
    registry: &crate::session_maintenance::SessionMaintenance,
    responder_deadline: n0_future::time::Instant,
    lookup: F,
) -> io::Result<()>
where
    E: ActiveEndpoint,
    A: MemberPathAdapter<E::Session>,
    F: Fn(iroh::EndpointId, &[u8; 32]) -> Option<Connection>,
{
    let deadline = control
        .caller_deadline()
        .map(|deadline| deadline.min(responder_deadline))
        .unwrap_or(responder_deadline);
    let role = AttemptRole::initial(control);
    // The initiator's reason is local diagnostic context, never a wire field.
    let mut log = AttemptLog::new(role, "incoming_active_control");
    log.control = Some(control.stable_id());
    let exchange = log
        .phase("control-establishment", Value::Null)
        .run(n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            open_active_stream(control),
        ))
        .await
        .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
    let (peer, original, local) = log
        .phase("hello", Value::Null)
        .run(async {
            let peer = n0_future::time::timeout(
                deadline.saturating_duration_since(n0_future::time::Instant::now()),
                read_active_hello(&exchange),
            )
            .await
            .map_err(|_| ControlFailure::DeadlineExceeded.into_io())??;
            let original = lookup(control.remote_id(), &peer.binding)
                .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
            let bound = endpoint.active_session(&original);
            if control.alpn() != ACTIVE_IMPROVEMENT_ALPN
                || role != AttemptRole::Responder
                || peer.role != role.opposite()
                || control.remote_id() != original.remote_id()
                || crate::connection_recovery_core::binding(&original)? != peer.binding
            {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            }
            RuntimeCapabilities {
                runtime: peer.runtime,
                supported: peer.supported,
                permitted: peer.permitted,
                rtc_role: peer.rtc_role,
            }
            .validate(peer.role)?;
            adapter
                .check(&bound, SessionPurpose::MemberBusiness)
                .await?;
            adapter
                .check(control, SessionPurpose::ActiveImprovement)
                .await?;
            let local = active_hello(adapter.capabilities_for(&bound, role), role, peer.binding);
            Ok::<_, io::Error>((peer, original, local))
        })
        .await?;
    log.original = Some(original.stable_id());
    let attempt = AttemptContext::new(deadline, tokio_util::sync::CancellationToken::new());
    use crate::session_maintenance::{MaintenanceError, Reservation};
    let reservation = match registry.acquire_incoming(&original, &attempt) {
        Ok(Reservation::Owned(lease)) => Ok(lease),
        Ok(Reservation::Pending(wait)) => {
            let phase = log.phase("hello-arbitration", Value::Null);
            let result = match wait.wait().await {
                Ok(_) => registry.acquire(&original, &attempt, ()),
                Err(error) => Err(error),
            };
            phase.finish(if result.is_ok() {
                "handed-off"
            } else {
                "failed"
            });
            result
        }
        Err(error) => Err(error),
    };
    let mut lease = match reservation {
        Ok(lease) => lease,
        Err(MaintenanceError::Busy) => {
            let error = crate::session_maintenance::MaintenanceDeferral::Remote.into();
            close_active_failure(control, &error);
            return Err(error);
        }
        Err(error) => return Err(ControlFailure::Active(error).into_io()),
    };
    let work = async {
        write_active_hello(&exchange, local).await?;
        active_session(
            endpoint.ordinary_endpoint(),
            endpoint.active_session(&original),
            control,
            adapter,
            attempt,
            local,
            peer,
            log,
        )
        .await
    };
    let result = lease
        .run_ref(log.phase("active-session", Value::Null).run(work))
        .await
        .map_err(|error| ControlFailure::Active(error).into_io())?;
    match result {
        Ok(path) => {
            lease.completed(crate::session_maintenance::Completion::Active(path));
            Ok(())
        }
        Err(error) => {
            close_active_failure(control, &error);
            Err(error)
        }
    }
}

#[cfg(test)]
mod active_wire_tests {
    use super::*;

    #[test]
    fn fresh_ack_reports_failure_and_rejects_an_expired_deadline() {
        let future = n0_future::time::Instant::now() + std::time::Duration::from_secs(60);
        assert!(!fresh_ack_before_deadline(future, || Ok(false)).unwrap());
        assert!(fresh_ack_before_deadline(future, || Ok(true)).unwrap());
        assert_eq!(
            fresh_ack_before_deadline(future, || Err(io::ErrorKind::BrokenPipe.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            fresh_ack_before_deadline(n0_future::time::Instant::now(), || panic!(
                "expired acknowledgement must not be queried"
            ))
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn contact_availability_keeps_its_classification_after_route_selection() {
        let unavailable =
            ContactDialFailure::Unavailable(ConnectError::Transport("same cause".into()));
        let terminal = ContactDialFailure::Terminal(ConnectError::Transport("same cause".into()));
        assert_eq!(
            unavailable.error().to_string(),
            terminal.error().to_string()
        );
        assert!(matches!(
            &unavailable,
            ContactDialFailure::Unavailable(ConnectError::Transport(_))
        ));
        assert!(matches!(
            &terminal,
            ContactDialFailure::Terminal(ConnectError::Transport(_))
        ));
        assert!(matches!(
            unavailable.into_error(),
            ConnectError::Transport(_)
        ));
        assert!(matches!(terminal.into_error(), ConnectError::Transport(_)));
        assert!(matches!(
            ContactDialFailure::Unavailable(ConnectError::DataPathUnavailable).into_error(),
            ConnectError::DataPathUnavailable
        ));
        assert!(matches!(
            ContactDialFailure::Terminal(ConnectError::IdentityOrAdmissionRejected).into_error(),
            ConnectError::IdentityOrAdmissionRejected
        ));
    }

    #[test]
    fn admission_classification_uses_the_original_cause() {
        use crate::session_maintenance::{LocalNatBudgetError, MaintenanceDeferral};

        let invalid = ControlFailure::InvalidControl.into_io();
        assert!(matches!(
            ConnectError::from_admission(&invalid),
            ConnectError::InvalidControl
        ));
        let same_text = io::Error::new(invalid.kind(), invalid.to_string());
        assert!(matches!(
            ConnectError::from_admission(&same_text),
            ConnectError::DataPathUnavailable
        ));

        let deferred = io::Error::from(MaintenanceDeferral::Remote);
        assert!(matches!(
            ConnectError::from_admission(&deferred),
            ConnectError::PathDeferred { remote: true }
        ));
        let same_text = io::Error::new(deferred.kind(), deferred.to_string());
        assert!(matches!(
            ConnectError::from_admission(&same_text),
            ConnectError::DataPathUnavailable
        ));

        let budget = io::Error::from(LocalNatBudgetError::Rounds);
        assert!(
            matches!(ConnectError::from_admission(&budget), ConnectError::LocalNatBudget(message) if message == budget.to_string())
        );
    }

    #[test]
    fn bounded_active_hello_round_trips_and_rejects_mutation() {
        let hello = active_hello(
            RuntimeCapabilities {
                runtime: Platform::Browser,
                supported: RELAY | RTC,
                permitted: RTC,
                rtc_role: RtcRole::Offerer,
            },
            AttemptRole::Initiator,
            [7; 32],
        );
        let encoded = encode_active_hello(hello);
        assert_eq!(encoded.len(), ACTIVE_HELLO_LEN);
        let decoded = decode_active_hello(&encoded).unwrap();
        assert_eq!(decoded.role, hello.role);
        assert_eq!(decoded.runtime, hello.runtime);
        assert_eq!(decoded.supported, hello.supported);
        assert_eq!(decoded.permitted, hello.permitted);
        assert_eq!(decoded.rtc_role, hello.rtc_role);
        assert_eq!(decoded.nonce, hello.nonce);
        assert_eq!(decoded.binding, hello.binding);

        let mut wrong_kind = encoded;
        wrong_kind[5] = ACTIVE_READY_KIND;
        assert!(decode_active_hello(&wrong_kind).is_err());
        assert!(decode_active_hello(&wrong_kind[..ACTIVE_HELLO_LEN - 1]).is_err());
    }

    #[tokio::test]
    async fn run_contact_stage_bounds_earlier_stage_so_later_fallback_keeps_budget() {
        let parent = AttemptContext::new(
            n0_future::time::Instant::now() + std::time::Duration::from_millis(400),
            tokio_util::sync::CancellationToken::new(),
        );
        let earlier = run_contact_stage(&parent, 1, |stage_attempt| async move {
            let err = stage_attempt
                .run(std::future::pending::<Result<(), ConnectError>>())
                .await
                .unwrap_err();
            Err::<(), _>(ContactDialFailure::Terminal(err))
        })
        .await;
        assert!(
            matches!(
                earlier,
                Err(ContactDialFailure::Unavailable(
                    ConnectError::DeadlineExceeded
                ))
            ),
            "earlier stage share timeout must become Unavailable while parent budget remains"
        );
        assert!(!parent.cancellation.is_cancelled());
        assert!(
            parent
                .deadline
                .saturating_duration_since(n0_future::time::Instant::now())
                > std::time::Duration::from_millis(50)
        );

        let final_stage = run_contact_stage(&parent, 0, |stage_attempt| async move {
            assert!(!stage_attempt.cancellation.is_cancelled());
            Ok::<_, ContactDialFailure>("cold-direct-ok")
        })
        .await;
        assert!(matches!(final_stage, Ok("cold-direct-ok")));

        let expiring = AttemptContext::new(
            n0_future::time::Instant::now() + std::time::Duration::from_millis(40),
            tokio_util::sync::CancellationToken::new(),
        );
        let terminal = run_contact_stage(&expiring, 0, |stage_attempt| async move {
            let err = stage_attempt
                .run(std::future::pending::<Result<(), ConnectError>>())
                .await
                .unwrap_err();
            Err::<(), _>(ContactDialFailure::Terminal(err))
        })
        .await;
        assert!(
            matches!(
                terminal,
                Err(ContactDialFailure::Terminal(ConnectError::DeadlineExceeded))
            ),
            "final stage exhausting caller budget must stay Terminal(DeadlineExceeded)"
        );
    }
}

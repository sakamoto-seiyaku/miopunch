//! Connection ownership for the native, ordinary member ALPN.

use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex, Weak},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{mpsc, watch},
    time::{self, Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{
    BindError, Builder, ConnectError, ConnectOptions, ConnectingError, Connection, ConnectionError,
    ControlConfirmation, ControlConnection, ControlExchange, ControlHandle, ControlMessageFormat,
    DataPathPermit, Endpoint, EndpointAddr, EndpointId, ExportKeyingMaterialError, PathId,
    PathList, RecvStream, RelayResourceUse, RestrictedBuilder, RestrictedEndpoint, SendStream,
    Side, TransportAddr, WeakControlConnection,
    restricted::{AdmissionOutcome, BoxFuture, DynEndpointAdmission},
};

mod stream;
pub use stream::{MemberStream, MemberStreamLease};
use stream::{OpeningFence, StreamKind, read_stream_kind};
mod session;
pub use session::MemberFusionEvent;
use session::*;
pub(super) use session::{MEMBER_ADMISSION_DENIED, SUPERSEDED_REASON};
mod activity;
pub use activity::MemberRetention;
use activity::{Activity, StandbyPool};
mod bootstrap;
pub(crate) mod building;
#[cfg(feature = "miopunch-test-hooks")]
pub(super) mod commit_fixture;
pub(crate) mod physical;
pub use physical::MemberPunching;
mod dial;
mod direct;
pub(super) mod udp;
pub use dial::{MemberDialOptions, MemberDialSource};

/// How this caller obtained or started waiting for a shared member connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemberAcquisition {
    /// The owner already had a live, selected connection.
    Reused,
    /// The owner was already setting up a connection for this member.
    Joined {
        /// Application diagnostic ID of the outbound dial, when one exists.
        local_attempt_id: Option<usize>,
        /// Diagnostic ID shared by the peer's overlapping inbound candidates.
        incoming_attempt_id: Option<usize>,
    },
    /// The caller started a shared outbound dial.
    Started {
        /// Application diagnostic ID of this dial, when supplied.
        local_attempt_id: Option<usize>,
    },
}
use direct::{PathCandidates, watch_path_candidates};
pub use udp::{MemberUdpConfig, MemberUdpPlan, MemberUdpTraversalReport};

/// A transport-owned candidate on this member connection. Its preparation
/// retains the physical resources until iroh commits the verified path.
#[derive(derive_more::Debug)]
pub struct MemberDirectCandidate {
    pub(crate) network_validity: Option<super::ObservationValidity>,
    remote: iroh_base::CustomAddr,
    #[debug(skip)]
    retain: Box<dyn FnOnce() -> io::Result<()> + Send>,
}

impl MemberDirectCandidate {
    /// Retain the candidate on commit. Dropping this value drops the captured
    /// temporary transport resources.
    pub fn new(
        remote: iroh_base::CustomAddr,
        retain: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> Self {
        Self {
            network_validity: None,
            remote,
            retain: Box::new(retain),
        }
    }

    /// Keep the transport's actual source binding valid through QUIC commit.
    pub fn with_network_validity(mut self, validity: super::ObservationValidity) -> Self {
        self.network_validity = Some(validity);
        self
    }
}

// A peer may finish its send direction immediately after its final frame.
// Read that frame before running the local commit, which owns the rollback guards.
async fn confirm_member_path<T>(
    expected: &[u8],
    send: impl Future<Output = io::Result<()>>,
    receive: impl Future<Output = io::Result<Vec<u8>>>,
    commit: impl Future<Output = io::Result<T>>,
    #[cfg(feature = "miopunch-test-hooks")] fixture: (&commit_fixture::Gate, &ControlExchange),
) -> io::Result<T> {
    #[cfg(feature = "miopunch-test-hooks")]
    let (gate, exchange) = fixture;
    #[cfg(feature = "miopunch-test-hooks")]
    let mut hold = gate.take();
    #[cfg(feature = "miopunch-test-hooks")]
    if let Some(hold) = &mut hold {
        hold.pause(
            commit_fixture::PathCommitPoint::BeforeConfirmation,
            exchange,
        )
        .await?;
    }
    let (_, received) = tokio::try_join!(send, receive)?;
    if received != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected member path confirmation",
        ));
    }
    #[cfg(feature = "miopunch-test-hooks")]
    if let Some(hold) = &mut hold {
        hold.pause(commit_fixture::PathCommitPoint::AfterConfirmation, exchange)
            .await?;
    }
    let result = commit.await?;
    #[cfg(feature = "miopunch-test-hooks")]
    if let Some(hold) = hold {
        hold.retained();
    }
    Ok(result)
}

const REPAIR_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, derive_more::Debug)]
struct RepairContact {
    #[debug(skip)]
    exchange: Arc<
        dyn Fn(
                Connection,
                MemberRepairContacts,
                Instant,
                CancellationToken,
            ) -> BoxFuture<'static, ()>
            + Send
            + Sync,
    >,
}

#[derive(Clone, derive_more::Debug)]
struct RepairExchange {
    #[debug(skip)]
    run: Arc<
        dyn Fn(
                Connection,
                ControlExchange,
                bool,
                Instant,
                CancellationToken,
            ) -> BoxFuture<'static, io::Result<(TransportAddr, u64)>>
            + Send
            + Sync,
    >,
}

async fn repair_original(
    original: &Connection,
    exchange: &RepairExchange,
    deadline: Instant,
    cancel: CancellationToken,
) -> io::Result<(TransportAddr, u64)> {
    let work = async {
        let stream = open_repair_exchange(original).await?;
        (exchange.run)(original.clone(), stream, true, deadline, cancel.clone()).await
    };
    tokio::select! { biased;
        _ = original.closed() => Err(io::ErrorKind::NotConnected.into()),
        _ = cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
        result = time::timeout_at(deadline, work) => result.map_err(|_| io::ErrorKind::TimedOut)?,
    }
}

async fn open_repair_exchange(original: &Connection) -> io::Result<ControlExchange> {
    let (mut send, recv) = original.open_bi().await.map_err(io::Error::other)?;
    send.write_all(&[StreamKind::PathRepair as u8])
        .await
        .map_err(io::Error::other)?;
    Ok(ControlExchange::from_streams(send, recv))
}

/// Application authorization for the native member ALPN.
pub trait MemberFusionAdmission: std::fmt::Debug + Send + Sync {
    /// Authenticate the peer as a member of this network. The confirmation
    /// checks local readiness after the endpoint proves the data path.
    fn authorize<'a>(
        &'a self,
        connection: &'a ControlConnection,
    ) -> impl Future<Output = io::Result<ControlConfirmation>> + Send + 'a;

    /// Observe the actual member data-path qualification following authorization.
    /// The returned callback is dropped if qualification is cancelled.
    fn observe_path_validation(
        &self,
        _connection: &ControlConnection,
    ) -> impl FnOnce(Result<Option<PathId>, &io::Error>) + Send + 'static {
        |_| {}
    }

    /// Optionally prepare an application-owned custom data path during restricted
    /// bootstrap. The default keeps the endpoint's original native behavior.
    fn prepare_member_data<'a>(
        &'a self,
        _connection: &'a ControlConnection,
        _allowed: &'a [u64],
    ) -> impl Future<Output = io::Result<Option<AdmissionOutcome>>> + Send + 'a {
        async { Ok(None) }
    }

    /// Check current authorization again before handing off the selected connection.
    fn is_current(&self, connection: &ControlConnection) -> bool;

    /// Native UDP observation resources and per-round limits for this endpoint.
    fn udp_config(&self) -> Option<&MemberUdpConfig> {
        None
    }

    /// Local backoff base for unsuccessful automatic path improvements.
    fn path_retry_base(&self) -> Duration {
        Duration::from_secs(1)
    }

    /// Current authorized learning scope of the admitted original connection.
    fn udp_scope(&self, _connection: &Connection) -> Option<super::nat_selector::LearningScope> {
        None
    }

    /// Decide whether the named carrier is currently eligible for member data.
    /// For IP, native relay, and online direct carriers this can run under the
    /// QUIC packet lock. The callback must not access a connection or block.
    fn permits_data_path(&self, remote: &TransportAddr) -> bool {
        matches!(remote, TransportAddr::Relay(_))
    }

    /// Whether bootstrap may wait for an ordinary IP path. Each actual
    /// candidate still requires permission through `permits_data_path`.
    fn ip_data_enabled(&self) -> bool {
        true
    }

    /// Custom data carriers the application registered for current members.
    fn custom_data_transports(&self) -> Vec<u64> {
        Vec::new()
    }

    /// Direct transport capabilities installed for this member policy.
    fn member_direct(&self) -> Option<&dyn MemberDirectPaths> {
        None
    }

    /// Custom carrier for explicitly permitted member data relay candidates.
    /// These are data paths and never qualify a signaling-only contact.
    fn member_relay_transport(&self) -> Option<u64> {
        None
    }

    /// Whether the route addresses use the same forwarding member.
    fn shares_member_relay(
        &self,
        _local: &iroh_base::CustomAddr,
        _remote: &iroh_base::CustomAddr,
    ) -> bool {
        false
    }

    /// Allow an installed custom carrier to establish only the protected
    /// member bootstrap. Business still needs an eligible, verified data path.
    fn permits_restricted_contact(&self, _address: &iroh_base::CustomAddr) -> bool {
        false
    }

    /// Register the selected connection with the application's revocation policy.
    fn business_released(&self, _connection: &Connection) {}

    /// Observe messages of the existing bilateral admission stage.
    fn selection_event(&self, _connection: &ControlConnection, _event: MemberFusionEvent) {}
}

/// The application's direct transport on a shared member connection.
pub trait MemberDirectPaths: std::fmt::Debug + Send + Sync {
    /// Custom transport ID, subject to the endpoint's data-carrier allowlist.
    fn transport_id(&self) -> u64;

    /// Decide whether a direct candidate may be advertised or attempted.
    /// May run under the QUIC packet lock, so this must not block.
    fn permits_candidate(&self, address: &iroh_base::CustomAddr) -> bool;

    /// Primary TCP listener for repair on the existing connection.
    fn binding(&self) -> Option<std::net::SocketAddr> {
        None
    }

    /// Actual TCP listeners available to independent address-family attempts.
    fn bindings(&self) -> Vec<std::net::SocketAddr> {
        self.binding().into_iter().collect()
    }

    /// Observation destinations used by the coordinated TCP binding.
    fn observers(&self) -> Vec<crate::RelayUrl> {
        Vec::new()
    }

    /// Caller budget and minimum interval for coordinated TCP attempts.
    fn traversal(&self) -> Option<(Duration, Duration)> {
        None
    }

    /// Prepare a direct candidate on the admitted original. The reservation
    /// can be released as soon as physical work finishes, before QUIC validation.
    fn prepare<'a>(
        &'a self,
        _connection: &'a ControlHandle,
        _exchange: &'a ControlExchange,
        _physical: MemberPunching,
    ) -> BoxFuture<'a, io::Result<MemberDirectCandidate>> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    /// Prepare on the control-only original. On commit the candidate must
    /// retain the exact bootstrap circuit.
    fn prepare_bootstrap<'a>(
        &'a self,
        _connection: &'a ControlHandle,
        _exchange: &'a ControlExchange,
        _physical: MemberPunching,
    ) -> BoxFuture<'a, io::Result<MemberDirectCandidate>> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }
}

#[derive(Debug)]
struct Admission<A> {
    inner: A,
    fusion: Arc<Fusion>,
    alternate: Option<(Vec<u8>, Arc<dyn DynEndpointAdmission>)>,
    custom_data_limit: Option<Vec<u64>>,
}

impl<A: MemberFusionAdmission> DynEndpointAdmission for Admission<A> {
    fn alternate_protocol(&self, alpn: &[u8]) -> Option<&dyn DynEndpointAdmission> {
        let (member, fallback) = self.alternate.as_ref()?;
        (member != alpn).then_some(fallback.as_ref())
    }

    fn admit<'a>(
        &'a self,
        connection: &'a ControlConnection,
    ) -> BoxFuture<'a, io::Result<AdmissionOutcome>> {
        Box::pin(async move {
            let confirmation = self.inner.authorize(connection).await?;
            let finish = self.inner.observe_path_validation(connection);
            let result = self.qualify_data_path(connection, confirmation).await;
            finish(result.as_ref().map(|outcome| match outcome {
                AdmissionOutcome::Accept(permit)
                | AdmissionOutcome::AcceptWithConfirmation { permit, .. } => Some(permit.path_id()),
                _ => None,
            }));
            result
        })
    }

    fn is_current(&self, connection: &ControlConnection) -> bool {
        self.inner.is_current(connection)
    }

    fn business_released(&self, connection: &Connection) {
        self.inner.business_released(connection);
    }

    fn application_protocol(&self) -> bool {
        true
    }

    fn member_fusion(&self) -> Option<&Fusion> {
        Some(&self.fusion)
    }

    fn member_path_retry_base(&self) -> Duration {
        self.inner.path_retry_base()
    }

    fn member_udp_config(&self) -> Option<&MemberUdpConfig> {
        self.inner.udp_config()
    }

    fn member_udp_scope(
        &self,
        connection: &Connection,
    ) -> Option<super::nat_selector::LearningScope> {
        self.inner.udp_scope(connection)
    }

    fn permits_member_data_path(&self, path: &TransportAddr) -> bool {
        self.inner.permits_data_path(path)
    }

    fn member_direct(&self) -> Option<&dyn MemberDirectPaths> {
        self.inner.member_direct()
    }

    fn member_relay_transport(&self) -> Option<u64> {
        self.inner.member_relay_transport().filter(|id| {
            self.custom_data_limit
                .as_ref()
                .is_none_or(|allowed| allowed.contains(id))
        })
    }

    fn shares_member_relay(
        &self,
        local: &iroh_base::CustomAddr,
        remote: &iroh_base::CustomAddr,
    ) -> bool {
        self.inner.shares_member_relay(local, remote)
    }

    fn fusion_event(&self, connection: &ControlConnection, event: MemberFusionEvent) {
        self.inner.selection_event(connection, event);
    }
}

impl<A: MemberFusionAdmission> Admission<A> {
    async fn qualify_data_path(
        &self,
        connection: &ControlConnection,
        confirmation: ControlConfirmation,
    ) -> io::Result<AdmissionOutcome> {
        let mut custom = self.inner.custom_data_transports();
        if let Some(allowed) = &self.custom_data_limit {
            custom.retain(|id| allowed.contains(id));
        }
        let permit = if connection.paths().iter().any(|path| {
            path.id() == PathId::ZERO
                && matches!(path.remote_addr(), TransportAddr::Custom(address)
                    if self.inner.permits_restricted_contact(address))
        }) {
            if let Some(outcome) = self.inner.prepare_member_data(connection, &custom).await? {
                return Ok(outcome);
            }
            bootstrap::qualify(connection, custom, self.inner.ip_data_enabled()).await?
        } else {
            let path = connection
                .paths()
                .iter()
                .filter(|path| {
                    self.inner.permits_data_path(path.remote_addr())
                        && match path.remote_addr() {
                            TransportAddr::Relay(url) => connection
                                .endpoint
                                .inner
                                .static_config
                                .relay_resource_policy
                                .allows(url, RelayResourceUse::DataRelay),
                            TransportAddr::Ip(_) => true,
                            TransportAddr::Custom(addr) => custom.contains(&addr.id()),
                            _ => false,
                        }
                })
                .max_by_key(|path| path.is_selected())
                .map(|path| path.id())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotConnected, "no permitted member data path")
                })?;
            connection.qualify_data_path(path, custom).await?
        };
        Ok(AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation,
        })
    }
}

const MEMBER_DATA_UNAVAILABLE: &[u8] = b"no permitted member data path";
const DEFAULT_STANDBY_RECYCLE_GRACE: Duration = Duration::from_secs(30);

/// Configure the node owner for a single ordinary member ALPN.
#[derive(Debug)]
pub struct MemberFusionBuilder {
    inner: RestrictedBuilder,
    owner: Arc<Fusion>,
    alpn: Vec<u8>,
    setup: Duration,
    standby_recycle_grace: Duration,
}

impl MemberFusionBuilder {
    pub(super) fn new(
        mut builder: Builder,
        alpn: &[u8],
        admission: impl MemberFusionAdmission + 'static,
    ) -> Self {
        let owner = Arc::new(Fusion::default());
        let custom_data_limit = builder.miocube.restricted_data_custom_transports.take();
        let standby_recycle_grace = builder
            .miocube
            .member_standby_recycle_grace
            .take()
            .unwrap_or(DEFAULT_STANDBY_RECYCLE_GRACE);
        builder.miocube.admission = Some(Arc::new(Admission {
            inner: admission,
            fusion: owner.clone(),
            alternate: None,
            custom_data_limit,
        }));
        Self {
            inner: RestrictedBuilder::new(builder.alpns(vec![alpn.to_vec()])),
            owner,
            alpn: alpn.to_vec(),
            setup: Duration::from_secs(60),
            standby_recycle_grace,
        }
    }

    /// Maximum original admission budget for an inbound attempt or shared dial.
    pub fn admission_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.admission_timeout(timeout);
        self.setup = timeout;
        self
    }

    /// Idle grace period before recycling an unused secondary direct custom (TCP)
    /// path while healthy native UDP is primary. Defaults to 30 seconds.
    pub fn standby_recycle_grace(mut self, grace: Duration) -> Self {
        self.standby_recycle_grace = grace;
        self
    }

    /// Bind the member endpoint with its local idle maintenance allowance.
    pub async fn bind(self, idle_timeout: Duration) -> Result<MemberFusionEndpoint, BindError> {
        self.bind_with_retention(MemberRetention::IdleTimeout(idle_timeout))
            .await
    }

    /// Bind with an explicit member standby or idle-time policy.
    pub async fn bind_with_retention(
        self,
        retention: MemberRetention,
    ) -> Result<MemberFusionEndpoint, BindError> {
        self.owner.retention.set(retention).expect("new owner");
        self.owner
            .handoff_timeout
            .set(self.setup)
            .expect("new owner");
        self.owner
            .standby_recycle_grace
            .set(self.standby_recycle_grace)
            .expect("new owner");
        let endpoint = self.inner.bind().await?;
        let (incoming_tx, incoming) = mpsc::channel(INCOMING_NOTIFICATIONS);
        tokio::spawn(accept_connections(
            endpoint.clone(),
            self.owner.clone(),
            incoming_tx,
        ));
        Ok(MemberFusionEndpoint {
            inner: Arc::new(EndpointOwner {
                endpoint,
                fusion: self.owner,
                alpn: self.alpn,
                setup: self.setup,
                incoming: IncomingQueue::Standalone(tokio::sync::Mutex::new(incoming)),
            }),
        })
    }
}

pub(super) struct SharedOwner {
    fusion: Arc<Fusion>,
    incoming: Arc<SelectedQueue<Live>>,
}

pub(super) fn shared_policy(
    alpn: &[u8],
    admission: impl MemberFusionAdmission + 'static,
    fallback: Arc<dyn DynEndpointAdmission>,
    custom_data_limit: Option<Vec<u64>>,
    standby_recycle_grace: Option<Duration>,
    retention: MemberRetention,
    setup: Duration,
) -> (Arc<dyn DynEndpointAdmission>, SharedOwner) {
    let selected = Arc::new(SelectedQueue::default());
    let fusion = Arc::new(Fusion {
        selected: Some(selected.clone()),
        retention: retention.into(),
        handoff_timeout: setup.into(),
        standby_recycle_grace: standby_recycle_grace
            .unwrap_or(DEFAULT_STANDBY_RECYCLE_GRACE)
            .into(),
        ..Default::default()
    });
    let policy = Admission {
        inner: admission,
        fusion: fusion.clone(),
        alternate: Some((alpn.to_vec(), fallback)),
        custom_data_limit,
    };
    (
        Arc::new(policy),
        SharedOwner {
            fusion,
            incoming: selected,
        },
    )
}

impl SharedOwner {
    pub(super) fn attach(
        self,
        endpoint: RestrictedEndpoint,
        alpn: &[u8],
        setup: Duration,
    ) -> MemberFusionEndpoint {
        MemberFusionEndpoint {
            inner: Arc::new(EndpointOwner {
                endpoint,
                fusion: self.fusion,
                alpn: alpn.to_vec(),
                setup,
                incoming: IncomingQueue::Shared(self.incoming),
            }),
        }
    }
}

/// The node-owned first connection and idle lifetime for ordinary member traffic.
#[derive(Debug, Clone)]
pub struct MemberFusionEndpoint {
    inner: Arc<EndpointOwner>,
}

#[derive(Debug)]
enum IncomingQueue {
    Standalone(tokio::sync::Mutex<mpsc::Receiver<IncomingResult>>),
    Shared(Arc<SelectedQueue<Live>>),
}

#[derive(Debug)]
struct EndpointOwner {
    endpoint: RestrictedEndpoint,
    fusion: Arc<Fusion>,
    alpn: Vec<u8>,
    setup: Duration,
    incoming: IncomingQueue,
}

impl Drop for EndpointOwner {
    fn drop(&mut self) {
        self.fusion.shutdown.cancel();
    }
}

impl MemberFusionEndpoint {
    /// TLS identity of this member endpoint.
    pub fn id(&self) -> EndpointId {
        self.inner.endpoint.id()
    }

    /// Active construction peers in this endpoint's shared budget.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_building_peers(&self) -> Vec<EndpointId> {
        self.inner.fusion.building.active_peers()
    }

    /// Watch the owner's QAD results from its configured native UDP bindings.
    pub fn udp_observation(
        &self,
    ) -> impl n0_watcher::Watcher<Value = super::UdpObservation> + use<> {
        self.inner.endpoint.udp_observation()
    }

    /// Current endpoint addresses that can be announced to an admitted peer.
    pub fn addr(&self) -> EndpointAddr {
        let endpoint = &self.inner.endpoint.inner;
        let mut address = endpoint.addr();
        let config = &endpoint.inner.static_config;
        if let Some(id) = config
            .admission
            .as_ref()
            .and_then(|policy| policy.member_relay_transport())
        {
            address
                .addrs
                .extend(endpoint.inner.local_addr().into_iter().filter_map(|local| {
                    let TransportAddr::Custom(local) = local.into() else {
                        return None;
                    };
                    (local.id() == id && config.relay_resource_policy.allows_custom(&local))
                        .then_some(TransportAddr::Custom(local))
                }));
        }
        address
    }

    /// Inject a changed local candidate into the actual endpoint watcher.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub async fn test_add_external_addr(&self, address: std::net::SocketAddr) {
        self.inner.endpoint.inner.add_external_addr(address).await;
    }

    /// Wait for this endpoint's contact transport to become online.
    pub async fn online(&self) {
        self.inner.endpoint.online().await;
    }

    /// Observe a shared first dial without starting or joining it.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_member_dial_pending(&self, id: EndpointId) -> bool {
        self.inner
            .fusion
            .peers
            .lock()
            .expect("member peers lock")
            .get(&id)
            .and_then(Weak::upgrade)
            .is_some_and(|peer| peer.state.lock().expect("member peer lock").dial.is_some())
    }

    /// Notify the owner that local network observations must be renewed.
    pub async fn network_change(&self) {
        self.inner.endpoint.network_change().await;
    }

    /// Install the application's protected contact exchange for live-path repair.
    /// The owner starts it only for active originals without a working data path.
    /// The exchange uses the provided restricted contacts under one caller lifetime.
    pub fn set_repair_contact<F, Fut>(&self, exchange: F)
    where
        F: Fn(Connection, MemberRepairContacts, Instant, CancellationToken) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let contact = RepairContact {
            exchange: Arc::new(move |connection, contact, end, cancel| {
                Box::pin(exchange(connection, contact, end, cancel))
            }),
        };
        self.inner
            .fusion
            .repair_contact
            .set(contact)
            .expect("member repair contact already installed");
    }

    /// Install bounded path-repair messages carried by the admitted original.
    pub fn set_repair_exchange<F, Fut>(&self, exchange: F)
    where
        F: Fn(Connection, ControlExchange, bool, Instant, CancellationToken) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = io::Result<(TransportAddr, u64)>> + Send + 'static,
    {
        self.inner
            .fusion
            .repair_exchange
            .set(RepairExchange {
                run: Arc::new(move |original, stream, initiator, deadline, cancel| {
                    Box::pin(exchange(original, stream, initiator, deadline, cancel))
                }),
            })
            .expect("member original repair already installed");
    }
    /// Whether this exact selected original supports protected TCP repair.
    pub fn supports_direct_repair(&self, original: &Connection) -> bool {
        self.inner
            .fusion
            .selected(original.remote_id())
            .is_some_and(|live| {
                live.stable_id() == original.stable_id()
                    && live
                        .0
                        .path_candidates
                        .as_ref()
                        .is_some_and(|paths| paths.supports_traversal())
            })
    }

    /// Coordinate a replacement carrier over an independently authenticated
    /// contact. The caller binds the exchange to this original's TLS identity.
    /// Validation and retention still belong to the original member owner.
    /// Returns the retained address and the fresh probe's packet watermark.
    pub async fn repair_direct_until(
        &self,
        original: &Connection,
        exchange: ControlExchange,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<(TransportAddr, u64)> {
        let live = self
            .inner
            .fusion
            .selected(original.remote_id())
            .filter(|live| live.stable_id() == original.stable_id())
            .ok_or(io::ErrorKind::NotConnected)?;
        let paths = live
            .0
            .path_candidates
            .as_ref()
            .ok_or(io::ErrorKind::Unsupported)?;
        paths.repair(original, exchange, deadline, cancel).await
    }

    /// Synchronize two real candidates after they qualify at this test endpoint.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_coordinate_qualified_candidates(&self) {
        self.inner
            .fusion
            .qualification_gate
            .set(Arc::new(QualificationGate::default()))
            .expect("candidate coordination already enabled");
    }

    /// Synchronize the next outgoing enhanced attempt after reserving its real slot.
    /// The returned flag confirms that the worker reached the barrier.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_coordinate_udp_reservation(
        &self,
        barrier: Arc<tokio::sync::Barrier>,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        self.inner
            .fusion
            .udp_planner
            .test_coordinate_reservation(barrier)
    }

    /// Exercise explicit UDP rounds without initiating background rounds on this test endpoint.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_disable_background_udp(&self) {
        self.inner.fusion.udp_planner.test_disable_background();
    }

    /// Hold the existing transient path-identifier failure on one original.
    /// Count actual requests through the remote-state actor; no peer-global retry.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub async fn test_hold_path_identifiers(
        &self,
        connection: &MemberConnection,
        held: Arc<std::sync::atomic::AtomicBool>,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    ) -> io::Result<()> {
        self.inner
            .endpoint
            .inner
            .inner
            .test_hold_path_identifiers(
                connection.remote_id(),
                connection.stable_id(),
                held,
                attempts,
            )
            .await
    }

    /// Apply the ordinary test path mask to an admitted fused original.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub async fn test_limit_transport_paths(
        &self,
        connection: &MemberConnection,
        allowed: Vec<TransportAddr>,
    ) -> io::Result<()> {
        self.inner
            .endpoint
            .inner
            .test_limit_transport_paths(&connection.0.connection, allowed)
            .await
    }

    /// Hold a fixture path fault until its owner releases it. The composed
    /// production restrictions continue to apply after this fault is released.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub async fn test_hold_transport_paths(
        &self,
        connection: &MemberConnection,
        allowed: Vec<TransportAddr>,
        released: Arc<std::sync::atomic::AtomicBool>,
    ) -> io::Result<()> {
        self.inner
            .endpoint
            .inner
            .inner
            .test_hold_transport_paths(
                connection.remote_id(),
                connection.stable_id(),
                allowed,
                Some(released),
            )
            .await
    }

    /// Expose the test barriers for preferred qualification, release of READY,
    /// and the reverse candidate's first response, in that order.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_coordinate_stale_readiness(
        &self,
    ) -> (
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let stale = StaleReadiness::default();
        let signals = (
            stale.preferred_qualified.clone(),
            stale.release_ready.clone(),
            stale.reverse_response.clone(),
        );
        let gate = QualificationGate {
            stale: Some(stale),
            ..Default::default()
        };
        self.inner
            .fusion
            .qualification_gate
            .set(Arc::new(gate))
            .expect("candidate coordination already enabled");
        signals
    }

    /// Join the first dial or use the already selected connection.
    pub async fn connect(&self, target: EndpointAddr) -> io::Result<MemberConnection> {
        self.connect_until(
            target,
            Instant::now() + self.inner.setup,
            &CancellationToken::new(),
        )
        .await
    }

    /// Bound only this caller's wait. The shared dial has its own setup budget
    /// while another caller is still waiting for it.
    pub async fn connect_until(
        &self,
        target: EndpointAddr,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> io::Result<MemberConnection> {
        self.connect_inner(target, None, deadline, cancellation, None)
            .await
    }

    /// Establish one shared connection using the supplied current contact
    /// inputs. Only the caller that starts the shared attempt supplies routes
    /// and its absolute deadline. Later waiters keep their own wait limits.
    pub async fn connect_with_routes_until(
        &self,
        target: EndpointAddr,
        routes: MemberDialOptions,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> io::Result<MemberConnection> {
        self.connect_inner(target, Some(routes), deadline, cancellation, None)
            .await
    }

    /// Establish or obtain the shared connection, reporting the owner's decision.
    pub async fn connect_with_routes_observed_until(
        &self,
        target: EndpointAddr,
        routes: MemberDialOptions,
        deadline: Instant,
        cancellation: &CancellationToken,
        observe: &mut (dyn FnMut(MemberAcquisition) + Send),
    ) -> io::Result<MemberConnection> {
        self.connect_inner(target, Some(routes), deadline, cancellation, Some(observe))
            .await
    }

    async fn connect_inner(
        &self,
        mut target: EndpointAddr,
        routes: Option<MemberDialOptions>,
        deadline: Instant,
        cancellation: &CancellationToken,
        observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
    ) -> io::Result<MemberConnection> {
        let shared_deadline = if routes.is_some() {
            deadline.min(Instant::now() + self.inner.setup)
        } else {
            Instant::now() + self.inner.setup
        };
        tokio::select! { biased;
            _ = self.inner.fusion.shutdown.cancelled() => Err(io::ErrorKind::NotConnected.into()),
            _ = cancellation.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = async {
                // Configured rendezvous relays are also hints for the original
                // if a member relay wins the first qualified dial.
                let relays = routes.as_ref().map(|routes| routes.relay_fallbacks().to_vec());
                let connection = self.shared_connect(target.clone(), routes, shared_deadline, observe).await?;
                if let Some(relays) = relays {
                    target.addrs.extend(relays.into_iter().map(TransportAddr::Relay));
                }
                self.learn_path_candidates(target).await;
                Ok(connection)
            } => result,
        }
    }

    /// Supply freshly learned IP candidates for a live member. The existing
    /// connection verifies every candidate before using it for business.
    pub async fn learn_ip_candidates(&self, mut target: EndpointAddr) {
        target.addrs.retain(TransportAddr::is_ip);
        if !target.addrs.is_empty() && self.inner.fusion.selected(target.id).is_some() {
            let _ = self.inner.endpoint.inner.inner.resolve_remote(target).await;
        }
    }

    /// Supply current contact hints to the already selected member connection.
    /// New data carriers are validated on the original connection.
    pub async fn learn_path_candidates(&self, target: EndpointAddr) {
        if let Some(connection) = self.inner.fusion.selected(target.id)
            && let Some(candidates) = &connection.0.path_candidates
        {
            for address in &target.addrs {
                candidates.learn(address);
            }
        }
        self.learn_ip_candidates(target).await;
    }

    /// Reuse a selected connection or await an existing attempt without dialing.
    pub async fn reuse_until(
        &self,
        id: EndpointId,
        deadline: Instant,
    ) -> io::Result<Option<MemberConnection>> {
        self.reuse_inner(id, deadline, None).await
    }

    /// Reuse or wait for the owner's connection, reporting which case applied.
    pub async fn reuse_observed_until(
        &self,
        id: EndpointId,
        deadline: Instant,
        observe: &mut (dyn FnMut(MemberAcquisition) + Send),
    ) -> io::Result<Option<MemberConnection>> {
        self.reuse_inner(id, deadline, Some(observe)).await
    }

    /// Observe the current selection for diagnostics or path maintenance.
    /// A pending replacement does not hide the original here; new business
    /// should acquire a connection through [`Self::reuse_until`] or connect.
    pub fn selected_connection(&self, id: EndpointId) -> Option<MemberConnection> {
        self.inner.fusion.selected(id)
    }

    async fn reuse_inner(
        &self,
        id: EndpointId,
        deadline: Instant,
        observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
    ) -> io::Result<Option<MemberConnection>> {
        let peer = self
            .inner
            .fusion
            .peers
            .lock()
            .expect("member peers lock")
            .get(&id)
            .and_then(Weak::upgrade);
        let Some(peer) = peer else { return Ok(None) };
        let waiter = peer
            .state
            .lock()
            .expect("member peer lock")
            .dial
            .as_ref()
            .and_then(Dial::join);
        tokio::select! { biased;
            _ = self.inner.fusion.shutdown.cancelled() => Err(io::ErrorKind::NotConnected.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = await_selected(peer, waiter, observe) => result,
        }
    }

    async fn shared_connect(
        &self,
        target: EndpointAddr,
        routes: Option<MemberDialOptions>,
        deadline: Instant,
        observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
    ) -> io::Result<MemberConnection> {
        let owner = &self.inner;
        let peer = owner.fusion.peer(target.id);
        let acquisition = peer
            .reuse_or_dial(|state| {
                if let Some(waiter) = state.dial.as_ref().and_then(Dial::join) {
                    let acquisition = MemberAcquisition::Joined {
                        local_attempt_id: waiter.0.local_attempt_id,
                        incoming_attempt_id: state.incoming_attempt_id,
                    };
                    (waiter, acquisition)
                } else {
                    let mut dial = Dial::new(owner.fusion.shutdown.child_token(), routes.is_some());
                    dial.local_attempt_id =
                        routes.as_ref().and_then(|routes| routes.local_attempt_id);
                    let acquisition = MemberAcquisition::Started {
                        local_attempt_id: dial.local_attempt_id,
                    };
                    let dial = Arc::new(dial);
                    let waiter = dial.first_waiter();
                    state.dial = Some(dial.clone());
                    let endpoint = owner.endpoint.clone();
                    let alpn = owner.alpn.clone();
                    let peer = peer.clone();
                    let building = owner.fusion.building.clone();
                    tokio::spawn(async move {
                        let work = dial::Dial {
                            endpoint: &endpoint,
                            alpn: &alpn,
                            deadline,
                            cancel: &dial.cancel,
                        };
                        let result = tokio::select! { biased;
                            _ = dial.cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
                            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
                            result = async {
                                let _position = building.acquire(target.id).await;
                                work.run(target, routes).await
                            } => result,
                        };
                        let mut state = peer.state.lock().expect("member peer lock");
                        dial.state.lock().expect("member dial lock").result =
                            Some(result.map_err(Arc::new));
                        if state
                            .dial
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &dial))
                        {
                            state.dial = None;
                        }
                        peer.changed.send_modify(|_| {});
                    });
                    (waiter, acquisition)
                }
            })
            .await;
        let (waiter, acquisition) = match acquisition {
            Acquisition::Reused(connection) => {
                if let Some(observe) = observe {
                    observe(MemberAcquisition::Reused);
                }
                return Ok(connection);
            }
            Acquisition::Dial(dial) => dial,
        };
        if let Some(observe) = observe {
            observe(acquisition);
        }
        await_selected(peer, Some(waiter), None)
            .await?
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// Receive an admitted peer's selected connection. A standalone endpoint
    /// reports incoming selection and setup errors, applying backpressure when
    /// the queue is full. A shared endpoint reports the latest live selection
    /// per peer in either direction without dropping live sessions.
    pub async fn accept(&self) -> Option<Result<MemberConnection, ConnectingError>> {
        match &self.inner.incoming {
            IncomingQueue::Standalone(incoming) => {
                let mut incoming = incoming.lock().await;
                loop {
                    let next = tokio::select! { biased;
                        _ = self.inner.fusion.shutdown.cancelled() => return None,
                        next = incoming.recv() => next?,
                    };
                    let live = match next {
                        Ok(live) => live.upgrade(),
                        Err(error) => return Some(Err(error)),
                    };
                    if let Some(live) = live
                        && live.connection.close_reason().is_none()
                    {
                        return Some(Ok(MemberConnection(live)));
                    }
                }
            }
            IncomingQueue::Shared(selected) => selected
                .recv(&self.inner.fusion.shutdown)
                .await
                .map(|live| Ok(MemberConnection(live))),
        }
    }

    /// Close the node owner and all of its member connections.
    pub async fn close(&self) {
        self.inner.fusion.shutdown.cancel();
        self.inner.endpoint.close().await;
    }
}

async fn await_selected(
    peer: Arc<Peer>,
    waiter: Option<Waiter>,
    mut observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
) -> io::Result<Option<MemberConnection>> {
    let mut changed = peer.changed.subscribe();
    let mut observed = None;
    loop {
        let (result, acquisition, availability) = {
            let state = peer.state.lock().expect("member peer lock");
            let availability = state.availability();
            if let AvailableSession::Ready(connection) = availability {
                if let Some(waiter) = &waiter {
                    waiter.0.satisfy();
                }
                (
                    Some(Ok(Some(connection))),
                    Some(MemberAcquisition::Reused),
                    AvailableSession::Absent,
                )
            } else {
                let dial = waiter
                    .as_ref()
                    .map(|waiter| waiter.0.state.lock().expect("member dial lock"));
                let pending = state.incoming != 0 || availability.checking_original();
                let result = match dial.as_ref().and_then(|dial| dial.result.as_ref()) {
                    Some(Err(error))
                        if !pending || error.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        Some(Err(io::Error::new(error.kind(), error.clone())))
                    }
                    Some(Ok(())) if !pending => Some(Err(io::ErrorKind::NotConnected.into())),
                    None if !pending && waiter.is_none() => Some(Ok(None)),
                    _ => None,
                };
                let acquisition =
                    (pending || waiter.is_some()).then(|| MemberAcquisition::Joined {
                        local_attempt_id: waiter
                            .as_ref()
                            .and_then(|waiter| waiter.0.local_attempt_id),
                        incoming_attempt_id: state.incoming_attempt_id,
                    });
                (result, acquisition, availability)
            }
        };
        if let Some(observe) = observe.as_mut()
            && let Some(acquisition) = acquisition
            && Some(acquisition) != observed
            && (acquisition != MemberAcquisition::Reused || observed.is_none())
        {
            observe(acquisition);
            observed = Some(acquisition);
        }
        if let Some(result) = result {
            return result;
        }
        availability.changed(&mut changed).await;
    }
}

const INCOMING_NOTIFICATIONS: usize = 128;
const MAX_INCOMING_ADMISSIONS: usize = 64;

// A pending incoming notification cannot extend the connection's idle lifetime.
type IncomingResult = Result<Weak<Live>, ConnectingError>;

trait SelectedEntry: std::fmt::Debug {
    fn is_live(&self) -> bool;
}

impl SelectedEntry for Live {
    fn is_live(&self) -> bool {
        self.connection.close_reason().is_none()
    }
}

/// Non-blocking, per-peer deduplicated notification queue for shared fusion endpoints.
/// Keeps at most one latest weak session per peer so burst publication never drops
/// live sessions and never blocks `Fusion::publish`.
#[derive(Debug)]
struct SelectedQueue<T> {
    state: Mutex<SelectedQueueState<T>>,
    notify: tokio::sync::Notify,
}

#[derive(Debug)]
struct SelectedQueueState<T> {
    order: VecDeque<EndpointId>,
    latest: HashMap<EndpointId, Weak<T>>,
}

impl<T> Default for SelectedQueue<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(SelectedQueueState {
                order: VecDeque::new(),
                latest: HashMap::new(),
            }),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl<T: SelectedEntry> SelectedQueue<T> {
    fn push(&self, peer: EndpointId, live: Weak<T>) {
        {
            let mut state = self.state.lock().expect("selected queue lock");
            if state.latest.contains_key(&peer) {
                state.latest.insert(peer, live);
            } else {
                if state.latest.len() >= INCOMING_NOTIFICATIONS {
                    Self::prune_dead(&mut state);
                }
                state.order.push_back(peer);
                state.latest.insert(peer, live);
            }
        }
        self.notify.notify_waiters();
    }

    fn prune_dead(state: &mut SelectedQueueState<T>) {
        let mut kept = VecDeque::with_capacity(state.order.len());
        while let Some(peer) = state.order.pop_front() {
            let alive = state
                .latest
                .get(&peer)
                .and_then(Weak::upgrade)
                .is_some_and(|entry| entry.is_live());
            if alive {
                kept.push_back(peer);
            } else {
                state.latest.remove(&peer);
            }
        }
        state.order = kept;
    }

    fn pop_live(&self) -> Option<Arc<T>> {
        let mut state = self.state.lock().expect("selected queue lock");
        while let Some(peer) = state.order.pop_front() {
            if let Some(weak) = state.latest.remove(&peer)
                && let Some(entry) = weak.upgrade()
                && entry.is_live()
            {
                return Some(entry);
            }
        }
        None
    }

    async fn recv(&self, shutdown: &CancellationToken) -> Option<Arc<T>> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(entry) = self.pop_live() {
                return Some(entry);
            }
            tokio::select! { biased;
                _ = shutdown.cancelled() => return None,
                _ = notified => {}
            }
        }
    }
}

async fn accept_connections(
    endpoint: RestrictedEndpoint,
    fusion: Arc<Fusion>,
    accepted: mpsc::Sender<IncomingResult>,
) {
    let mut attempts = tokio::task::JoinSet::new();
    loop {
        tokio::select! { biased;
            _ = fusion.shutdown.cancelled() => break,
            _ = attempts.join_next(), if !attempts.is_empty() => {},
            incoming = endpoint.accept(), if attempts.len() < MAX_INCOMING_ADMISSIONS => {
                let Some(incoming) = incoming else { break };
                let fusion = fusion.clone();
                let accepted = accepted.clone();
                attempts.spawn(async move {
                    let notification = match incoming.await {
                        Ok(connection) => {
                            let peer = fusion.peer(connection.remote_id());
                            let state = peer.state.lock().expect("member peer lock");
                            state.incumbent()
                                .filter(|selected| selected.stable_id() == connection.stable_id())
                                .map(|selected| Ok(Arc::downgrade(&selected.0)))
                        }
                        Err(error) if was_superseded(&error) => None,
                        Err(error) => Some(Err(error)),
                    };
                    if let Some(notification) = notification {
                        let _ = accepted.send(notification).await;
                    }
                });
            }
        }
    }
    drop(attempts);
    endpoint.close().await;
}

#[derive(Debug, Default)]
pub(super) struct Fusion {
    pub(crate) building: Arc<building::Building>,
    peers: Mutex<HashMap<EndpointId, Weak<Peer>>>,
    shutdown: CancellationToken,
    retention: std::sync::OnceLock<MemberRetention>,
    standby: Arc<StandbyPool>,
    handoff_timeout: std::sync::OnceLock<Duration>,
    standby_recycle_grace: std::sync::OnceLock<Duration>,
    selected: Option<Arc<SelectedQueue<Live>>>,
    repair_contact: std::sync::OnceLock<RepairContact>,
    repair_exchange: std::sync::OnceLock<RepairExchange>,
    udp_planner: Arc<udp::Planner>,
    #[cfg(feature = "miopunch-test-hooks")]
    qualification_gate: std::sync::OnceLock<Arc<QualificationGate>>,
}

impl Fusion {
    fn selected(&self, id: EndpointId) -> Option<MemberConnection> {
        let peer = self
            .peers
            .lock()
            .expect("member peers lock")
            .get(&id)?
            .upgrade()?;
        let connection = peer.state.lock().expect("member peer lock").incumbent();
        connection
    }

    fn activity(&self, connection: &Connection) -> Arc<Activity> {
        let standby = match self.retention.get() {
            Some(MemberRetention::Standby(limit)) => {
                Some((self.standby.clone(), *limit, connection.clone()))
            }
            _ => None,
        };
        Arc::new(Activity::new(self.udp_planner.clone(), standby))
    }

    pub(super) fn plan_udp(
        &self,
        endpoint: &Endpoint,
        connection: &Connection,
    ) -> Option<Arc<udp::Planning>> {
        udp::Planning::new(
            endpoint,
            connection,
            self.udp_planner.clone(),
            *self.retention.get().expect("bound retention policy"),
        )
    }

    pub(super) async fn publish(
        &self,
        selection: Selection,
        connection: &Connection,
        control: &ControlConnection,
        policy: &dyn DynEndpointAdmission,
        permit: DataPathPermit,
        bootstrap: Option<Arc<std::sync::atomic::AtomicBool>>,
        admission_changed: impl FnOnce() -> io::Error,
    ) -> io::Result<()> {
        let activity = self.activity(connection);
        let endpoint = &control.endpoint;
        let udp = control.member_udp.clone();
        let direct_transport = policy
            .member_direct()
            .map(|paths| paths.transport_id())
            .filter(|id| permit.allowed_data_custom_ids.contains(id));
        let member_relay = policy
            .member_relay_transport()
            .filter(|id| permit.allowed_data_custom_ids.contains(id));
        let started_on_member_relay = matches!(&permit.remote, TransportAddr::Custom(address)
            if member_relay == Some(address.id()));
        let static_policy = endpoint
            .inner
            .static_config
            .admission
            .clone()
            .expect("member policy");
        let relay_policy = endpoint.inner.static_config.relay_resource_policy.clone();
        let repair = self.repair_path(endpoint, connection, &activity);
        let initial_direct = permit.remote.is_ip()
            || matches!(&permit.remote, TransportAddr::Custom(address) if direct_transport == Some(address.id()));
        let (direct_health, healthy_direct) = tokio::sync::watch::channel(initial_direct);
        let member_paths = crate::socket::remote_map::MemberPathPolicy::new(
            Some(activity.path_activity()),
            move |address| {
                static_policy.permits_member_data_path(address)
                    && match address {
                        TransportAddr::Relay(url) => {
                            relay_policy.allows(url, super::RelayResourceUse::DataRelay)
                        }
                        _ => true,
                    }
            },
        )
        .with_business_activity(activity.business_activity(), activity.concurrent_business())
        .with_required_path_acks([direct_transport, member_relay], started_on_member_relay)
        .with_standby_recycle_grace(
            *self
                .standby_recycle_grace
                .get()
                .unwrap_or(&DEFAULT_STANDBY_RECYCLE_GRACE),
        )
        .with_enhanced_udp(udp.as_ref().and_then(|udp| udp.path_work()))
        .with_repair_health(repair.as_ref().map(|repair| repair.health.clone()))
        .with_direct_health(direct_health)
        .with_building(Some(self.building.clone()))
        .with_physical_endpoint(Arc::downgrade(&endpoint.inner));
        endpoint
            .inner
            .authorize_candidates(
                connection.remote_id(),
                connection.stable_id(),
                permit.allowed_data_custom_ids.clone(),
                Some(member_paths),
            )
            .await?;
        permit.check(control).await?;
        if !policy.is_current(control) || !policy.permits_member_data_path(&permit.remote) {
            return Err(admission_changed());
        }
        connection.enable_member_control_reserve();
        policy.business_released(connection);
        if let Some(bootstrap) = bootstrap {
            bootstrap.store(true, std::sync::atomic::Ordering::Release);
        }
        let path_candidates = watch_path_candidates(
            endpoint.clone(),
            connection.clone(),
            activity.clone(),
            direct_transport,
            member_relay,
            true,
            healthy_direct,
            repair.as_ref().map(|repair| repair.health.subscribe()),
        );
        let repair_exchange = self.repair_exchange.get().cloned();
        let incoming = (repair_exchange.is_some()
            || udp.is_some()
            || path_candidates
                .as_ref()
                .is_some_and(|paths| paths.supports_traversal()))
        .then(|| {
            watch_streams(
                connection.clone(),
                activity.clone(),
                udp.clone(),
                path_candidates.clone(),
                repair_exchange.clone(),
                *self.handoff_timeout.get().expect("member timeout"),
            )
        });
        let (live, previous) = selection.publish(
            connection.clone(),
            permit.remote,
            activity,
            path_candidates,
            repair,
            udp,
            incoming,
            repair_exchange,
        );
        if let Some(previous) = previous {
            policy.fusion_event(control, MemberFusionEvent::OriginalReplaced { previous });
        }
        if let Some(selected) = &self.selected {
            selected.push(connection.remote_id(), live);
        }
        Ok(())
    }

    fn repair_path(
        &self,
        endpoint: &Endpoint,
        connection: &Connection,
        activity: &Activity,
    ) -> Option<RepairPath> {
        let contact = self.repair_contact.get()?.clone();
        let (health, failed) = watch::channel(false);
        let (addresses, learned) = watch::channel(Vec::new());
        tokio::spawn(repair_path(
            endpoint.clone(),
            connection.clone(),
            activity.business_activity(),
            failed,
            learned,
            self.shutdown.clone(),
            contact,
            self.repair_exchange.get().cloned(),
            *self.handoff_timeout.get().expect("member timeout"),
        ));
        Some(RepairPath { health, addresses })
    }
    fn peer(&self, id: EndpointId) -> Arc<Peer> {
        let mut peers = self.peers.lock().expect("member peers lock");
        if let Some(peer) = peers.get(&id).and_then(Weak::upgrade) {
            return peer;
        }
        peers.retain(|_, peer| peer.strong_count() != 0);
        let peer = Arc::new(Peer::default());
        peers.insert(id, Arc::downgrade(&peer));
        peer
    }

    pub(super) fn candidate(&self, connection: &Connection) -> Candidate {
        let peer = self.peer(connection.remote_id());
        let incoming = connection.side().is_server();
        let incoming_attempt_id = {
            let mut state = peer.state.lock().expect("member peer lock");
            state.candidates += 1;
            incoming.then(|| {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static NEXT: AtomicUsize = AtomicUsize::new(1);
                state.incoming += 1;
                *state
                    .incoming_attempt_id
                    .get_or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
            })
        };
        peer.changed.send_modify(|_| {});
        Candidate {
            peer,
            incoming,
            incoming_attempt_id,
            qualified: None,
            checked_original: None,
            shutdown: self.shutdown.clone(),
            retention: *self.retention.get().expect("bound retention policy"),
            handoff_timeout: *self.handoff_timeout.get().expect("bound setup timeout"),
            #[cfg(feature = "miopunch-test-hooks")]
            qualification_gate: self.qualification_gate.get().cloned(),
        }
    }
}

pub(super) struct RepairPath {
    pub(super) health: watch::Sender<bool>,
    addresses: watch::Sender<Vec<iroh_base::CustomAddr>>,
}

/// Permitted restricted contacts for one attempt on an existing member connection.
#[derive(Debug)]
pub struct MemberRepairContacts {
    endpoint: Endpoint,
    peer: EndpointId,
    failed: watch::Receiver<bool>,
    routes: Vec<iroh_base::CustomAddr>,
    deadline: Instant,
}

impl MemberRepairContacts {
    /// Run sequential contact exchanges, giving a silent route only its share
    /// of the original deadline to reach the peer. Authenticated path
    /// validation can use the remainder. Permission denial ends the attempt.
    pub async fn run<T, F>(
        self,
        mut exchange: impl FnMut(EndpointAddr, Instant) -> F,
    ) -> io::Result<T>
    where
        F: Future<Output = io::Result<T>>,
    {
        let Self {
            endpoint,
            peer,
            failed,
            mut routes,
            deadline,
        } = self;
        let mut failure = None;
        while *failed.borrow() && Instant::now() < deadline {
            routes.retain(|route| endpoint.inner.permits_custom_bootstrap(route));
            if routes.is_empty() {
                break;
            }
            let share = if routes.len() > 1 {
                dial::split_deadline(deadline, routes.len() as u32)
                    .min(Instant::now() + REPAIR_LIMIT)
            } else {
                deadline
            };
            let route = routes.remove(0);
            let target = EndpointAddr::new(peer).with_addrs([TransportAddr::Custom(route.clone())]);
            let result = tokio::select! { biased;
                result = exchange(target, share) => result,
                _ = endpoint.inner.custom_bootstrap_unavailable(&route) => {
                    Err(io::Error::new(io::ErrorKind::NotConnected, "repair contact sender unavailable"))
                }
            };
            match result {
                Err(error) if !dial::stops_dial(&error) => {
                    failure = Some(dial::prefer_error(failure, error));
                }
                result => return result,
            }
        }
        Err(failure.unwrap_or_else(|| io::ErrorKind::NotConnected.into()))
    }
}

async fn wait_for_stalled_repair_control(original: &Connection) {
    let started = Instant::now();
    let timeout = original
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .map(|path| 2 * path.stats().probe_timeout);
    let Some(timeout) = timeout else { return };
    time::sleep_until(started + timeout).await;
    let progressed = original.paths().iter().any(|path| {
        path.is_selected()
            && path
                .stats()
                .acknowledgment
                .is_some_and(|ack| ack.sent_at >= started.into_std())
    });
    if progressed {
        std::future::pending::<()>().await;
    }
}

async fn repair_path(
    endpoint: Endpoint,
    original: Connection,
    mut active: watch::Receiver<bool>,
    mut failed: watch::Receiver<bool>,
    mut learned: watch::Receiver<Vec<iroh_base::CustomAddr>>,
    shutdown: CancellationToken,
    contact: RepairContact,
    in_band: Option<RepairExchange>,
    budget: Duration,
) {
    let repair = async {
        loop {
            learned.mark_unchanged();
            if *failed.borrow_and_update() && *active.borrow_and_update() {
                {
                    let end = Instant::now() + budget;
                    let in_band_repaired = if let Some(exchange) = &in_band {
                        let cancel = shutdown.child_token();
                        let _guard = cancel.clone().drop_guard();
                        let mut current_contacts = learned.clone();
                        let contact_available = async {
                            if current_contacts
                                .wait_for(|routes| {
                                    routes
                                        .iter()
                                        .any(|route| endpoint.inner.permits_custom_bootstrap(route))
                                })
                                .await
                                .is_err()
                            {
                                std::future::pending::<()>().await;
                            }
                        };
                        let stalled_with_contact = async {
                            tokio::join!(
                                contact_available,
                                wait_for_stalled_repair_control(&original)
                            );
                        };
                        let result = tokio::select! { biased;
                            _ = active.wait_for(|active| !*active) => Err(io::ErrorKind::Interrupted.into()),
                            result = repair_original(&original, exchange, end.min(Instant::now() + REPAIR_LIMIT), cancel) => result,
                            // A failed carrier gets a chance to show fresh ACK progress
                            // before it can use the full original-control budget.
                            _ = stalled_with_contact => Err(io::ErrorKind::TimedOut.into()),
                        };
                        result.is_ok()
                    } else {
                        false
                    };
                    if !in_band_repaired {
                        // Contacts can arrive while original control is tried.
                        // Consume the current set within the same original clock.
                        let routes = learned.borrow_and_update().clone();
                        let contacts = MemberRepairContacts {
                            endpoint: endpoint.clone(),
                            peer: original.remote_id(),
                            failed: failed.clone(),
                            routes,
                            deadline: end,
                        };
                        let cancel = shutdown.child_token();
                        let _guard = cancel.clone().drop_guard();
                        tokio::select! { biased;
                            _ = active.wait_for(|active| !*active) => {},
                            _ = (contact.exchange)(original.clone(), contacts, end, cancel) => {},
                        }
                    }
                }
            }
            tokio::select! {
                Ok(()) = failed.changed() => {},
                Ok(()) = active.changed() => {},
                Ok(()) = learned.changed() => {},
                else => break,
            }
        }
    };
    tokio::select! { biased;
        _ = shutdown.cancelled() => {},
        _ = original.closed() => {},
        _ = repair => {},
    }
}

impl Selection {
    fn publish(
        self,
        connection: Connection,
        data_path: TransportAddr,
        activity: Arc<Activity>,
        path_candidates: Option<Arc<PathCandidates>>,
        repair: Option<RepairPath>,
        udp: Option<Arc<udp::Planning>>,
        incoming: Option<mpsc::Receiver<IncomingMemberStream>>,
        repair_exchange: Option<RepairExchange>,
    ) -> (Weak<Live>, Option<usize>) {
        let live = MemberConnection(Arc::new(Live {
            connection,
            data_path,
            activity,
            path_candidates,
            repair: repair.map(|repair| repair.addresses),
            repair_exchange,
            udp,
            incoming: incoming.map(tokio::sync::Mutex::new),
            superseded: Default::default(),
        }));
        let replaced = self.install(&live);
        let selected = Arc::downgrade(&live.0);
        let peer = self.peer.clone();
        let retention = self.retention;
        let handoff_timeout = self.handoff_timeout;
        live.0.activity.offer_standby();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = live.0.connection.closed() => {},
                _ = shutdown.cancelled() => live.0.connection.close(0u32.into(), b"member owner ended"),
                _ = live.0.activity.retain(&live.0.connection, retention, handoff_timeout) => {},
                _ = async {
                    if let Some(udp) = &live.0.udp {
                        udp.maintain(&live.0.activity).await;
                    } else {
                        std::future::pending().await
                    }
                } => {},
            }
            live.0.activity.end();
            let mut state = peer.state.lock().expect("member peer lock");
            if state
                .live
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.0, &live.0))
            {
                state.live = None;
            }
        });
        (selected, replaced)
    }
}

/// An admitted connection reference. Only live business streams hold activity.
#[derive(Debug, Clone)]
pub struct MemberConnection(Arc<Live>);

impl MemberConnection {
    /// Authenticated metadata for a platform adapter. Business operations use leased streams.
    pub fn connection(&self) -> &Connection {
        &self.0.connection
    }
    /// Inspect the actual TCP reservation while the peer withholds its readiness reply.
    #[doc(hidden)]
    #[cfg(feature = "miopunch-test-hooks")]
    pub fn test_tcp_reservation_held(&self, ipv6: bool) -> bool {
        self.0
            .path_candidates
            .as_ref()
            .is_some_and(|paths| paths.tcp_held(self.remote_id(), ipv6))
    }

    /// Hold the peer's next TCP readiness reply after the dialer has sent its request.
    #[doc(hidden)]
    #[cfg(feature = "miopunch-test-hooks")]
    pub fn test_delay_tcp_ready(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, reached) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        *self
            .0
            .path_candidates
            .as_ref()
            .expect("TCP candidates")
            .delay_ready
            .lock()
            .expect("TCP ready fixture") = Some((entered, wait));
        (reached, release)
    }

    /// Coordinate one enhanced UDP plan on this admitted original connection.
    pub async fn coordinate_udp_plan(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<MemberUdpPlan> {
        let planning = self.0.udp.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        planning
            .initiate(deadline, cancel, StreamKind::UdpPlan)
            .await
    }

    /// Observe the most recent still-current coordinated UDP plan on this original.
    pub fn udp_plan(&self) -> Option<MemberUdpPlan> {
        self.0.udp.as_ref()?.current()
    }

    /// Read an actual family's accepted observation during namespace acceptance.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_udp_plan_for_family(
        &self,
        family: iroh_relay::ObservationFamily,
    ) -> Option<MemberUdpPlan> {
        self.0.udp.as_ref()?.current_family(family)
    }

    /// Repair current candidates on this same admitted session and caller clock.
    pub async fn repair_path_until(
        &self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> io::Result<(TransportAddr, u64)> {
        let exchange = self
            .0
            .repair_exchange
            .as_ref()
            .ok_or(io::ErrorKind::Unsupported)?;
        repair_original(&self.0.connection, exchange, deadline, cancel).await
    }
    /// Exercise a delayed peer at the actual original-session repair boundary.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub async fn test_open_repair_exchange(&self) -> io::Result<ControlExchange> {
        open_repair_exchange(&self.0.connection).await
    }

    /// Coordinate and execute one enhanced UDP round on this admitted original.
    /// Final settlement requires both applications to confirm business on the selected winner.
    pub async fn coordinate_udp_traversal(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<MemberUdpPlan> {
        let planning = self.0.udp.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        planning
            .initiate(deadline, cancel, StreamKind::UdpTraversal)
            .await
    }

    /// Execute an enhanced round on the requested address family's actual binding.
    pub async fn coordinate_udp_traversal_for_family(
        &self,
        family: iroh_relay::ObservationFamily,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<MemberUdpPlan> {
        self.0
            .udp
            .as_ref()
            .ok_or(io::ErrorKind::Unsupported)?
            .initiate_family(family, deadline, cancel, StreamKind::UdpTraversal)
            .await
    }
    /// Read that family's independent packet, path and settlement evidence.
    pub fn udp_traversal_for_family(
        &self,
        family: iroh_relay::ObservationFamily,
    ) -> Option<MemberUdpTraversalReport> {
        self.0.udp.as_ref()?.traversal_family(family)
    }

    /// Independently read this side's actual packet, path and settlement evidence.
    pub fn udp_traversal(&self) -> Option<MemberUdpTraversalReport> {
        self.0.udp.as_ref()?.traversal()
    }

    /// Run a cooperating application's authorized operation on its original business stream.
    /// Both ends must arm the same stream before their operation starts. Only new bytes
    /// received on the exact winning path can confirm the round on either end. If the
    /// round ends early, the operation still runs normally and returns its own result.
    pub async fn confirm_udp_business<T>(
        &self,
        round: [u8; 16],
        stream: &mut MemberStream,
        operation: impl AsyncFnOnce(&mut MemberStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let observation = match &self.0.udp {
            Some(planning) if stream.is_business() => {
                planning.arm_business(round, &stream.recv).await
            }
            _ => None,
        };
        let Some((observation, mut confirmation)) = observation else {
            return operation(stream).await;
        };
        let work = operation(stream);
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => {
                if result.is_ok() && observation.confirm() {
                    let _ = confirmation.send(());
                }
                result
            }
            _ = confirmation.closed() => {
                drop(observation);
                work.await
            }
        }
    }

    /// Supply the application's currently permitted restricted contact routes
    /// in preference order for this live original.
    pub fn learn_repair_contacts(&self, routes: Vec<iroh_base::CustomAddr>) {
        if let Some(repair) = &self.0.repair {
            repair.send_if_modified(|current| {
                if *current == routes {
                    return false;
                }
                *current = routes;
                true
            });
        }
    }

    /// Authenticated member at the other end.
    pub fn remote_id(&self) -> EndpointId {
        self.0.connection.remote_id()
    }

    /// This process's stable identifier for the original connection.
    pub fn stable_id(&self) -> usize {
        self.0.connection.stable_id()
    }

    /// TLS side of the selected original connection.
    pub fn side(&self) -> Side {
        self.0.connection.side()
    }

    /// Paths currently in use by the original connection.
    pub fn paths(&self) -> PathList<'_> {
        self.0.connection.paths()
    }

    /// Whether the current path owner has a qualified direct route.
    pub fn has_qualified_direct(&self) -> bool {
        let candidates = self.0.path_candidates.as_ref();
        candidates.is_some_and(|candidates| candidates.has_qualified_direct())
            || self.paths().iter().any(|path| {
                let address = path.remote_addr();
                path.is_selected()
                    && path.stats().acknowledgment.is_some()
                    && (address.is_ip() || candidates.is_some_and(|paths| paths.is_direct(address)))
            })
    }

    /// Pass an on-demand member relay hint to this original path owner.
    pub fn learn_member_relay_candidate(&self, address: iroh_base::CustomAddr) {
        if let Some(paths) = &self.0.path_candidates {
            paths.learn(&TransportAddr::Custom(address));
        }
    }

    /// Read the peer's advertisements received by this original QUIC client.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_remote_qnt_candidates(&self) -> io::Result<Vec<std::net::SocketAddr>> {
        self.0.connection.remote_qnt_candidates()
    }

    /// Count refused relay candidates after they release their validation slot.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_relay_candidate_failures(&self) -> usize {
        self.0.path_candidates.as_ref().map_or(0, |paths| {
            paths
                .relay_failures
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }

    /// Return the logical business and carrier counts during a real handoff fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_business_holders(&self) -> (usize, usize) {
        self.0.activity.test_business_holders()
    }

    /// Inspect the controller of an actual path on this original in a transport fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_congestion_state(&self, id: PathId) -> Option<Box<dyn super::Controller>> {
        self.0.connection.congestion_state(id)
    }

    /// Observe lifecycle events, including the final statistics of retired paths.
    pub fn path_events(&self) -> super::PathEventStream {
        self.0.connection.path_events()
    }

    /// Observe selection and retirement on this original connection in the transport lab.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_path_events(&self) -> super::PathEventStream {
        self.path_events()
    }

    /// Suppress incoming ACKs for exactly one candidate in a real QUIC fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_path_acks(
        &self,
        id: PathId,
        suppressed: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.0.connection.test_suppress_path_acks(id, suppressed);
    }

    /// Hold ACKs for this carrier from its first packet, including on replacement path IDs.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_custom_acks(
        &self,
        endpoint: &super::RestrictedEndpoint,
        remote: &iroh_base::CustomAddr,
        suppressed: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.0.connection.test_suppress_remote_acks(
            endpoint.inner.inner.test_mapped_custom_addr(remote),
            suppressed,
        );
    }

    /// Observe real application bytes on an exact path in an owned fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_observe_stream_receive(
        &self,
        id: PathId,
        stream: &MemberStream,
    ) -> Option<noq::StreamReceivePath> {
        self.paths().get(id)?.observe_stream_receive(&stream.recv)
    }

    /// Read the original transport's off-path IPv4 QNT send gate in an owned fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_ipv4_nat_traversal_probes_paused(&self) -> bool {
        self.0.connection.ipv4_nat_traversal_probes_paused()
    }

    /// Read the original transport's per-family QNT send gate in an owned fixture.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_nat_traversal_probes_paused(&self, family: iroh_relay::ObservationFamily) -> bool {
        self.0
            .connection
            .nat_traversal_probes_paused(family == iroh_relay::ObservationFamily::Ipv6)
    }

    /// Transport frames and bytes on this original QUIC connection.
    pub fn stats(&self) -> noq::ConnectionStats {
        self.0.connection.stats()
    }

    /// Remote address of the original data path verified at business handoff.
    pub fn initial_data_path(&self) -> &TransportAddr {
        &self.0.data_path
    }

    /// Export material bound to the selected original TLS connection.
    pub fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.0
            .connection
            .export_keying_material(output, label, context)
    }

    /// The terminal reason, if this connection has closed.
    pub fn close_reason(&self) -> Option<ConnectionError> {
        self.0.connection.close_reason()
    }

    /// Close this exact original in transportation and ownership fixtures.
    #[cfg(feature = "miopunch-test-hooks")]
    #[doc(hidden)]
    pub fn test_close(&self, error_code: u32, reason: &[u8]) {
        self.0.connection.close(error_code.into(), reason);
    }

    /// Wait for the original connection to close.
    pub async fn closed(&self) -> ConnectionError {
        self.0.connection.closed().await
    }

    /// Open an independent bidirectional business stream with a local activity lease.
    pub async fn open_bi(&self) -> io::Result<MemberStream> {
        self.open_bi_with_priority(0).await
    }

    /// Open a business stream with a local send priority. Higher values send
    /// first when ready on the same path. The priority applies before the
    /// activity prefix is queued and is never sent to the peer.
    pub async fn open_bi_with_priority(&self, priority: i32) -> io::Result<MemberStream> {
        self.open(StreamKind::Business, priority, false).await
    }

    /// Open a business carrier whose logical ownership is declared after the service header is known.
    #[doc(hidden)]
    pub async fn open_paired_data(&self, priority: i32) -> io::Result<MemberStream> {
        self.open(StreamKind::Business, priority, true).await
    }

    /// Open an auxiliary control stream without occupying a business path slot.
    pub async fn open_business_control(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::BusinessControl, 2, false).await
    }

    /// Open a periodic maintenance stream on this already selected connection.
    /// Neither side counts it as business activity or extends its idle lifetime.
    pub async fn open_maintenance_bi(&self) -> io::Result<MemberStream> {
        let stream = self.open(StreamKind::Maintenance, 0, false).await?;
        if self.0.activity.idle_since().is_some()
            && let Some(udp) = &self.0.udp
        {
            udp.request_maintenance();
        }
        Ok(stream)
    }

    /// Open a relay stream on this connection without claiming a business or
    /// maintenance activity lease.
    pub async fn open_relay_bi(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::Relay, 0, false).await
    }

    async fn open(
        &self,
        kind: StreamKind,
        priority: i32,
        defer_business: bool,
    ) -> io::Result<MemberStream> {
        let (send, recv) = kind.open_bi(&self.0.connection).await?;
        let opening = OpeningFence::new(&send);
        let mut stream =
            MemberStream::new(opening, send, recv, kind, &self.0.activity, defer_business)?;
        kind.write_prefix(stream.streams().0, priority).await?;
        stream.finish_opening();
        Ok(stream)
    }

    /// Accept the next independent stream; its wire prefix identifies activity.
    pub async fn accept_bi(&self) -> io::Result<MemberStream> {
        self.incoming_bi().await?.accept().await
    }

    /// Receive a stream independently from reading its activity header.
    pub async fn incoming_bi(&self) -> io::Result<IncomingMemberStream> {
        if let Some(incoming) = &self.0.incoming {
            return incoming
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| io::ErrorKind::NotConnected.into());
        }
        let (send, recv) = self
            .0
            .connection
            .accept_bi()
            .await
            .map_err(io::Error::other)?;
        Ok(IncomingMemberStream {
            opening: OpeningFence::new(&send),
            send,
            recv,
            activity: IncomingActivity::Unread(self.0.activity.clone()),
        })
    }
}

/// One incoming stream waiting to declare its activity scope.
#[derive(Debug)]
pub struct IncomingMemberStream {
    opening: OpeningFence,
    send: SendStream,
    recv: RecvStream,
    activity: IncomingActivity,
}

#[derive(Debug)]
enum IncomingActivity {
    Unread(Arc<Activity>),
    Ready(io::Result<StreamKind>, Arc<Activity>),
}

impl IncomingMemberStream {
    /// Read and apply this stream's activity scope.
    pub async fn accept(self) -> io::Result<MemberStream> {
        self.accept_with_activity(false).await
    }

    /// Accept before the application classifies the logical business.
    #[doc(hidden)]
    pub async fn accept_unclassified(self) -> io::Result<MemberStream> {
        self.accept_with_activity(true).await
    }

    async fn accept_with_activity(mut self, defer_business: bool) -> io::Result<MemberStream> {
        let (kind, activity) = match self.activity {
            IncomingActivity::Ready(kind, activity) => (kind?, activity),
            IncomingActivity::Unread(activity) => {
                let kind = StreamKind::dispatched_kind(read_stream_kind(&mut self.recv).await?)?;
                (kind, activity)
            }
        };
        let mut stream = MemberStream::new(
            self.opening,
            self.send,
            self.recv,
            kind,
            &activity,
            defer_business,
        )?;
        if !defer_business || !matches!(kind, StreamKind::Business | StreamKind::BusinessControl) {
            stream.finish_opening();
        }
        Ok(stream)
    }
}

fn watch_streams(
    connection: Connection,
    activity: Arc<Activity>,
    udp: Option<Arc<udp::Planning>>,
    paths: Option<Arc<PathCandidates>>,
    repair: Option<RepairExchange>,
    repair_budget: Duration,
) -> mpsc::Receiver<IncomingMemberStream> {
    const MAX_PENDING: usize = 100;
    const STREAM_KIND_TIMEOUT: Duration = Duration::from_secs(60);
    const STREAM_DELIVERY_TIMEOUT: Duration = Duration::from_millis(250);
    let (outgoing, incoming) = mpsc::channel(MAX_PENDING);
    tokio::spawn(async move {
        let mut pending = FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = connection.closed() => break,
                _ = pending.next(), if !pending.is_empty() => {},
                streams = connection.accept_bi(), if pending.len() < MAX_PENDING => {
                    let Ok((send, recv)) = streams else { break; };
                    let outgoing = outgoing.clone();
                    let activity = activity.clone();
                    let udp = udp.clone();
                    let paths = paths.clone();
                    let original = Some(connection.clone());
                    let repair = repair.clone();
                    let incoming = IncomingMemberStream {
                        opening: OpeningFence::new(&send),
                        send, recv, activity: IncomingActivity::Unread(activity.clone()),
                    };
                    pending.push(async move {
                        let mut incoming = incoming;
                        let Ok(Ok(kind)) = time::timeout(
                            STREAM_KIND_TIMEOUT,
                            read_stream_kind(&mut incoming.recv),
                        )
                        .await
                        else {
                            let _ = incoming.recv.stop(0u32.into());
                            return;
                        };
                        if let Ok(known) = StreamKind::dispatched_kind(kind) {
                            // A full application queue must not hold classifiers
                            // indefinitely while repair streams wait to be accepted.
                            if let Ok(Ok(permit)) =
                                time::timeout(STREAM_DELIVERY_TIMEOUT, outgoing.reserve()).await
                            {
                                if !matches!(known, StreamKind::Business | StreamKind::BusinessControl) {
                                    incoming.opening.disarm();
                                }
                                incoming.activity = IncomingActivity::Ready(Ok(known), activity);
                                permit.send(incoming);
                            }
                            return;
                        }
                        if kind == StreamKind::PathRepair as u8 {
                            incoming.opening.disarm();
                            if let Some((repair, original)) = repair.zip(original) {
                                let end = Instant::now() + repair_budget;
                                let work = (repair.run)(original.clone(), ControlExchange::from_streams(incoming.send, incoming.recv), false, end, CancellationToken::new());
                                tokio::select! {
                                    _ = original.closed() => {},
                                    _ = time::timeout_at(end, work) => {},
                                }
                            }
                        } else if kind == StreamKind::DirectTraversal as u8 || kind == StreamKind::DirectTraversalIpv6 as u8 {
                            incoming.opening.disarm();
                            if let Some((paths, original)) = paths.zip(original) {
                                paths.respond(&original, ControlExchange::from_streams(incoming.send, incoming.recv), kind == StreamKind::DirectTraversalIpv6 as u8).await;
                            }
                        } else if let Some(kind) = StreamKind::udp_kind(kind) {
                            incoming.opening.disarm();
                            if let Some(udp) = udp {
                                udp.respond(ControlExchange::from_streams(incoming.send, incoming.recv), &activity, kind).await;
                            }
                        } else {
                            incoming.activity = IncomingActivity::Ready(Err(io::ErrorKind::InvalidData.into()), activity);
                            let _ = outgoing.try_send(incoming);
                        }
                    });
                }
            }
        }
    });
    incoming
}

#[derive(Debug)]
struct Live {
    connection: Connection,
    data_path: TransportAddr,
    activity: Arc<Activity>,
    path_candidates: Option<Arc<PathCandidates>>,
    repair: Option<watch::Sender<Vec<iroh_base::CustomAddr>>>,
    repair_exchange: Option<RepairExchange>,
    udp: Option<Arc<udp::Planning>>,
    incoming: Option<tokio::sync::Mutex<mpsc::Receiver<IncomingMemberStream>>>,
    superseded: std::sync::atomic::AtomicBool,
}

#[cfg(all(test, not(wasm_browser)))]
mod selected_queue_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct StubLive {
        id: usize,
        alive: AtomicBool,
    }

    impl SelectedEntry for StubLive {
        fn is_live(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }
    }

    fn peer_id(seed: u16) -> EndpointId {
        let mut bytes = [0u8; 32];
        bytes[..2].copy_from_slice(&seed.to_be_bytes());
        iroh_base::SecretKey::from_bytes(&bytes).public()
    }

    #[tokio::test]
    async fn shared_selected_queue_preserves_all_live_peers_past_128_and_deduplicates_updates() {
        let queue = Arc::new(SelectedQueue::<StubLive>::default());
        let shutdown = CancellationToken::new();

        // Publish more live distinct peers than the old fixed 128-slot channel.
        let total = INCOMING_NOTIFICATIONS + 72;
        let mut keepers = Vec::with_capacity(total);
        for i in 0..total {
            let entry = Arc::new(StubLive {
                id: i,
                alive: AtomicBool::new(true),
            });
            queue.push(peer_id(i as u16), Arc::downgrade(&entry));
            keepers.push(entry);
        }
        let mut received = Vec::with_capacity(total);
        for _ in 0..total {
            let item = queue.recv(&shutdown).await.expect("live item must not drop");
            received.push(item.id);
        }
        assert_eq!(received, (0..total).collect::<Vec<_>>());

        // Repeated publications for the same peer collapse to its latest live session.
        let same_peer = peer_id(999);
        let first = Arc::new(StubLive {
            id: 1,
            alive: AtomicBool::new(true),
        });
        let second = Arc::new(StubLive {
            id: 2,
            alive: AtomicBool::new(true),
        });
        queue.push(same_peer, Arc::downgrade(&first));
        queue.push(same_peer, Arc::downgrade(&second));
        let latest = queue.recv(&shutdown).await.expect("latest peer session");
        assert_eq!(latest.id, 2);
        assert!(queue.pop_live().is_none());

        // Closed/dropped entries are pruned once the threshold is crossed without losing live ones.
        let dead_count = INCOMING_NOTIFICATIONS + 16;
        for i in 0..dead_count {
            let dead = Arc::new(StubLive {
                id: 10_000 + i,
                alive: AtomicBool::new(false),
            });
            queue.push(peer_id((2000 + i) as u16), Arc::downgrade(&dead));
        }
        let survivor = Arc::new(StubLive {
            id: 77_777,
            alive: AtomicBool::new(true),
        });
        queue.push(peer_id(5000), Arc::downgrade(&survivor));
        assert!(queue.state.lock().unwrap().latest.len() < INCOMING_NOTIFICATIONS);
        let got = queue.recv(&shutdown).await.expect("survivor session");
        assert_eq!(got.id, 77_777);
        assert!(queue.state.lock().unwrap().latest.is_empty());

        // Shutdown wakes a waiting consumer cleanly.
        let waiter_queue = queue.clone();
        let waiter_shutdown = shutdown.clone();
        let waiter = tokio::spawn(async move { waiter_queue.recv(&waiter_shutdown).await });
        tokio::task::yield_now().await;
        shutdown.cancel();
        assert!(waiter.await.unwrap().is_none());
    }
}

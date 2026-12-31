//! One node-level member selector and durable sync coordinator. Endpoints own
//! identity-scoped contact attempts; iroh owns the paths of each living session.
#[cfg(any(feature = "rtc-probe", test))]
mod active_handler;
#[cfg(test)]
mod contact_deadline_tests;
#[cfg(feature = "rtc-probe")]
mod rtc;

pub use crate::maintenance_policy::MaintenancePolicy;
use crate::{
    admission_gate::{AdmissionGate, ProtocolScope},
    connection_coordinator::ConnectionDelivery,
    control_protocol::{AuthenticatedControl, ControlOwner, OwnedControl},
    native_network::{MemberProtocols, NativeNetwork, NodeError, NodeStatus},
    network_recovery::{RECOVERY_REPLICA_ALPN, commit_ip},
    offline_replica::{REPLICA_ALPN, ReplicaError, ReplicaOutcome, ReplicaProvider},
    resources::{ContactAttempt, ContactClass, ResourceContactError, ResourceEndpoint},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, MemberConnection},
    protocol::{
        ControlProtocolHandler, ProtocolHandler, RestrictedRouter as Router,
        RestrictedRouterBuilder as RouterBuilder,
    },
};
use p2panda_core::VerifyingKey;
use p2panda_discovery::{
    DiscoveryResult, DiscoveryStrategy,
    random_walk::{RandomWalker, RandomWalkerConfig},
};
use p2panda_net::addrs::NodeInfo;
use p2panda_store::{SqliteStore, SqliteStoreBuilder, Transaction, address_book::AddressBookStore};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, Semaphore, mpsc, watch},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaintenanceState {
    Starting,
    Connected,
    TemporarilyUnreachable,
    WaitingForDependencies,
    BusinessPriority,
    Stopped,
}
#[derive(Clone, Debug)]
pub struct NeighborStatus {
    pub id: EndpointId,
    pub stable_id: usize,
    /// Actual QUIC PING frames, including the path selector's bounded probes.
    pub pings_sent: u64,
}
/// Secret-free diagnostics: sources are local observations, never global freshness.
#[derive(Clone, Debug)]
pub struct MaintenanceStatus {
    pub state: MaintenanceState,
    pub node: NodeStatus,
    pub neighbors: Vec<NeighborStatus>,
    pub last_sync: Option<ReplicaOutcome>,
    pub contact_attempts: u64,
    pub max_in_flight: usize,
    pub retry_after: Duration,
    pub cause: Option<String>,
}
struct Activity {
    count: AtomicUsize,
    changed: Notify,
}
impl Activity {
    fn is_active(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
    }

    async fn started(&self) {
        while !self.is_active() {
            self.changed.notified().await;
        }
    }
}
/// Hold while the application uses a business session. Dropping releases priority.
/// Existing QUIC paths remain maintained by iroh throughout this lease.
pub struct BusinessActivity(Arc<Activity>);
impl Drop for BusinessActivity {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_one();
    }
}
enum Command {
    Contact(EndpointAddr),
    NetworkChanged,
}
pub struct MaintainedNetwork {
    resources: Arc<ResourceEndpoint>,
    #[cfg(feature = "rtc-probe")]
    rtc_repair: Option<crate::connection_coordinator::CoordinatorHook>,
    updates: watch::Receiver<MaintenanceStatus>,
    commands: mpsc::Sender<Command>,
    activity: Arc<Activity>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}
impl MaintainedNetwork {
    pub fn endpoint(&self) -> &iroh::endpoint::RestrictedEndpoint {
        self.resources.endpoint()
    }
    pub fn addr(&self) -> EndpointAddr {
        self.resources.addr()
    }
    /// Open or reuse the application's admitted member connection.
    pub async fn connect_member(&self, target: EndpointAddr) -> std::io::Result<MemberConnection> {
        let _activity = self.business_activity();
        self.resources
            .connect_member(target, Instant::now() + crate::connection_budget::DEFAULT)
            .await
    }
    /// Deliver the original selected member connection for application streams,
    /// irrespective of which side dialed it.
    pub async fn accept_member(
        &self,
    ) -> Option<Result<MemberConnection, iroh::endpoint::ConnectingError>> {
        let (owner, _) = self.resources.member_fusion.as_ref()?;
        owner.accept().await
    }
    /// The configured endpoint's existing common connection entry. This shares
    /// its current resource snapshot and does not create a second Node owner.
    pub fn coordinator(&self) -> crate::connection_coordinator::ConnectionCoordinator {
        self.resources.coordinator()
    }
    /// Repair the original RTC member session within the caller's contact budget.
    #[cfg(feature = "rtc-probe")]
    pub async fn repair_member_connection_until(
        &self,
        original: &Connection,
        contact: EndpointAddr,
        deadline: n0_future::time::Instant,
    ) -> Result<(), crate::connection_recovery::ConnectionPathRecoveryError> {
        self.rtc_repair
            .as_ref()
            .ok_or_else(|| {
                crate::connection_recovery_core::failed(
                    original,
                    "use MemberConnection::repair_path_until on a shared member endpoint",
                )
            })?
            .repair(
                &self.resources,
                original,
                contact,
                deadline,
                self.cancel.child_token(),
            )
            .await
    }
    pub fn node_status(&self) -> NodeStatus {
        self.updates.borrow().node.clone()
    }
    pub fn maintenance_status(&self) -> MaintenanceStatus {
        let mut status = self.updates.borrow().clone();
        if self.activity.is_active() {
            status.state = MaintenanceState::BusinessPriority;
        }
        status
    }
    pub fn watch_maintenance(&self) -> watch::Receiver<MaintenanceStatus> {
        self.updates.clone()
    }
    /// A route hint never grants membership. Identical hints do not reset pacing.
    pub async fn offer_contact(&self, hint: EndpointAddr) -> Result<(), NodeError> {
        let hint = crate::resources::bounded_contact_hint(hint, 8);
        self.commands
            .send(Command::Contact(hint))
            .await
            .map_err(|_| NodeError::InvalidData)
    }
    /// A client lifecycle/network event wakes the single selector; the frequency
    /// floor and same-identity in-flight guard still apply to repeated events.
    pub async fn network_changed(&self) -> Result<(), NodeError> {
        self.commands
            .send(Command::NetworkChanged)
            .await
            .map_err(|_| NodeError::InvalidData)
    }
    pub fn business_activity(&self) -> BusinessActivity {
        self.activity.count.fetch_add(1, Ordering::AcqRel);
        self.activity.changed.notify_one();
        BusinessActivity(self.activity.clone())
    }
    /// Business demand gets the same endpoint contact guard and resource snapshot.
    /// Keep the returned lease for the application's use of this Connection.
    pub async fn connect(
        &self,
        target: EndpointAddr,
        alpn: &[u8],
    ) -> Result<(Connection, BusinessActivity), ResourceContactError> {
        let activity = self.business_activity();
        let connection = self.resources.connect(target, alpn).await?;
        Ok((connection, activity))
    }
    pub fn remember_member_contact(
        &self,
        connection: &Connection,
        address: EndpointAddr,
    ) -> std::io::Result<()> {
        self.resources.remember_member_contact(connection, address)
    }
    pub async fn close(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for MaintainedNetwork {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
struct Candidate {
    address: EndpointAddr,
    verified: bool,
}
struct Neighbor {
    connection: Connection,
    sync_at: Instant,
}
struct CloseExchange(Option<ControlOwner>);
impl Drop for CloseExchange {
    fn drop(&mut self) {
        if let Some(connection) = &self.0 {
            connection.close(0u32.into(), b"maintenance exchange ended");
        }
    }
}
/// The mature p2panda breadth-first sampler consumes only this bounded local
/// projection; no additional Discovery/Gossip actors or endpoint loops run.
struct PeerSampler {
    store: SqliteStore,
    walker: RandomWalker<ChaCha20Rng, SqliteStore, VerifyingKey, NodeInfo>,
    previous: Option<DiscoveryResult<VerifyingKey, NodeInfo>>,
}
impl PeerSampler {
    async fn new(id: VerifyingKey) -> Result<Self, NodeError> {
        let store = SqliteStoreBuilder::memory()
            .min_connections(1)
            .max_connections(1)
            .build()
            .await
            .map_err(std::io::Error::other)?;
        let walker = RandomWalker::from_config(
            id,
            store.clone(),
            ChaCha20Rng::from_rng(&mut rand::rng()),
            RandomWalkerConfig {
                reset_walk_probability: 0.02,
            },
        );
        Ok(Self {
            store,
            walker,
            previous: None,
        })
    }
    async fn insert(&mut self, candidate: &Candidate) -> Result<(), NodeError> {
        let mut info = NodeInfo::from(candidate.address.clone());
        if candidate.verified {
            info = info.bootstrap();
        }
        let permit = self.store.begin().await.map_err(std::io::Error::other)?;
        self.store
            .insert_node_info_tx(info)
            .await
            .map_err(std::io::Error::other)?;
        self.store
            .commit(permit)
            .await
            .map_err(std::io::Error::other)?;
        self.previous = None;
        Ok(())
    }
    async fn next(&mut self) -> Result<Option<EndpointId>, NodeError> {
        let id = self
            .walker
            .next_node(self.previous.as_ref())
            .await
            .map_err(std::io::Error::other)?;
        if let Some(id) = id {
            self.previous = Some(DiscoveryResult::new(id));
        }
        id.map(|id| EndpointId::from_bytes(id.as_bytes()).map_err(|_| NodeError::InvalidData))
            .transpose()
    }
}

#[derive(Clone)]
struct HistoryHandler {
    provider: watch::Receiver<ReplicaProvider>,
    resources: Arc<ResourceEndpoint>,
    gate: AdmissionGate,
    permits: Arc<Semaphore>,
}
impl std::fmt::Debug for HistoryHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HistoryHandler")
    }
}
impl ProtocolHandler for HistoryHandler {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        let Ok(_permit) = self.permits.clone().try_acquire_owned() else {
            connection.close(0u32.into(), b"maintenance serving budget busy");
            return Ok(());
        };
        while self.gate.allows(&connection, ProtocolScope::Member) {
            let Ok(streams) = connection.accept_bi().await else {
                break;
            };
            let provider = self.provider.borrow().clone();
            if provider.serve_stream(&connection, streams).await.is_err() {
                break;
            }
        }
        connection.close(0u32.into(), b"maintenance member session ended");
        Ok(())
    }
}
impl ControlProtocolHandler for HistoryHandler {
    async fn accept(
        &self,
        control: iroh::endpoint::ControlConnection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        let connection = Arc::new(control);
        let Ok(_permit) = self.permits.clone().try_acquire_owned() else {
            connection.close(0u32.into(), b"maintenance serving budget busy");
            return Ok(());
        };
        let result = async {
            if connection.alpn() != RECOVERY_REPLICA_ALPN
                || !self.gate.allows_member_path_upgrade(&connection)
            {
                return Err(());
            }
            commit_ip(&self.resources, &connection, &[])
                .await
                .map_err(|_| ())?;
            let provider = self.provider.borrow().clone();
            provider.serve(&connection).await.map_err(|_| ())?;
            tokio::time::timeout(Duration::from_secs(12), connection.weak_handle().closed())
                .await
                .map_err(|_| ())?;
            Ok::<_, ()>(())
        }
        .await;
        if result.is_err() {
            connection.close(0u32.into(), b"maintenance recovery rejected");
        }
        Ok(())
    }
}

#[derive(Debug)]
struct FusedAdmission;

impl ProtocolHandler for FusedAdmission {
    async fn accept(&self, _connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        // Iroh hands the selected original to the shared member accept queue.
        Ok(())
    }
}

struct FusedRepair(Arc<ResourceEndpoint>);

impl std::fmt::Debug for FusedRepair {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FusedRepair")
    }
}

impl ControlProtocolHandler for FusedRepair {
    async fn accept(
        &self,
        control: iroh::endpoint::ControlConnection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        self.0
            .serve_member_repair(&control)
            .await
            .map_err(iroh::protocol::AcceptError::from_err)
    }
}

struct Coordinator {
    standby: crate::member_standby::MemberStandby,
    node: NativeNetwork,
    resources: Arc<ResourceEndpoint>,
    policy: MaintenancePolicy,
    candidates: BTreeMap<EndpointId, Candidate>,
    neighbors: BTreeMap<EndpointId, Neighbor>,
    sampler: PeerSampler,
    explore_at: Instant,
    #[cfg(feature = "rtc-probe")]
    rtc_maintenance: Option<rtc::RtcMaintenance>,
    last_attempt_at: Option<Instant>,
    status: MaintenanceStatus,
    published: watch::Sender<MaintenanceStatus>,
    provider: watch::Sender<ReplicaProvider>,
    activity: Arc<Activity>,
}
impl Coordinator {
    fn floor(&self) -> Duration {
        Duration::from_millis(self.policy.exploration_interval_ms)
    }
    fn schedule_standby(&mut self) {
        self.standby.schedule(&self.resources, &self.node.gate);
        self.status.max_in_flight = self.status.max_in_flight.max(self.standby.len());
    }
    fn member(&self, id: EndpointId) -> bool {
        self.node
            .status()
            .members
            .iter()
            .any(|(key, _)| key.as_bytes() == id.as_bytes())
    }
    fn permitted(&self, candidate: &Candidate) -> bool {
        candidate
            .address
            .addrs
            .iter()
            .any(|path| self.resources.allows_data_path(path))
    }
    async fn insert(&mut self, candidate: Candidate) -> Result<bool, NodeError> {
        let id = candidate.address.id;
        if id == self.resources.endpoint().id()
            || !self.permitted(&candidate)
            || (self.candidates.len() >= 64 && !self.candidates.contains_key(&id))
        {
            return Ok(false);
        }
        if self
            .candidates
            .get(&id)
            .is_some_and(|old| old.address == candidate.address)
        {
            return Ok(false);
        }
        self.resources
            .remember(candidate.address.clone(), ContactClass::Background);
        self.sampler.insert(&candidate).await?;
        self.candidates.insert(id, candidate);
        Ok(true)
    }
    fn wake(&mut self) {
        // New evidence can end a long failure delay, never the node's frequency floor.
        let earliest = self
            .last_attempt_at
            .map(|at| at + self.floor())
            .unwrap_or_else(Instant::now);
        self.explore_at = earliest.max(Instant::now());
    }
    async fn command(&mut self, command: Command) -> Result<(), NodeError> {
        match command {
            Command::Contact(address) => {
                if self
                    .insert(Candidate {
                        address,
                        verified: false,
                    })
                    .await?
                {
                    self.wake();
                }
            }
            Command::NetworkChanged => {
                self.resources.wake_all_background_backoff();
                self.standby.sync_wake_generation(&self.resources);
                self.wake();
            }
        }
        Ok(())
    }
    async fn publish(&mut self) {
        self.status.node = self.node.status();
        self.status.neighbors = self
            .neighbors
            .iter()
            .map(|(id, peer)| NeighborStatus {
                id: *id,
                stable_id: peer.connection.stable_id(),
                pings_sent: peer.connection.stats().frame_tx.ping,
            })
            .collect();
        self.status.retry_after = self.explore_at.saturating_duration_since(Instant::now());
        if self.activity.is_active() {
            self.status.state = MaintenanceState::BusinessPriority;
        } else if !self.neighbors.is_empty() {
            self.status.state = MaintenanceState::Connected;
        } else if self.status.state == MaintenanceState::Connected {
            self.status.state = MaintenanceState::TemporarilyUnreachable;
        }
        self.published.send_replace(self.status.clone());
        let mut provider = self.provider.borrow().clone();
        match provider.refresh(&self.node).await {
            Ok(true) => {
                self.provider.send_replace(provider);
            }
            Ok(false) => {}
            Err(error) => self.status.cause = Some(error.to_string()),
        }
    }
    fn persist_contacts(&self) -> Result<(), NodeError> {
        let contacts = self
            .candidates
            .values()
            .filter(|candidate| candidate.verified && self.member(candidate.address.id))
            .map(|candidate| candidate.address.clone())
            .collect::<Vec<_>>();
        self.node.save_maintenance_contacts(&contacts)
    }
    fn failed_contact(&mut self, attempt: &ContactAttempt, error: impl std::fmt::Display) {
        let cause = error.to_string();
        attempt.failed(cause.clone());
        self.status.cause = Some(cause);
        self.status.state = MaintenanceState::TemporarilyUnreachable;
    }

    async fn synchronize(
        &mut self,
        delivery: ConnectionDelivery,
        attempt: ContactAttempt,
        udp_hints: &[SocketAddr],
    ) -> Result<(), NodeError> {
        let (mut business, control) = match delivery {
            ConnectionDelivery::Business(connection) => {
                let control = connection.retain_control();
                (Some(connection), control)
            }
            ConnectionDelivery::Control(control) => (None, control),
        };
        let id = control.remote_id();
        let mut owned = CloseExchange(Some(control));
        let connection = owned.0.as_ref().unwrap();
        let deadline = attempt.deadline();
        let timed_out = || std::io::Error::other(ReplicaError::Transport);
        let exchange = async {
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            if connection.alpn() == RECOVERY_REPLICA_ALPN {
                if !self.node.gate.allows(connection, ProtocolScope::Bootstrap) {
                    return Err(std::io::Error::other(ReplicaError::Rejected));
                }
                commit_ip(&self.resources, connection, udp_hints)
                    .await
                    .map_err(std::io::Error::other)?;
            }
            if self.activity.is_active() {
                return Ok(None);
            }
            self.node
                .sync_replica_with_deadline(connection, deadline)
                .await
                .map(Some)
                .map_err(std::io::Error::other)
        };
        let result = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Err(timed_out()),
            result = exchange => result,
        };
        match result {
            Ok(None) => {}
            Ok(Some(outcome)) => {
                let complete =
                    outcome.complete() && self.node.gate.allows_member_path_upgrade(connection);
                if !complete {
                    self.status.last_sync = Some(outcome);
                    self.status.state = MaintenanceState::WaitingForDependencies;
                    attempt.failed("candidate recovery did not complete".into());
                    return Ok(());
                }
                let mut address = EndpointAddr::new(id);
                address.addrs.extend(
                    connection
                        .paths()
                        .iter()
                        .map(|path| path.remote_addr().clone())
                        .filter(|path| self.resources.allows_data_path(path))
                        .take(8),
                );
                let candidate = Candidate {
                    address,
                    verified: true,
                };
                match tokio::time::timeout_at(deadline, self.sampler.insert(&candidate)).await {
                    Ok(result) if Instant::now() < deadline => result?,
                    _ => {
                        self.failed_contact(&attempt, timed_out());
                        return Ok(());
                    }
                }
                let address = candidate.address.clone();
                self.candidates.insert(id, candidate);
                self.persist_contacts()?;
                if Instant::now() >= deadline {
                    self.failed_contact(&attempt, timed_out());
                    return Ok(());
                }
                self.resources.remember(address, ContactClass::Background);
                attempt.succeeded();
                self.status.last_sync = Some(outcome);
                self.status.cause = None;
                self.status.state = MaintenanceState::Connected;
                if connection.alpn() == REPLICA_ALPN
                    && self.neighbors.len() < self.policy.max_neighbors
                {
                    let connection = business.take().ok_or(NodeError::InvalidData)?;
                    owned.0.take();
                    self.neighbors.insert(
                        id,
                        Neighbor {
                            connection,
                            sync_at: Instant::now() + self.floor(),
                        },
                    );
                }
            }
            Err(error) => self.failed_contact(&attempt, error),
        }
        Ok(())
    }
    async fn step(&mut self) -> Result<(), NodeError> {
        if let Some(contacts) = &self.resources.member_contacts {
            contacts.refresh_async().await?;
        }
        self.neighbors.retain(|_, peer| {
            peer.connection.close_reason().is_none()
                && self
                    .node
                    .gate
                    .allows(&peer.connection, ProtocolScope::Member)
        });
        #[cfg(feature = "rtc-probe")]
        if let Some(active) = &mut self.rtc_maintenance {
            active.run_due(&self.candidates, &mut self.status).await;
        }
        if self.activity.is_active() || self.explore_at > Instant::now() {
            self.schedule_standby();
            return Ok(());
        }
        // Existing neighbor synchronization and new contacts share this coordinator.
        let due = self
            .neighbors
            .iter()
            .filter(|(_, peer)| peer.sync_at <= Instant::now())
            .map(|(id, peer)| (*id, peer.connection.clone()))
            .collect::<Vec<_>>();
        for (id, connection) in due {
            if self.standby.len() >= crate::maintenance_policy::MEMBER_BUILD_LIMIT {
                break;
            }
            if self.activity.is_active() {
                return Ok(());
            }
            let Ok((_, contact)) = self
                .resources
                .begin_contact_attempt(id, ContactClass::Background)
            else {
                if let Some(peer) = self.neighbors.get_mut(&id) {
                    peer.sync_at =
                        Instant::now() + Duration::from_millis(self.policy.exploration_interval_ms);
                }
                continue;
            };
            self.status.max_in_flight = self.status.max_in_flight.max(self.standby.len() + 1);
            if self.activity.is_active() {
                return Ok(());
            }
            match self
                .node
                .sync_replica_with_deadline(&connection, contact.deadline())
                .await
            {
                Ok(outcome) => {
                    if outcome.complete() {
                        contact.succeeded();
                    }
                    self.status.last_sync = Some(outcome);
                    if let Some(peer) = self.neighbors.get_mut(&id) {
                        peer.sync_at = Instant::now()
                            + Duration::from_millis(self.policy.exploration_interval_ms);
                    }
                }
                Err(error) => {
                    connection.close(0u32.into(), b"maintenance sync failed");
                    self.neighbors.remove(&id);
                    self.failed_contact(&contact, error);
                }
            }
            if self.activity.is_active() {
                self.explore_at = Instant::now() + self.floor();
                return Ok(());
            }
        }
        if self.activity.is_active() {
            self.explore_at = Instant::now() + self.floor();
            return Ok(());
        }
        let mut chosen = BTreeMap::new();
        // A full permanent view still samples one other source for state
        // coverage. That bounded exchange closes after sync; it does not add
        // another permanent neighbor or turn partial connectivity into a mesh.
        let contact_limit = if self.neighbors.len() < self.policy.max_neighbors {
            crate::maintenance_policy::MEMBER_BUILD_LIMIT
                .min(self.policy.max_neighbors - self.neighbors.len())
        } else {
            1
        }
        .min(crate::maintenance_policy::MEMBER_BUILD_LIMIT.saturating_sub(self.standby.len()));
        {
            for _ in 0..self.candidates.len().saturating_mul(2) {
                if chosen.len() >= contact_limit {
                    break;
                }
                let Some(id) = self.sampler.next().await? else {
                    break;
                };
                if self.neighbors.contains_key(&id)
                    || chosen.contains_key(&id)
                    || !self.resources.contact_ready(id, ContactClass::Background)
                {
                    continue;
                }
                let Some(candidate) = self.candidates.get(&id) else {
                    continue;
                };
                if candidate.verified && !self.member(id) {
                    continue;
                }
                if self.permitted(candidate) {
                    chosen.insert(id, candidate.clone());
                }
            }
        }
        let mut dials = FuturesUnordered::new();
        if self.activity.is_active() {
            return Ok(());
        }
        for candidate in chosen.into_values() {
            self.status.contact_attempts += 1;
            let resources = self.resources.clone();
            let alpn = if self.member(candidate.address.id) {
                REPLICA_ALPN
            } else {
                RECOVERY_REPLICA_ALPN
            };
            dials.push(async move {
                let udp_hints = if alpn == RECOVERY_REPLICA_ALPN {
                    candidate.address.ip_addrs().copied().collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                let result = resources
                    .connect_for_recovery(candidate.address, alpn, ContactClass::Background)
                    .await;
                (result, udp_hints)
            });
        }
        self.status.max_in_flight = self
            .status
            .max_in_flight
            .max(dials.len() + self.standby.len());
        let had_dials = !dials.is_empty();
        if had_dials {
            self.last_attempt_at = Some(Instant::now());
        }
        let activity = self.activity.clone();
        while let Some((result, udp_hints)) = tokio::select! {
            biased;
            _ = activity.started() => None,
            delivered = dials.next() => delivered,
        } {
            if activity.is_active() {
                if let Ok((delivery, _)) = result {
                    delivery.close(b"business activity paused ordinary maintenance");
                }
                break;
            }
            match result {
                Ok((connection, attempt)) => {
                    self.synchronize(connection, attempt, &udp_hints).await?
                }
                Err(error) => {
                    // Display reports retry pacing; retain the concrete dial failure too.
                    self.status.cause = Some(match &error {
                        crate::resources::ResourceContactError::TemporarilyUnreachable {
                            cause: Some(cause),
                            ..
                        } => format!("{error}: {cause}"),
                        _ => error.to_string(),
                    });
                    if !matches!(error, crate::resources::ResourceContactError::PathBudget(_)) {
                        self.status.state = MaintenanceState::TemporarilyUnreachable;
                    }
                }
            }
            if activity.is_active() {
                self.explore_at = Instant::now() + self.floor();
                return Ok(());
            }
        }
        let now = Instant::now();
        let default_next = now + self.floor();
        let floor_at = if had_dials {
            default_next
        } else {
            self.last_attempt_at
                .map_or(now, |at| at + self.floor())
                .max(now)
        };
        let neighbor_due = self.neighbors.values().map(|peer| peer.sync_at).min();
        let candidate_due = self
            .candidates
            .iter()
            .filter_map(|(&id, candidate)| {
                if self.neighbors.contains_key(&id)
                    || (candidate.verified && !self.member(id))
                    || !self.permitted(candidate)
                {
                    return None;
                }
                self.resources
                    .contact_ready_at(id, ContactClass::Background, now)
                    .map(|ready_at| ready_at.max(floor_at))
            })
            .min();
        self.explore_at = match (neighbor_due, candidate_due) {
            (Some(n), Some(c)) => n.min(c).min(default_next),
            (Some(n), None) => n.min(default_next),
            (None, Some(c)) => c.min(default_next),
            (None, None) => default_next,
        }
        .max(now);
        self.schedule_standby();
        if self.neighbors.is_empty()
            && self.status.state != MaintenanceState::WaitingForDependencies
        {
            self.status.state = MaintenanceState::TemporarilyUnreachable;
            if self.candidates.is_empty() {
                self.status.cause = Some("no permitted member contact; waiting for a new hint or startup resource configuration".into());
            }
        }
        Ok(())
    }
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        cancel: CancellationToken,
        router: Router,
    ) {
        let endpoint = self.resources.endpoint().clone();
        let mut net_gen = endpoint.udp_network_generation();
        let mut background_wake = self.resources.subscribe_background_wake();
        loop {
            let activity = self.activity.clone();
            let step_at = (!activity.is_active())
                .then_some(self.explore_at)
                .into_iter()
                .chain(self.standby.next_due())
                .min();
            #[cfg(feature = "rtc-probe")]
            let step_at = step_at
                .into_iter()
                .chain(self.rtc_maintenance.as_ref().map(|rtc| rtc.next_due))
                .min();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = self.standby.completed(), if self.standby.len() > 0 => {},
                _ = endpoint.wait_network_generation_change(&net_gen) => {
                    net_gen = endpoint.udp_network_generation();
                    self.resources.wake_all_background_backoff();
                    self.standby.sync_wake_generation(&self.resources);
                    self.wake();
                }
                changed = background_wake.changed() => {
                    if changed.is_ok() {
                        self.standby.sync_wake_generation(&self.resources);
                    }
                }
                command = commands.recv() => {
                    let Some(command) = command else { break; };
                    if let Err(error) = self.command(command).await { self.status.cause = Some(error.to_string()); }
                }
                _ = activity.changed.notified() => {}
                _ = async { tokio::time::sleep_until(step_at.unwrap()).await }, if step_at.is_some() => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        result = self.step() => {
                            if let Err(error) = result {
                                self.status.cause = Some(error.to_string());
                                self.status.state = MaintenanceState::TemporarilyUnreachable;
                                self.explore_at = Instant::now() + self.floor();
                                self.standby.defer_until(self.explore_at);
                            }
                        }
                    }
                }
            }
            self.publish().await;
        }
        self.status.state = MaintenanceState::Stopped;
        self.standby.stop().await;
        self.published.send_replace(self.status.clone());
        let _ = router.shutdown().await;
        self.node.close().await;
    }
}

#[cfg(test)]
mod replica_deadline_tests {
    use super::*;
    use tokio::{sync::oneshot, time::timeout};

    type HeldExchange = (usize, oneshot::Sender<ReplicaProvider>);

    #[derive(Debug)]
    struct HeldReplica(mpsc::UnboundedSender<HeldExchange>);

    impl ProtocolHandler for HeldReplica {
        async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
            while let Ok(streams) = connection.accept_bi().await {
                let (release, provider) = oneshot::channel::<ReplicaProvider>();
                if self.0.send((connection.stable_id(), release)).is_err() {
                    break;
                }
                let provider = tokio::select! {
                    biased;
                    _ = connection.closed() => break,
                    provider = provider => match provider {
                        Ok(provider) => provider,
                        Err(_) => break,
                    },
                };
                if provider.serve_stream(&connection, streams).await.is_err() {
                    break;
                }
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn maintenance_deadline_covers_new_contacts_and_neighbor_rechecks() {
        let (root, a, b) = crate::native_link_throughput::tests::admitted_pair().await;
        tokio::try_join!(
            Arc::try_unwrap(a).ok().unwrap().close(),
            Arc::try_unwrap(b).ok().unwrap().close(),
        )
        .unwrap();
        let mut provider = NativeNetwork::open(root.path().join("provider"))
            .await
            .unwrap();
        let consumer = NativeNetwork::open(root.path().join("consumer"))
            .await
            .unwrap();
        let history = provider.management_history().await.unwrap();
        let original = ReplicaProvider::new(&provider, history);
        let addition = p2panda_core::SigningKey::generate().verifying_key();
        let mut session = provider.begin_management_session();
        provider
            .manage(
                &mut session,
                crate::daily_management::ManagementAction::AddMember(addition),
            )
            .await
            .unwrap();
        let updated = ReplicaProvider::new(&provider, provider.management_history().await.unwrap());
        let addition = *addition.as_bytes();

        let mut config = consumer.resource_configuration().unwrap();
        config.maintenance.exploration_interval_ms = 250;
        config.maintenance.contact_timeout_ms = 1000;
        config.maintenance.standby_member_limit = Some(0);
        consumer.save_resource_configuration(&config).unwrap();
        provider
            .gate
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
        let resources = provider
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let (events, mut exchanges) = mpsc::unbounded_channel();
        let router = Router::builder(resources.endpoint().clone())
            .accept(REPLICA_ALPN, HeldReplica(events))
            .spawn();
        let consumer = consumer
            .maintain_network(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let mut status = consumer.watch_maintenance();
        consumer.offer_contact(resources.addr()).await.unwrap();

        let (_, late) = timeout(Duration::from_secs(3), exchanges.recv())
            .await
            .unwrap()
            .unwrap();
        let replica_failed = |status: &MaintenanceStatus| {
            status.neighbors.is_empty()
                && status.cause.as_deref() == Some("replica transport failed or timed out")
        };
        assert!(
            timeout(Duration::from_secs(2), status.wait_for(replica_failed))
                .await
                .unwrap()
                .unwrap()
                .last_sync
                .is_none()
        );
        let _ = late.send(updated.clone());

        let (established, retry) = timeout(Duration::from_secs(3), exchanges.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(retry.send(original).is_ok());
        let previous_scope = timeout(
            Duration::from_secs(2),
            status.wait_for(|status| {
                status.neighbors.len() == 1
                    && status
                        .last_sync
                        .as_ref()
                        .is_some_and(ReplicaOutcome::complete)
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .last_sync
        .as_ref()
        .unwrap()
        .scope
        .clone();

        let (rechecked, late) = timeout(Duration::from_secs(3), exchanges.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            established, rechecked,
            "recheck must use the existing neighbor"
        );
        {
            let failed = timeout(Duration::from_secs(2), status.wait_for(replica_failed))
                .await
                .unwrap()
                .unwrap();
            let previous = failed.last_sync.as_ref().unwrap();
            assert_eq!(previous.source, resources.endpoint().id());
            assert_eq!(previous.scope, previous_scope);
            assert!(previous.complete());
            assert!(
                !failed
                    .node
                    .members
                    .iter()
                    .any(|(id, _)| id.as_bytes() == &addition)
            );
        }
        let _ = late.send(updated.clone());

        let (_, retry) = timeout(Duration::from_secs(3), exchanges.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(retry.send(updated).is_ok());
        timeout(
            Duration::from_secs(2),
            status.wait_for(|status| {
                status.neighbors.len() == 1
                    && status
                        .last_sync
                        .as_ref()
                        .is_some_and(|sync| sync.complete() && sync.scope != previous_scope)
                    && status
                        .node
                        .members
                        .iter()
                        .any(|(id, _)| id.as_bytes() == &addition)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        consumer.close().await;
        router.shutdown().await.unwrap();
        resources.close().await;
        provider.close().await;
    }
}
impl NativeNetwork {
    /// Run membership synchronization and the application's shared iroh
    /// endpoint on the same local node.
    pub async fn maintain_application_network(
        self,
        bind_ip: Ipv4Addr,
        configure: impl FnOnce(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
    ) -> Result<MaintainedNetwork, NodeError> {
        self.maintain_network_inner(
            bind_ip,
            configure,
            |router| router,
            #[cfg(feature = "rtc-probe")]
            None,
            MemberProtocols::Shared,
        )
        .await
    }

    /// Start native maintenance with shared member connections and replica sync.
    pub async fn maintain_network(self, bind_ip: Ipv4Addr) -> Result<MaintainedNetwork, NodeError> {
        self.maintain_network_with(bind_ip, |router| router).await
    }
    /// Add application protocol handlers to this same endpoint/router. Classify
    /// their ALPNs on admission_gate before startup as for ordinary endpoints.
    pub async fn maintain_network_with(
        self,
        bind_ip: Ipv4Addr,
        routes: impl FnOnce(RouterBuilder) -> RouterBuilder,
    ) -> Result<MaintainedNetwork, NodeError> {
        self.maintain_network_with_endpoint(bind_ip, |builder| builder, routes)
            .await
    }

    /// Install application-owned custom transports on the same configured
    /// endpoint. Resource policy and the existing maintenance owner still apply.
    pub async fn maintain_network_with_endpoint(
        self,
        bind_ip: Ipv4Addr,
        configure: impl FnOnce(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
        routes: impl FnOnce(RouterBuilder) -> RouterBuilder,
    ) -> Result<MaintainedNetwork, NodeError> {
        self.maintain_network_inner(
            bind_ip,
            configure,
            routes,
            #[cfg(feature = "rtc-probe")]
            None,
            MemberProtocols::SharedWithRawRoutes,
        )
        .await
    }

    /// Run the raw member protocol and its ACTIVE handler for RTC peers on
    /// this node's existing contact and replica lifecycle.
    #[cfg(feature = "rtc-probe")]
    pub async fn maintain_network_with_rtc(
        self,
        bind_ip: Ipv4Addr,
        rtc: crate::rtc_transport::RtcTransport,
        configure: impl FnOnce(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
        routes: impl FnOnce(RouterBuilder) -> RouterBuilder,
    ) -> Result<MaintainedNetwork, NodeError> {
        self.maintain_network_inner(bind_ip, configure, routes, Some(rtc), MemberProtocols::Raw)
            .await
    }

    async fn maintain_network_inner(
        self,
        bind_ip: Ipv4Addr,
        configure: impl FnOnce(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
        routes: impl FnOnce(RouterBuilder) -> RouterBuilder,
        #[cfg(feature = "rtc-probe")] rtc: Option<crate::rtc_transport::RtcTransport>,
        protocols: MemberProtocols,
    ) -> Result<MaintainedNetwork, NodeError> {
        let config = self.resource_configuration()?;
        self.gate
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
        let policy = config.maintenance.clone();
        policy.validate()?;
        let mut path_policy = config.path_selection.clone();
        path_policy.reevaluation_interval_ms = path_policy
            .reevaluation_interval_ms
            .max(policy.quality_interval_ms);
        #[cfg(feature = "rtc-probe")]
        let rtc_installed = rtc.is_some();
        #[cfg(not(feature = "rtc-probe"))]
        let rtc_installed = false;
        let selector = path_policy.selector_with_native_rtc(rtc_installed)?;
        let builder = configure(
            Endpoint::builder(iroh::endpoint::presets::Minimal)
                .bind_addr(SocketAddr::from((bind_ip, 0)))
                .map_err(|_| NodeError::InvalidData)?
                .connection_path_selector(selector),
        );
        let resources = self
            .bind_configured_endpoint_with_options(
                builder,
                #[cfg(feature = "rtc-probe")]
                rtc,
                protocols,
            )
            .await?;
        let resources =
            resources.with_contact_timeout(Duration::from_millis(policy.contact_timeout_ms))?;
        resources
            .endpoint()
            .address_lookup()
            .map_err(std::io::Error::other)?
            .add(resources.contacts.clone());
        let resources = Arc::new(resources);
        #[cfg(feature = "rtc-probe")]
        resources.install_rtc_withdrawal_handler(self.gate.clone());
        #[cfg(feature = "rtc-probe")]
        let rtc_repair = rtc_installed.then(|| resources.active_coordinator(self.gate.clone()));
        let provider = ReplicaProvider::new(&self, self.management_history().await?);
        let (provider_tx, provider_rx) = watch::channel(provider);
        let handler = HistoryHandler {
            provider: provider_rx,
            resources: resources.clone(),
            gate: self.gate.clone(),
            permits: Arc::new(Semaphore::new(
                policy.max_neighbors + crate::maintenance_policy::MEMBER_BUILD_LIMIT,
            )),
        };
        let router = Router::builder(resources.endpoint().clone())
            .accept(REPLICA_ALPN, handler.clone())
            .accept_control(RECOVERY_REPLICA_ALPN, handler);
        let router = if protocols != MemberProtocols::Raw {
            resources.install_member_repair();
            router
                .accept(crate::native_network::FUSED_MEMBER_ALPN, FusedAdmission)
                .accept_control(
                    crate::connection_recovery::CONNECTION_RECOVERY_ALPN,
                    FusedRepair(resources.clone()),
                )
        } else {
            router
        };
        #[cfg(feature = "rtc-probe")]
        let router = if rtc_installed {
            router.accept_control(
                crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN,
                self.active_improvement_handler(resources.clone()),
            )
        } else {
            router
        };
        let router = routes(router).spawn();
        let status = MaintenanceStatus {
            state: MaintenanceState::Starting,
            node: self.status(),
            neighbors: Vec::new(),
            last_sync: None,
            contact_attempts: 0,
            max_in_flight: 0,
            retry_after: Duration::ZERO,
            cause: None,
        };
        let (published, updates) = watch::channel(status.clone());
        let (commands, incoming) = mpsc::channel(16);
        let activity = Arc::new(Activity {
            count: AtomicUsize::new(0),
            changed: Notify::new(),
        });
        let sampler = PeerSampler::new(self.status().node_id).await?;
        let saved = self.saved_maintenance_contacts()?;
        let cancel = CancellationToken::new();
        #[cfg(feature = "rtc-probe")]
        let rtc_maintenance = rtc_repair.as_ref().map(|adapter| {
            rtc::RtcMaintenance::new(
                resources.clone(),
                self.gate.clone(),
                adapter.clone(),
                cancel.clone(),
            )
        });
        let mut coordinator = Coordinator {
            standby: crate::member_standby::MemberStandby::new(&resources),
            node: self,
            resources: resources.clone(),
            policy,
            candidates: BTreeMap::new(),
            neighbors: BTreeMap::new(),
            sampler,
            explore_at: Instant::now(),
            #[cfg(feature = "rtc-probe")]
            rtc_maintenance,
            last_attempt_at: None,
            status,
            published,
            provider: provider_tx,
            activity: activity.clone(),
        };
        for address in saved {
            if coordinator.member(address.id) {
                coordinator
                    .insert(Candidate {
                        address,
                        verified: true,
                    })
                    .await?;
            }
        }
        let task = tokio::spawn(coordinator.run(incoming, cancel.clone(), router));
        Ok(MaintainedNetwork {
            resources,
            #[cfg(feature = "rtc-probe")]
            rtc_repair,
            updates,
            commands,
            activity,
            cancel,
            task: Some(task),
        })
    }
}

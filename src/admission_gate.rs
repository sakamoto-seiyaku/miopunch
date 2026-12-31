//! Shared endpoint admission policy. Every ALPN is classified before an
//! authenticated iroh connection is handed to a protocol handler. A successful
//! TLS handshake alone never grants network data or management history.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use iroh::endpoint::{
    BeforeConnectOutcome, Builder, Connection, ControlMessageFormat, WeakConnectionHandle,
    WeakControlConnection,
};
use iroh_base::EndpointId;

use crate::admission_proof::{AdmissionScope, AdmissionSecret, BootstrapProof, ProofFailure};
use crate::control_protocol::AuthenticatedControl;
use crate::genesis_recovery::RECOVERY_ALPN;
use crate::member_bootstrap::MEMBER_BOOTSTRAP_ALPN;
use crate::nat_selector::{LearningScope, ProbeProtocol};
use crate::tcp_transport::DATA_TRANSPORT_ID;

pub const ADMISSION_REQUEST_ALPN: &[u8] = crate::connection_coordinator::ADMISSION_REQUEST_ALPN;
/// Explicit precode selection lets one endpoint serve manual and preauthorized
/// invitations concurrently. It grants only the same restricted request scope.
pub const PRECODE_REQUEST_ALPN: &[u8] = crate::connection_coordinator::PRECODE_REQUEST_ALPN;
pub const CONTROL_ALPN: &[u8] = b"miocube/control/1";

const MAX_SESSIONS: usize = 4096;

/// The maximum scope an ALPN can receive. Its handler must still validate
/// invitation or root proofs before releasing any admission material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolScope {
    AdmissionRequest,
    GenesisRecovery,
    Bootstrap,
    Member,
    /// Restricted replacement distribution. A staged credential can prove
    /// this scope only; ordinary bootstrap/business still require the active one.
    Rotation,
}

#[derive(Debug)]
struct Session {
    connection: WeakControlConnection,
    business: Option<WeakConnectionHandle>,
    marker: Arc<()>,
    peer: [u8; 32],
    scope: ProtocolScope,
    alpn: Vec<u8>,
    proof: Option<Arc<BootstrapProof>>,
    client: bool,
    direct_candidates: crate::nat_direct::CandidateProgress,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Exceptions have no BootstrapProof to close them. A newly verified
        // removal must terminate their existing restricted streams as well.
        self.connection
            .close(0u32.into(), b"admission session ended");
    }
}

impl Session {
    fn valid(&self, policy: &Policy) -> bool {
        if !self.connection.is_open() {
            return false;
        }
        if self.alpn == crate::device_protocol::DEPARTURE_ALPN {
            return policy.departure_contact_allowed(&self.peer, self.client);
        }
        if self.alpn == crate::device_protocol::REMOVAL_ALPN {
            return policy.removal_contact_allowed(&self.peer, self.client);
        }
        if let Some(service) = policy.services.get(self.alpn.as_slice()) {
            if !self.client && service.denied.contains(&self.peer) {
                return false;
            }
            if policy.service_guest(&self.alpn, &self.peer) {
                return true;
            }
        }
        match self.scope {
            ProtocolScope::AdmissionRequest => true,
            ProtocolScope::GenesisRecovery => !policy.removed.contains(&self.peer),
            ProtocolScope::Bootstrap | ProtocolScope::Member | ProtocolScope::Rotation => {
                if policy.removed.contains(&self.peer) || policy.removed.contains(&policy.local_id)
                {
                    return false;
                }
                let Some(proof) = &self.proof else {
                    return false;
                };
                let current = policy.secret.as_ref().is_some_and(|secret| {
                    proof.scope() == &policy.scope
                        && proof.credential_fingerprint() == &secret.fingerprint(&policy.scope)
                });
                let staged = self.scope == ProtocolScope::Rotation
                    && policy.staged.as_ref().is_some_and(|(scope, secret)| {
                        proof.scope() == scope
                            && proof.credential_fingerprint() == &secret.fingerprint(scope)
                    });
                (current || staged)
                    && (!matches!(self.scope, ProtocolScope::Member | ProtocolScope::Rotation)
                        || (policy.members.contains(&self.peer)
                            && policy.members.contains(&policy.local_id)))
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Policy {
    local_id: [u8; 32],
    scope: AdmissionScope,
    secret: Option<AdmissionSecret>,
    staged: Option<(AdmissionScope, AdmissionSecret)>,
    members: HashSet<[u8; 32]>,
    removed: HashSet<[u8; 32]>,
    authorization_epoch: u64,
    services: HashMap<Vec<u8>, ScopedService>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct ScopedService {
    guests: HashMap<[u8; 32], u64>,
    denied: HashSet<[u8; 32]>,
}
impl Policy {
    fn departure_contact_allowed(&self, peer: &[u8; 32], client: bool) -> bool {
        self.secret.is_some()
            && if client {
                self.removed.contains(&self.local_id) && self.members.contains(peer)
            } else {
                self.members.contains(&self.local_id)
            }
    }

    fn member_contact_allowed(&self, peer: &[u8; 32]) -> bool {
        self.secret.is_some()
            && self.members.contains(&self.local_id)
            && self.members.contains(peer)
            && !self.removed.contains(&self.local_id)
            && !self.removed.contains(peer)
    }

    fn removal_contact_allowed(&self, peer: &[u8; 32], client: bool) -> bool {
        self.secret.is_some()
            && self.members.contains(&self.local_id)
            && if client {
                !self.removed.contains(peer)
            } else {
                self.removed.contains(peer)
            }
    }

    fn service_guest(&self, alpn: &[u8], peer: &[u8; 32]) -> bool {
        !self.removed.contains(peer)
            && !self.removed.contains(&self.local_id)
            && self
                .services
                .get(alpn)
                .and_then(|service| service.guests.get(peer))
                .is_some_and(|expires| crate::service_policy::now() < *expires)
    }
}

#[derive(Debug)]
struct State {
    policy: Policy,
    protocols: HashMap<Vec<u8>, ProtocolScope>,
    lifecycle_protocols: Option<BTreeSet<Vec<u8>>>,
    allowed_data_custom_ids: BTreeSet<u64>,
    sessions: HashMap<usize, Session>,
    udp_permissions: Vec<std::sync::Weak<crate::nat_connection::UdpPermission>>,
}

impl State {
    fn invalidate_udp_rounds(&mut self) {
        self.udp_permissions.retain(|entry| {
            let Some(permission) = entry.upgrade() else {
                return false;
            };
            permission.invalidate();
            true
        });
    }
}

/// Cloneable policy handle for the one shared native or p2panda iroh Endpoint.
/// Sessions keep only weak QUIC handles; dropping a protocol's last connection
/// handle still closes it normally. Management view changes close affected
/// sessions immediately, including ones already handed to protocol handlers.
#[derive(Clone, Debug)]
pub struct AdmissionGate {
    state: Arc<Mutex<State>>,
    message_bootstrap: bool,
    request_coordinator: bool,
    path_revision: Arc<AtomicU64>,
    path_updates: Arc<n0_watcher::Watchable<u64>>,
    maintenance: crate::session_maintenance::SessionMaintenance,
}

/// An independently readable generation token; safe under the QUIC driver lock.
/// Only the gate can advance its source revision, before applying a scope change.
#[derive(Clone, Debug)]
pub(crate) struct PathQualification {
    revision: Arc<AtomicU64>,
    observed: u64,
    updates: n0_watcher::Direct<u64>,
}
impl PathQualification {
    pub(crate) fn is_current(&self) -> bool {
        self.revision.load(Ordering::Acquire) == self.observed
    }
    pub(crate) fn updates(&self) -> n0_watcher::Direct<u64> {
        self.updates.clone()
    }
    pub(crate) fn revision(&self) -> u64 {
        self.observed
    }
}

impl AdmissionGate {
    pub(crate) fn update_file_policy(
        &self,
        guests: Vec<([u8; 32], u64)>,
        denied: HashSet<[u8; 32]>,
    ) {
        self.update_service_policy(crate::file_transfer::FILE_ALPN, guests, denied);
    }
    /// Only implemented service ALPNs can receive a verified scoped guest.
    /// Updating one service never broadens another service's transport scope.
    pub(crate) fn update_service_policy(
        &self,
        alpn: &[u8],
        guests: Vec<([u8; 32], u64)>,
        denied: HashSet<[u8; 32]>,
    ) {
        assert!(
            crate::clipboard::CLIPBOARD_ALPNS.contains(&alpn)
                || matches!(
                    alpn,
                    crate::file_transfer::FILE_ALPN
                        | crate::forwarding::TCP_ALPN
                        | crate::forwarding::UDP_ALPN
                        | crate::web::WEB_ALPN
                        | crate::terminal::TERMINAL_ALPN
                )
        );
        let mut state = self.state.lock().expect("admission policy lock");
        let service = ScopedService {
            guests: guests.into_iter().collect(),
            denied,
        };
        if state.policy.services.get(alpn) != Some(&service) {
            self.invalidate_path_qualifications();
        }
        state.policy.services.insert(alpn.to_vec(), service);
        let policy = state.policy.clone();
        state.sessions.retain(|_, session| session.valid(&policy));
    }
    pub fn new(
        local_id: EndpointId,
        scope: AdmissionScope,
        secret: Option<AdmissionSecret>,
    ) -> Self {
        let mut protocols = HashMap::new();
        protocols.insert(
            ADMISSION_REQUEST_ALPN.to_vec(),
            ProtocolScope::AdmissionRequest,
        );
        protocols.insert(
            PRECODE_REQUEST_ALPN.to_vec(),
            ProtocolScope::AdmissionRequest,
        );
        for alpn in [
            crate::connection_coordinator::MEMBER_ALPN,
            crate::connection_coordinator::REPLICA_ALPN,
        ] {
            protocols.insert(alpn.to_vec(), ProtocolScope::Member);
        }
        protocols.insert(
            crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN.to_vec(),
            ProtocolScope::Bootstrap,
        );
        protocols.insert(RECOVERY_ALPN.to_vec(), ProtocolScope::GenesisRecovery);
        protocols.insert(
            crate::management_recovery::MANAGEMENT_RECOVERY_ALPN.to_vec(),
            ProtocolScope::GenesisRecovery,
        );
        protocols.insert(MEMBER_BOOTSTRAP_ALPN.to_vec(), ProtocolScope::Bootstrap);
        protocols.insert(
            crate::connection_recovery::CONNECTION_RECOVERY_ALPN.to_vec(),
            ProtocolScope::Bootstrap,
        );
        protocols.insert(CONTROL_ALPN.to_vec(), ProtocolScope::Bootstrap);
        protocols.insert(
            crate::network_recovery::RECOVERY_REPLICA_ALPN.to_vec(),
            ProtocolScope::Bootstrap,
        );
        #[cfg(not(target_arch = "wasm32"))]
        {
            protocols.insert(
                crate::policy_rescue::POLICY_RESCUE_ALPN.to_vec(),
                ProtocolScope::Bootstrap,
            );
            protocols.insert(
                crate::policy_rescue::POLICY_SYNC_ALPN.to_vec(),
                ProtocolScope::Bootstrap,
            );
        }
        protocols.insert(
            crate::admission_rotation::ADMISSION_ROTATION_ALPN.to_vec(),
            ProtocolScope::Rotation,
        );
        protocols.insert(
            crate::admission_rotation::ROTATION_DELIVERY_ALPN.to_vec(),
            ProtocolScope::AdmissionRequest,
        );
        Self {
            path_revision: Arc::new(AtomicU64::new(0)),
            path_updates: Arc::new(n0_watcher::Watchable::new(0)),
            maintenance: crate::session_maintenance::SessionMaintenance::default(),
            message_bootstrap: false,
            request_coordinator: false,
            state: Arc::new(Mutex::new(State {
                policy: Policy {
                    local_id: *local_id.as_bytes(),
                    scope,
                    secret,
                    staged: None,
                    members: HashSet::new(),
                    removed: HashSet::new(),
                    authorization_epoch: 0,
                    services: HashMap::new(),
                },
                protocols,
                lifecycle_protocols: None,
                allowed_data_custom_ids: BTreeSet::from([DATA_TRANSPORT_ID]),
                sessions: HashMap::new(),
                udp_permissions: Vec::new(),
            })),
        }
    }

    pub(crate) fn register_udp_permission(
        &self,
        permission: &Arc<crate::nat_connection::UdpPermission>,
    ) {
        let mut state = self.state.lock().expect("admission policy lock");
        let entry = Arc::downgrade(permission);
        state.udp_permissions.retain(|p| p.strong_count() != 0);
        if !state.udp_permissions.iter().any(|p| p.ptr_eq(&entry)) {
            state.udp_permissions.push(entry);
        }
    }

    /// Lifecycle restriction is independent of membership and cannot be undone
    /// by replaying an authorization view or registering another protocol.
    pub(crate) fn restrict_lifecycle(&self, protocols: Option<BTreeSet<Vec<u8>>>) {
        let mut state = self.state.lock().expect("admission policy lock");
        if state.lifecycle_protocols != protocols {
            self.invalidate_path_qualifications();
            state.invalidate_udp_rounds();
        }
        state.lifecycle_protocols = protocols;
        let allowed = state.lifecycle_protocols.clone();
        state.sessions.retain(|_, session| {
            session.connection.is_open()
                && allowed
                    .as_ref()
                    .is_none_or(|set| set.contains(session.alpn.as_slice()))
        });
    }

    /// Classify a protocol before registering it with Router or p2panda.
    /// Unknown ALPNs fail closed even if the endpoint advertises them.
    pub fn register_protocol(&self, alpn: &[u8], scope: ProtocolScope) {
        let mut state = self.state.lock().expect("admission policy lock");
        match state.protocols.get(alpn) {
            Some(existing) => assert_eq!(*existing, scope, "an ALPN cannot change admission scope"),
            None => {
                state.protocols.insert(alpn.to_vec(), scope);
            }
        }
    }

    /// p2panda mixes each protocol identifier with its 32-byte NetworkId.
    /// Register the wire ALPN rather than the unmixed identifier: Gossip holds
    /// the underlying endpoint directly, so a connect wrapper is insufficient.
    pub fn register_p2panda_protocol(
        &self,
        protocol_id: &[u8],
        network_id: [u8; 32],
        scope: ProtocolScope,
    ) {
        let mut input = Vec::with_capacity(protocol_id.len() + network_id.len());
        input.extend_from_slice(protocol_id);
        input.extend_from_slice(&network_id);
        self.register_protocol(p2panda_core::Hash::digest(&input).as_bytes(), scope);
    }

    pub fn register_p2panda_defaults(&self, network_id: [u8; 32]) {
        self.register_p2panda_protocol(
            b"p2panda/confidential_discovery/v1",
            network_id,
            ProtocolScope::Member,
        );
        self.register_p2panda_protocol(b"/iroh-gossip/1", network_id, ProtocolScope::Member);
        self.register_p2panda_protocol(b"p2panda/log_sync/v1", network_id, ProtocolScope::Member);
    }

    /// Explicitly allow a data-capable custom carrier on member connections.
    /// Unknown custom carriers remain restricted to bootstrap/control. Calling
    /// this after sessions exist closes admitted sessions so the expanded path
    /// policy is applied on reconnect.
    pub fn register_data_carrier(&self, transport_id: u64) {
        let mut state = self.state.lock().expect("admission policy lock");
        if state.allowed_data_custom_ids.insert(transport_id) {
            self.invalidate_path_qualifications();
            state.invalidate_udp_rounds();
            state
                .sessions
                .retain(|_, session| session.scope != ProtocolScope::Member);
        }
    }

    /// Select restricted admission after configuring the shared endpoint builder.
    /// Control purposes retain only their narrow handle; business is delivered
    /// after current authorization and a fresh permitted path have been checked.
    pub fn configure(&self, builder: Builder) -> iroh::endpoint::RestrictedBuilder {
        builder
            .hooks(crate::connection_coordinator::AdmissionBeforeConnect(
                self.clone(),
            ))
            .restricted_application(self.clone())
    }

    /// Endpoint-local permission for supported signaling adapters' bootstrap.
    /// Install together with the common path coordinator on the same endpoint.
    pub(crate) fn with_message_bootstrap(&self) -> Self {
        Self {
            state: self.state.clone(),
            message_bootstrap: true,
            request_coordinator: self.request_coordinator,
            path_revision: self.path_revision.clone(),
            path_updates: self.path_updates.clone(),
            maintenance: self.maintenance.clone(),
        }
    }

    /// Install with the common coordinator on the same endpoint builder. Request
    /// purposes stay restricted until it validates peer, purpose, nonce and
    /// current policy. Raw gates retain the standalone stage agreement.
    pub(crate) fn with_request_coordinator(&self) -> Self {
        Self {
            request_coordinator: true,
            ..self.clone()
        }
    }

    pub(crate) fn maintenance(&self) -> crate::session_maintenance::SessionMaintenance {
        self.maintenance.clone()
    }

    fn member_carrier_allowed(&self, id: u64, data_ids: &BTreeSet<u64>) -> bool {
        data_ids.contains(&id)
            || (self.message_bootstrap && id == crate::member_transport::TRANSPORT_ID)
    }

    /// Supply only the locally verified, currently applied management view.
    /// A valid correction can re-add an identity; it must use a new connection.
    pub fn update_authorization(
        &self,
        members: impl IntoIterator<Item = [u8; 32]>,
        removed: impl IntoIterator<Item = [u8; 32]>,
    ) {
        let mut state = self.state.lock().expect("admission policy lock");
        let members: HashSet<_> = members.into_iter().collect();
        let removed: HashSet<_> = removed.into_iter().collect();
        let member_lost = !state.policy.members.is_subset(&members);
        let removed_gained = !removed.is_subset(&state.policy.removed);
        let changed = state.policy.members != members || state.policy.removed != removed;
        if changed && (member_lost || removed_gained) {
            state.invalidate_udp_rounds();
            state.policy.authorization_epoch = state
                .policy
                .authorization_epoch
                .checked_add(1)
                .expect("authorization epoch exhausted");
        }
        state.policy.members = members;
        // The one-way departure receiver still owes its receipt after applying
        // the sender's removal. Other sessions lose access immediately.
        let newly_removed: HashSet<_> =
            removed.difference(&state.policy.removed).copied().collect();
        let local_removed = newly_removed.contains(&state.policy.local_id);
        state.sessions.retain(|_, session| {
            !local_removed
                && (!newly_removed.contains(&session.peer)
                    || !session.client && session.alpn == crate::device_protocol::DEPARTURE_ALPN)
        });
        state.policy.removed = removed;
        let policy = state.policy.clone();
        state.sessions.retain(|_, session| session.valid(&policy));
        drop(state);
        if changed {
            self.invalidate_path_qualifications();
        }
    }

    /// Rotate the locally accepted credential generation and terminate every
    /// session proved under the old credential. The durable store must commit
    /// the rotation before the caller invokes this method.
    pub fn rotate_secret(&self, scope: AdmissionScope, secret: AdmissionSecret) {
        let mut state = self.state.lock().expect("admission policy lock");
        self.invalidate_path_qualifications();
        if state.policy.scope != scope
            || state
                .policy
                .secret
                .as_ref()
                .is_none_or(|old| old.fingerprint(&scope) != secret.fingerprint(&scope))
        {
            state.invalidate_udp_rounds();
        }
        state.policy.scope = scope;
        state.policy.secret = Some(secret);
        state.policy.staged = None;
        let policy = state.policy.clone();
        state.sessions.retain(|_, session| session.valid(&policy));
    }

    pub(crate) fn stage_rotation_secret(&self, scope: AdmissionScope, secret: AdmissionSecret) {
        self.state
            .lock()
            .expect("admission policy lock")
            .policy
            .staged = Some((scope, secret));
    }

    pub(crate) fn suspend_secret(&self) {
        let mut state = self.state.lock().expect("admission policy lock");
        self.invalidate_path_qualifications();
        if state.policy.secret.is_some() {
            state.invalidate_udp_rounds();
        }
        state.policy.secret = None;
        let policy = state.policy.clone();
        state.sessions.retain(|_, session| session.valid(&policy));
    }

    /// Recheck a live connection before a handler releases protected data.
    /// In particular, a Bootstrap connection cannot be used as Member scope.
    pub fn allows(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        required: ProtocolScope,
    ) -> bool {
        let state = self.state.lock().expect("admission policy lock");
        state
            .sessions
            .get(&connection.stable_id())
            .is_some_and(|session| {
                session.peer == *connection.remote_id().as_bytes()
                    && session.scope == required
                    && session.valid(&state.policy)
            })
    }

    fn invalidate_path_qualifications(&self) {
        self.path_revision
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
                revision.checked_add(1)
            })
            .expect("admission path revision exhausted");
        let _ = self
            .path_updates
            .set(self.path_revision.load(Ordering::Acquire));
    }

    // A read witness for restricted control only. It is not a data lease/proof.
    pub(crate) fn request_revision(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Option<u64> {
        let state = self.state.lock().expect("admission policy lock");
        let session = state.sessions.get(&connection.stable_id())?;
        (session.peer == *connection.remote_id().as_bytes()
            && session.scope == ProtocolScope::AdmissionRequest
            && session.valid(&state.policy))
        .then(|| self.path_revision.load(Ordering::Acquire))
    }

    pub(crate) fn path_qualification(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Option<PathQualification> {
        let state = self.state.lock().expect("admission policy lock");
        let session = state.sessions.get(&connection.stable_id())?;
        (session.peer == *connection.remote_id().as_bytes()
            && session.scope == ProtocolScope::Member
            && session.valid(&state.policy))
        .then(|| PathQualification {
            revision: self.path_revision.clone(),
            observed: self.path_revision.load(Ordering::Acquire),
            updates: self.path_updates.watch(),
        })
    }

    pub(crate) fn member_contact_allowed(&self, peer: EndpointId) -> bool {
        let state = self.state.lock().expect("admission policy lock");
        state.policy.member_contact_allowed(peer.as_bytes())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn departure_contact_allowed(&self, peer: EndpointId) -> bool {
        let state = self.state.lock().expect("admission policy lock");
        state
            .policy
            .departure_contact_allowed(peer.as_bytes(), true)
    }

    /// A complete frame can outlive the connection that delivered it. Recheck
    /// current authority against the proof captured on that exact member wire.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn accepts_member_history(&self, proof: &BootstrapProof) -> bool {
        let state = self.state.lock().expect("admission policy lock");
        let policy = &state.policy;
        state
            .lifecycle_protocols
            .as_ref()
            .is_none_or(|protocols| protocols.contains(crate::service_policy::POLICY_ALPN))
            && policy.member_contact_allowed(proof.peer().as_bytes())
            && proof.scope() == &policy.scope
            && policy.secret.as_ref().is_some_and(|secret| {
                proof.credential_fingerprint() == &secret.fingerprint(&policy.scope)
            })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn member_contact_peers(&self) -> Vec<EndpointId> {
        self.contact_snapshot()
    }

    /// Reuse a sorted view until membership, lifecycle or credential changes.
    /// This is scheduling data only; actual attempts recheck live admission.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn member_contact_snapshot(
        &self,
        previous: Option<u64>,
    ) -> Option<(u64, BTreeSet<EndpointId>)> {
        let revision = self.path_revision.load(Ordering::Acquire);
        (previous != Some(revision)).then(|| (revision, self.contact_snapshot()))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn contact_snapshot<T: FromIterator<EndpointId> + Default>(&self) -> T {
        let state = self.state.lock().expect("admission policy lock");
        if state.policy.secret.is_none()
            || !state.policy.members.contains(&state.policy.local_id)
            || state.policy.removed.contains(&state.policy.local_id)
        {
            return T::default();
        }
        state
            .policy
            .members
            .iter()
            .filter(|id| **id != state.policy.local_id && !state.policy.removed.contains(*id))
            .filter_map(|id| EndpointId::from_bytes(id).ok())
            .collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn member_contact_ended(&self, peer: EndpointId) {
        use n0_watcher::Watcher;
        let mut updates = self.path_updates.watch();
        while self.member_contact_allowed(peer) {
            if updates.updated().await.is_err() {
                break;
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn scoped_guest_contact_allowed(&self, peer: EndpointId, alpn: &[u8]) -> bool {
        self.state
            .lock()
            .expect("admission policy lock")
            .policy
            .service_guest(alpn, peer.as_bytes())
    }

    pub(crate) fn live_member_connections(&self) -> Vec<Connection> {
        let state = self.state.lock().expect("admission policy lock");
        state
            .sessions
            .values()
            .filter(|session| {
                session.scope == ProtocolScope::Member && session.valid(&state.policy)
            })
            .filter_map(|session| session.business.as_ref()?.upgrade())
            .filter(|connection| connection.close_reason().is_none())
            .collect()
    }

    pub(crate) fn member_connection_for_binding(
        &self,
        peer: iroh::EndpointId,
        binding: &[u8; 32],
    ) -> Option<Connection> {
        let state = self.state.lock().expect("admission policy lock");
        state
            .sessions
            .values()
            .filter(|session| {
                session.peer == *peer.as_bytes()
                    && session.scope == ProtocolScope::Member
                    && session.valid(&state.policy)
            })
            .filter_map(|session| session.business.as_ref()?.upgrade())
            .find(|connection| {
                connection.close_reason().is_none()
                    && crate::connection_recovery::binding(connection)
                        .is_ok_and(|actual| &actual == binding)
            })
    }

    /// An admitted control connection may coordinate a data-path upgrade only
    /// while both identities are current members. This does not grant the
    /// control ALPN general member-protocol access: callers must still verify
    /// the IP path and close the control carrier before releasing business.
    pub fn allows_member_path_upgrade(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> bool {
        let state = self.state.lock().expect("admission policy lock");
        state
            .sessions
            .get(&connection.stable_id())
            .is_some_and(|session| {
                session.peer == *connection.remote_id().as_bytes()
                    && matches!(
                        session.scope,
                        ProtocolScope::Bootstrap | ProtocolScope::Member
                    )
                    && session.valid(&state.policy)
                    && state.policy.members.contains(&session.peer)
                    && state.policy.members.contains(&state.policy.local_id)
            })
    }

    /// An opaque learning scope derives from this exact proved connection and
    /// current member view. Candidate claims never supply identity or epochs.
    pub(crate) fn nat_learning_scope(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Option<LearningScope> {
        self.learning_scope(connection, false)
    }

    pub(crate) fn member_learning_scope(&self, connection: &Connection) -> Option<LearningScope> {
        self.learning_scope(connection, true)
    }

    fn learning_scope(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        member_only: bool,
    ) -> Option<LearningScope> {
        let state = self.state.lock().expect("admission policy lock");
        let session = state.sessions.get(&connection.stable_id())?;
        if session.peer != *connection.remote_id().as_bytes()
            || (member_only && session.scope != ProtocolScope::Member)
            || !matches!(
                session.scope,
                ProtocolScope::Bootstrap | ProtocolScope::Member
            )
            || !session.valid(&state.policy)
            || !state.policy.members.contains(&session.peer)
            || !state.policy.members.contains(&state.policy.local_id)
        {
            return None;
        }
        let proof = session.proof.as_ref()?;
        Some(LearningScope {
            local: state.policy.local_id,
            remote: session.peer,
            network: *proof.scope().network_id(),
            secret_generation: proof.scope().secret_generation(),
            credential: *proof.credential_fingerprint(),
            authorization_epoch: state.policy.authorization_epoch,
            protocol: ProbeProtocol::Udp,
        })
    }

    pub(crate) fn with_direct_candidates<T>(
        &self,
        connection: &impl AuthenticatedControl,
        update: impl FnOnce(&mut crate::nat_direct::CandidateProgress) -> T,
    ) -> Option<T> {
        let mut state = self.state.lock().expect("admission policy lock");
        let session = state.sessions.get_mut(&connection.stable_id())?;
        Some(update(&mut session.direct_candidates))
    }

    /// Borrow the exact connection's completed SCRAM fact for a restricted
    /// history handler. It cannot be transferred to another connection, and a
    /// policy change removes the fact and closes its session.
    pub fn proof_for(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Option<Arc<BootstrapProof>> {
        let state = self.state.lock().expect("admission policy lock");
        let session = state.sessions.get(&connection.stable_id())?;
        (session.peer == *connection.remote_id().as_bytes() && session.valid(&state.policy))
            .then(|| session.proof.as_ref().cloned())
            .flatten()
    }

    /// Secret-free observation of the actual SDK source for an owned RTC fault.
    #[cfg(feature = "rtc-probe")]
    pub fn qualification_fixture(&self) -> serde_json::Value {
        let state = self.state.lock().expect("admission policy lock");
        serde_json::json!({
            "revision":self.path_revision.load(Ordering::Acquire),
            "authorizationEpoch":state.policy.authorization_epoch,
            "secretGeneration":state.policy.scope.secret_generation(),
            "memberCount":state.policy.members.len(),"removedCount":state.policy.removed.len(),
            "sessions":state.sessions.len(),
        })
    }

    pub(crate) fn allowed_data_carriers(&self) -> Vec<u64> {
        self.state
            .lock()
            .expect("admission policy lock")
            .allowed_data_custom_ids
            .iter()
            .copied()
            .collect()
    }
    pub(crate) fn publish_business(&self, connection: &Connection) {
        let mut state = self.state.lock().expect("admission policy lock");
        let policy = state.policy.clone();
        if let Some(session) = state.sessions.get_mut(&connection.stable_id())
            && session.peer == *connection.remote_id().as_bytes()
            && session.scope == ProtocolScope::Member
            && session.valid(&policy)
        {
            session.business = Some(connection.weak_handle());
        }
    }

    pub(crate) async fn authenticate(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<ProtocolScope, ()> {
        self.authenticate_inner(connection, false)
            .await
            .map_err(|_| ())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn authenticate_fusion_member(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> io::Result<()> {
        // The fusion endpoint supplies the bilateral stage on its qualified
        // candidates. All other protocols keep the existing exchange below.
        match self
            .authenticate_inner(connection, true)
            .await
            .map_err(io::Error::from)?
        {
            ProtocolScope::Member => Ok(()),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    async fn authenticate_inner(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        defer_stage: bool,
    ) -> Result<ProtocolScope, ErrorKind> {
        let peer = *connection.remote_id().as_bytes();
        let (protocol, policy, allowed_data_custom_ids) = {
            let state = self.state.lock().expect("admission policy lock");
            if state
                .lifecycle_protocols
                .as_ref()
                .is_some_and(|set| !set.contains(connection.alpn()))
            {
                return Err(ErrorKind::InvalidInput);
            }
            let Some(protocol) = state.protocols.get(connection.alpn()).copied() else {
                return Err(ErrorKind::InvalidInput);
            };
            (
                protocol,
                state.policy.clone(),
                state.allowed_data_custom_ids.clone(),
            )
        };

        if protocol != ProtocolScope::AdmissionRequest && policy.removed.contains(&peer) {
            return Err(ErrorKind::PermissionDenied);
        }
        if connection.alpn() == crate::device_protocol::DEPARTURE_ALPN
            && !policy.departure_contact_allowed(&peer, connection.side().is_client())
        {
            return Err(ErrorKind::PermissionDenied);
        }
        if connection.alpn() == crate::device_protocol::REMOVAL_ALPN
            && !policy.removal_contact_allowed(&peer, connection.side().is_client())
        {
            return Err(ErrorKind::PermissionDenied);
        }
        // An unregistered custom carrier cannot start a member protocol.
        if protocol == ProtocolScope::Member
            && connection.paths().iter().any(|path| {
                matches!(path.remote_addr(), iroh_base::TransportAddr::Custom(custom)
                    if !self.member_carrier_allowed(custom.id(), &allowed_data_custom_ids))
            })
        {
            return Err(ErrorKind::NotConnected);
        }
        let proof = match protocol {
            ProtocolScope::Member if policy.service_guest(connection.alpn(), &peer) => None,
            ProtocolScope::AdmissionRequest | ProtocolScope::GenesisRecovery => None,
            ProtocolScope::Bootstrap | ProtocolScope::Member | ProtocolScope::Rotation => {
                // A fresh rotation TLS connection chooses one generation before
                // the one permitted SCRAM attempt. This never repeats SASL on
                // an existing session or promotes a staged proof to business.
                let selected = if protocol == ProtocolScope::Rotation {
                    let generation = crate::admission_rotation_wire::negotiate_generation(
                        connection,
                        policy.scope.secret_generation(),
                    )
                    .await
                    .map_err(|_| ErrorKind::InvalidInput)?;
                    if generation == policy.scope.secret_generation() {
                        policy
                            .secret
                            .clone()
                            .map(|secret| (policy.scope.clone(), secret))
                    } else {
                        policy
                            .staged
                            .clone()
                            .filter(|(scope, _)| scope.secret_generation() == generation)
                    }
                } else {
                    policy
                        .secret
                        .clone()
                        .map(|secret| (policy.scope.clone(), secret))
                };
                let Some((scope, secret)) = selected else {
                    return Err(if protocol == ProtocolScope::Rotation {
                        ErrorKind::InvalidInput
                    } else {
                        ErrorKind::PermissionDenied
                    });
                };
                let result = if defer_stage {
                    crate::admission_proof::prove_fusion_member(connection, &scope, &secret).await
                } else if connection.side().is_client() {
                    crate::admission_proof::prove_client(connection, &scope, &secret)
                        .await
                        .map_err(ProofFailure::from)
                } else {
                    crate::admission_proof::prove_server(connection, &scope, &secret)
                        .await
                        .map_err(ProofFailure::from)
                };
                let proof = result.map_err(ProofFailure::admission_kind)?;
                Some(Arc::new(proof))
            }
        };
        {
            let state = self.state.lock().expect("admission policy lock");
            if (protocol != ProtocolScope::AdmissionRequest && state.policy.removed.contains(&peer))
                || (matches!(protocol, ProtocolScope::Member | ProtocolScope::Rotation)
                    && !state.policy.service_guest(connection.alpn(), &peer)
                    && (!state.policy.members.contains(&peer)
                        || !state.policy.members.contains(&state.policy.local_id)))
            {
                return Err(ErrorKind::PermissionDenied);
            }
        }
        let coordinated_request = self.request_coordinator
            && protocol == ProtocolScope::AdmissionRequest
            && crate::connection_coordinator::SessionPurpose::from_alpn(connection.alpn())
                == Some(crate::connection_coordinator::SessionPurpose::AdmissionRequest);
        let agreed = defer_stage || coordinated_request || agree_on_stage(connection).await;

        if !agreed {
            return Err(ErrorKind::InvalidInput);
        }
        let weak = connection.revocation_handle();
        let closed = weak.closed();
        let marker = Arc::new(());
        {
            let mut state = self.state.lock().expect("admission policy lock");
            let current = state.policy.clone();
            state.sessions.retain(|_, session| session.valid(&current));
            if state
                .lifecycle_protocols
                .as_ref()
                .is_some_and(|set| !set.contains(connection.alpn()))
                || state.protocols.get(connection.alpn()) != Some(&protocol)
            {
                return Err(ErrorKind::InvalidInput);
            }
            if state.sessions.len() >= MAX_SESSIONS
                || state.sessions.contains_key(&connection.stable_id())
            {
                return Err(ErrorKind::WouldBlock);
            }
            if protocol == ProtocolScope::Member
                && connection.paths().iter().any(|path| {
                    matches!(path.remote_addr(), iroh_base::TransportAddr::Custom(custom)
                    if !self.member_carrier_allowed(custom.id(), &state.allowed_data_custom_ids))
                })
            {
                return Err(ErrorKind::NotConnected);
            }
            let session = Session {
                connection: weak,
                business: None,
                marker: marker.clone(),
                peer,
                scope: protocol,
                alpn: connection.alpn().to_vec(),
                proof,
                client: connection.side().is_client(),
                direct_candidates: Default::default(),
            };
            if !session.valid(&state.policy) {
                return Err(if session.connection.is_open() {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::ConnectionAborted
                });
            }
            state.sessions.insert(connection.stable_id(), session);
        }
        let state = Arc::downgrade(&self.state);
        let id = connection.stable_id();
        tokio::spawn(async move {
            let _ = closed.await;
            if let Some(state) = state.upgrade()
                && let Ok(mut state) = state.lock()
                && state
                    .sessions
                    .get(&id)
                    .is_some_and(|session| Arc::ptr_eq(&session.marker, &marker))
            {
                state.sessions.remove(&id);
            }
        });

        Ok(protocol)
    }
}

/// Both authenticated sides must agree that the exact connection reached the
/// requested stage. Without this second stream, a dialing side with stale
/// membership could receive a normal handle just before the server rejects it.
async fn agree_on_stage(connection: &(impl AuthenticatedControl + ?Sized)) -> bool {
    tokio::time::timeout(
        crate::connection_budget::remaining(connection.caller_deadline()),
        async {
            let exchange = if connection.side().is_client() {
                connection.open_control_exchange().await.ok()?
            } else {
                connection.accept_control_exchange().await.ok()?
            };
            let format = ControlMessageFormat::Fixed { length: 1 };
            exchange.send_message(format, b"\x01").await.ok()?;
            exchange.finish_send().await.ok()?;
            let result = exchange.recv_message(format).await.ok()?;
            (result == [1]).then_some(())
        },
    )
    .await
    .ok()
    .flatten()
    .is_some()
}

impl AdmissionGate {
    pub(crate) async fn admit_member_control(
        &self,
        connection: &iroh::endpoint::ControlConnection,
        permits: impl Fn(&iroh::TransportAddr) -> bool + Send + Sync,
    ) -> std::io::Result<iroh::endpoint::AdmissionOutcome> {
        let rejected = || {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "member admission changed",
            )
        };
        let qualification = self.path_qualification(connection).ok_or_else(rejected)?;
        let permit = loop {
            if !qualification.is_current() || !self.allows(connection, ProtocolScope::Member) {
                return Err(rejected());
            }
            match connection
                .qualify_permitted_data_path(self.allowed_data_carriers(), &permits)
                .await
            {
                Ok(permit) => break permit,
                // Stay inside the original bounded attempt and recheck the
                // same admission revision before probing a replacement.
                Err(error) if error.is_retired() => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let gate = self.clone();
        // The existing bilateral authentication/stage wire remains unchanged.
        let confirmation = iroh::endpoint::ControlConfirmation::with_control(move |control| {
            Box::pin(async move {
                if qualification.is_current() && gate.allows(control, ProtocolScope::Member) {
                    Ok(())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "member admission changed",
                    ))
                }
            })
        });
        Ok(iroh::endpoint::AdmissionOutcome::AcceptWithConfirmation {
            permit,
            confirmation,
        })
    }

    pub(crate) fn authenticated_control_current(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> bool {
        [
            ProtocolScope::AdmissionRequest,
            ProtocolScope::Bootstrap,
            ProtocolScope::GenesisRecovery,
            ProtocolScope::Member,
            ProtocolScope::Rotation,
        ]
        .into_iter()
        .any(|scope| self.allows(connection, scope))
    }
}
impl iroh::endpoint::EndpointAdmission for AdmissionGate {
    async fn admit(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> std::io::Result<iroh::endpoint::AdmissionOutcome> {
        let scope = self.authenticate(connection).await.map_err(|()| {
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "admission rejected")
        })?;
        if scope == ProtocolScope::Member {
            return self.admit_member_control(connection, |_| true).await;
        }
        let gate = self.clone();
        Ok(
            iroh::endpoint::AdmissionOutcome::ControlOnlyWithConfirmation(
                iroh::endpoint::ControlConfirmation::with_control(move |control| {
                    Box::pin(async move {
                        if gate.allows(control, scope) {
                            Ok(())
                        } else {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "control admission changed",
                            ))
                        }
                    })
                }),
            ),
        )
    }
    fn is_current(&self, connection: &iroh::endpoint::ControlConnection) -> bool {
        self.authenticated_control_current(connection)
    }
    fn business_released(&self, connection: &Connection) {
        self.publish_business(connection);
    }
}

impl AdmissionGate {
    pub(crate) fn before_connect(
        &self,
        remote_addr: &iroh::EndpointAddr,
        alpn: &[u8],
    ) -> BeforeConnectOutcome {
        let state = self.state.lock().expect("admission policy lock");
        if state
            .lifecycle_protocols
            .as_ref()
            .is_some_and(|set| !set.contains(alpn))
            || !state.protocols.contains_key(alpn)
            || (state.protocols.get(alpn) != Some(&ProtocolScope::AdmissionRequest)
                && state.policy.removed.contains(remote_addr.id.as_bytes()))
        {
            BeforeConnectOutcome::Reject
        } else {
            BeforeConnectOutcome::Accept
        }
    }
}

//! Authoring and verification of original signed management records.
//!
//! The root key is an authority identity, never a device. An authenticated
//! p2panda header carries a group action and causal dependencies. Receipt and
//! replay check the same log and policy against the signed causal predecessor.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
};

use p2panda_auth::group::resolver::StrongRemove;
use p2panda_auth::group::{
    CheckedGroupCrdtError, GroupAction, GroupCrdt, GroupCrdtError, GroupCrdtState, GroupMember,
    PreparedGroupOperation,
};
use p2panda_auth::traits::Resolver as _;
use p2panda_auth::{Access, GroupsExtensionArgs, GroupsOperation};
use p2panda_core::{
    Body, Hash, Header, HeaderError, Operation, OperationError, SigningKey, VerifyingKey,
    validate_operation,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod record;
pub use crate::management_record::ManagementRecord;
#[cfg(any(test, feature = "miocube-test-hooks"))]
pub use record::fixtures;
pub use record::{RecoveryOffer, VerifiedOriginal};

type Resolver = StrongRemove<VerifyingKey, Hash, GroupsOperation, ()>;
type Crdt = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), Resolver>;
type State = GroupCrdtState<VerifyingKey, Hash, GroupsOperation, ()>;
type CrdtError = GroupCrdtError<VerifyingKey, Hash, GroupsOperation, (), Resolver>;
type CheckedCrdtError = CheckedGroupCrdtError<VerifyingKey, Hash, GroupsOperation, (), Resolver>;

/// The trusted, immutable identity of one network and its one canonical Create.
/// It must be obtained from a trusted invitation or previously verified state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NetworkAnchor {
    pub root: VerifyingKey,
    pub genesis: Hash,
}

/// In-memory, single-use signing consent for one exact operation. Peers still
/// require the resulting root signature.
pub struct GenesisConfirmation {
    network: NetworkAnchor,
    operation: Hash,
    author: SigningKey,
}

impl GenesisConfirmation {
    pub fn new(network: NetworkAnchor, operation: Hash, author: SigningKey) -> Option<Self> {
        (author.verifying_key() == network.root).then_some(Self {
            network,
            operation,
            author,
        })
    }

    pub fn matches(&self, network: NetworkAnchor, operation: Hash) -> bool {
        self.network == network && self.operation == operation
    }

    /// Even a mismatched attempt spends the confirmation.
    pub fn consume(self, network: NetworkAnchor, operation: Hash) -> Option<SigningKey> {
        self.matches(network, operation).then_some(self.author)
    }
}

impl From<NetworkAnchor> for miocube_types::NetworkId {
    fn from(anchor: NetworkAnchor) -> Self {
        Self {
            root: miocube_types::VerifyingKeyId::from_bytes(*anchor.root.as_bytes()),
            genesis: miocube_types::DigestId::from_bytes(*anchor.genesis.as_bytes()),
        }
    }
}

impl TryFrom<miocube_types::NetworkId> for NetworkAnchor {
    type Error = p2panda_core::IdentityError;

    fn try_from(id: miocube_types::NetworkId) -> Result<Self, Self::Error> {
        Ok(Self {
            root: VerifyingKey::from_bytes(id.root.as_bytes())?,
            genesis: Hash::from_bytes(*id.genesis.as_bytes()),
        })
    }
}

/// Signed p2panda header extension. A fresh log id lets a device restored
/// from the same root key start its own `(author, log_id)` sequence at zero.
/// ManagementRecord selects an unused id against the verified author logs.
/// Receipt also accepts valid continuations of existing logs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagementExtension {
    pub version: u8,
    pub log_id: [u8; 16],
    pub group: GroupsExtensionArgs,
}

/// Canonical digest chunks keep wide service frontiers within CBOR array bounds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceFrontierCutoff(Vec<Vec<Hash>>);

impl ServiceFrontierCutoff {
    pub fn from_heads(heads: impl IntoIterator<Item = Hash>) -> Option<Self> {
        let heads: Vec<_> = heads
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        (heads.len() <= crate::service_policy::MAX_RECORDS)
            .then(|| Self(heads.chunks(256).map(<[Hash]>::to_vec).collect()))
    }
    pub fn heads(&self) -> impl Iterator<Item = Hash> + '_ {
        self.0.iter().flatten().copied()
    }
    pub(crate) fn valid(&self) -> bool {
        self.0.len() <= crate::service_policy::MAX_RECORDS / 256
            && self.0.iter().enumerate().all(|(i, c)| {
                !c.is_empty() && c.len() <= 256 && (i + 1 == self.0.len() || c.len() == 256)
            })
            && self.heads().zip(self.heads().skip(1)).all(|(a, b)| a < b)
    }
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid signed p2panda header: {0}")]
    Header(#[from] HeaderError),
    #[error("wrong network or management record version")]
    InvalidEnvelope,
    #[error("signed management record requires a body that has not arrived")]
    IncompleteBody,
    #[error("invalid management operation: {0}")]
    Operation(#[from] OperationError),
    #[error("the operation depends on unavailable history")]
    MissingHistory,
    #[error("author log sequence or backlink is invalid")]
    InvalidLog,
    #[error("author log predecessor is absent from the causal dependencies")]
    InvalidCausality,
    #[error("group authorization failed: {0}")]
    Group(#[from] CrdtError),
    #[error("application policy rejected operation {0}")]
    PolicyRejected(Hash),
}

impl From<CheckedCrdtError> for AuthError {
    fn from(error: CheckedCrdtError) -> Self {
        match error {
            CheckedGroupCrdtError::Group(error) => Self::Group(error),
            CheckedGroupCrdtError::PolicyRejected(id) => Self::PolicyRejected(id),
        }
    }
}

/// Only a definitive rejection may retire a complete original. A pending
/// record must be retried after its signed predecessors have been applied.
pub enum RecordDecision {
    Prepared(PreparedManagementRecord),
    Pending,
    Rejected(AuthError),
}

/// Verification or evaluation failed without a decision about the record.
#[derive(Debug, Error)]
#[error(transparent)]
pub struct AuthFault(AuthError);

impl From<AuthFault> for AuthError {
    fn from(fault: AuthFault) -> Self {
        fault.0
    }
}

impl RecordDecision {
    fn classify(error: AuthError) -> Result<Self, AuthFault> {
        match error {
            AuthError::MissingHistory => Ok(Self::Pending),
            AuthError::InvalidLog
            | AuthError::InvalidCausality
            | AuthError::PolicyRejected(_)
            | AuthError::Group(
                CrdtError::DuplicateOperation(..)
                | CrdtError::GroupCycle(..)
                | CrdtError::StateChangeError(..)
                | CrdtError::ManagerGroupsNotAllowed(_),
            ) => Ok(Self::Rejected(error)),
            // StrongRemove can also report missing internal states through
            // the resolver. Neither failure proves the original invalid.
            AuthError::Group(CrdtError::Inner(_) | CrdtError::Resolver(_))
            | AuthError::Header(_)
            | AuthError::InvalidEnvelope
            | AuthError::IncompleteBody
            | AuthError::Operation(_) => Err(AuthFault(error)),
        }
    }
}

/// A device in the effective view, never the virtual genesis author.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveMember {
    pub id: VerifyingKey,
    pub administrator: bool,
}

/// Verification graph shared by live receipt and durable replay.
#[derive(Clone)]
pub struct ManagementAuth {
    anchor: NetworkAnchor,
    state: State,
    devices: OnceLock<HashMap<VerifyingKey, Access>>,
    revision: Hash,
    observed: HashSet<VerifyingKey>,
    log_heads: HashMap<(VerifyingKey, [u8; 16]), (u32, Hash)>,
    headers: Arc<Vec<Vec<u8>>>,
    demotion_cutoffs: std::collections::BTreeMap<Hash, (VerifyingKey, ServiceFrontierCutoff)>,
    verified_headers: HashMap<Hash, Arc<Header<ManagementExtension>>>,
}

pub struct PreparedManagementRecord {
    change: PreparedGroupOperation<VerifyingKey, Hash, GroupsOperation, ()>,
    header: Arc<Header<ManagementExtension>>,
    bytes: Vec<u8>,
}
impl PreparedManagementRecord {
    pub fn member_view_bytes(
        &self,
        anchor: NetworkAnchor,
    ) -> Result<Vec<u8>, p2panda_core::cbor::EncodeError> {
        let mut members = self.change.members(anchor.root);
        members.sort_by_key(|(id, _)| *id.as_bytes());
        p2panda_core::cbor::encode_cbor(&members)
    }
}

pub(crate) fn history_seed(anchor: NetworkAnchor) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"miocube/applied-history/v1\0");
    hasher.update(anchor.root.as_bytes());
    hasher.update(anchor.genesis.as_bytes());
    Hash::from_bytes(*hasher.finalize().as_bytes())
}

pub(crate) fn history_step(previous: Hash, id: Hash) -> Hash {
    let mut pair = [0; 64];
    pair[..32].copy_from_slice(previous.as_bytes());
    pair[32..].copy_from_slice(id.as_bytes());
    Hash::digest(&pair)
}

impl ManagementAuth {
    pub fn new(anchor: NetworkAnchor) -> Self {
        Self {
            anchor,
            state: Crdt::init(),
            devices: OnceLock::new(),
            revision: history_seed(anchor),
            observed: HashSet::new(),
            log_heads: HashMap::new(),
            headers: Arc::default(),
            verified_headers: HashMap::new(),
            demotion_cutoffs: Default::default(),
        }
    }

    /// Verify and apply one raw signed header. `Header::decode` verifies the
    /// Ed25519 signature; the action and dependencies are inside that signature.
    /// Failed operations leave this view and its retained history untouched.
    pub fn accept(&mut self, bytes: &[u8]) -> Result<Hash, AuthError> {
        self.accept_record(bytes, None)
    }

    /// Require a complete signed operation before it can enter the graph.
    /// A header claiming a non-empty body is never accepted without its bytes.
    pub fn accept_record(&mut self, bytes: &[u8], body: Option<&[u8]>) -> Result<Hash, AuthError> {
        let header = decode_complete(bytes, body, self.anchor)?;
        self.accept_decoded_record(bytes, header)
    }

    /// The caller has checked this exact complete record with decode_complete
    /// or ManagementRecord::verify_complete. Domain checks remain centralized.
    pub(crate) fn accept_decoded_record(
        &mut self,
        bytes: &[u8],
        header: Header<ManagementExtension>,
    ) -> Result<Hash, AuthError> {
        let operation = self.checked_operation(&header)?;
        let anchor = self.anchor;
        Crdt::process_checked_mut(&mut self.state, &operation, |causal, op| {
            policy(anchor, causal, op)
        })?;
        Ok(self.retain_record(Arc::new(header), bytes.to_vec()))
    }

    fn checked_operation(
        &self,
        header: &Header<ManagementExtension>,
    ) -> Result<GroupsOperation, AuthError> {
        let extension = &header.extensions;

        // Receipt alone satisfies neither the causal graph nor the author log.
        // Check both before declaring a sequence or backlink permanently invalid.
        if extension
            .group
            .dependencies
            .iter()
            .chain(header.backlink.iter())
            .any(|id| !self.contains_operation(*id))
        {
            return Err(AuthError::MissingHistory);
        }
        if matches!(extension.group.action, GroupAction::Demote { .. }) {
            ManagementExtension::service_cutoff(&header.encode())?;
        }
        let operation = GroupsOperation {
            id: header.hash(),
            author: header.verifying_key,
            dependencies: extension.group.dependencies.clone(),
            group_id: extension.group.group_id,
            action: extension.group.action.clone(),
        };
        let log_key = (header.verifying_key, extension.log_id);
        match self.log_heads.get(&log_key) {
            None if header.seq_num == 0 && header.backlink.is_none() => {}
            Some((seq, hash))
                if seq.checked_add(1) == Some(header.seq_num) && header.backlink == Some(*hash) =>
            {
                if !has_ancestor(*hash, &operation.dependencies, &self.state) {
                    return Err(AuthError::InvalidCausality);
                }
            }
            _ => return Err(AuthError::InvalidLog),
        }

        Ok(operation)
    }

    /// Evaluate an original without publishing any changes. Apply a prepared
    /// record only against this unchanged view, after any durable commit.
    pub fn evaluate_ready(
        &self,
        bytes: &[u8],
        body: Option<&[u8]>,
    ) -> Result<RecordDecision, AuthFault> {
        let header = decode_complete(bytes, body, self.anchor).map_err(AuthFault)?;
        self.evaluate_decoded(bytes, header)
    }

    pub(crate) fn evaluate_decoded(
        &self,
        bytes: &[u8],
        header: Header<ManagementExtension>,
    ) -> Result<RecordDecision, AuthFault> {
        match self.prepare_decoded_record(bytes, header) {
            Ok(record) => Ok(RecordDecision::Prepared(record)),
            Err(error) => RecordDecision::classify(error),
        }
    }

    /// The caller has already verified these exact bytes and body with
    /// `decode_complete` for this network.
    pub fn prepare_decoded_record(
        &self,
        bytes: &[u8],
        header: Header<ManagementExtension>,
    ) -> Result<PreparedManagementRecord, AuthError> {
        let operation = self.checked_operation(&header)?;
        let anchor = self.anchor;
        let change = Crdt::prepare_checked(&self.state, &operation, |causal, op| {
            policy(anchor, causal, op)
        })?;
        Ok(PreparedManagementRecord {
            change,
            header: Arc::new(header),
            bytes: bytes.to_vec(),
        })
    }

    pub fn apply_prepared(&mut self, record: PreparedManagementRecord) -> Hash {
        Crdt::apply_prepared(&mut self.state, record.change);
        self.retain_record(record.header, record.bytes)
    }

    fn retain_record(&mut self, header: Arc<Header<ManagementExtension>>, bytes: Vec<u8>) -> Hash {
        let id = header.hash();
        if let GroupAction::Demote {
            member: GroupMember::Individual(target),
            ..
        } = &header.extensions.group.action
            && let Ok(Some(cutoff)) = ManagementExtension::service_cutoff(&bytes)
        {
            self.demotion_cutoffs.insert(id, (*target, cutoff));
        }
        self.devices.take();
        self.revision = history_step(self.revision, id);
        let mut observe = |member: &GroupMember<VerifyingKey>| {
            if let GroupMember::Individual(node) = member {
                self.observed.insert(*node);
            }
        };
        match &header.extensions.group.action {
            GroupAction::Create { initial_members } => {
                for (member, _) in initial_members {
                    observe(member);
                }
            }
            GroupAction::Add { member, .. }
            | GroupAction::Remove { member }
            | GroupAction::Promote { member, .. }
            | GroupAction::Demote { member, .. } => observe(member),
        }
        self.log_heads.insert(
            (header.verifying_key, header.extensions.log_id),
            (header.seq_num, id),
        );
        Arc::make_mut(&mut self.headers).push(bytes);
        self.verified_headers.insert(id, header);
        id
    }

    /// Reuse the immutable typed header only after this complete record passed
    /// signature, body, causal-log and authorization validation.
    pub fn header_by_hash(&self, id: Hash) -> Option<Arc<Header<ManagementExtension>>> {
        self.verified_headers.get(&id).cloned()
    }

    /// Replays raw signed history through precisely the same verifier as receipt.
    pub fn replay(anchor: NetworkAnchor, headers: &[Vec<u8>]) -> Result<Self, AuthError> {
        let mut auth = Self::new(anchor);
        for header in headers {
            auth.accept(header)?;
        }
        Ok(auth)
    }

    pub fn replay_records(
        anchor: NetworkAnchor,
        records: &[(Vec<u8>, Option<Vec<u8>>)],
    ) -> Result<Self, AuthError> {
        let mut auth = Self::new(anchor);
        auth.replay_page(records)?;
        Ok(auth)
    }

    /// Append ordered originals to a private, unpublished replay. On any
    /// error discard the replay: earlier records in this page may be applied.
    pub fn replay_page(&mut self, records: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<(), AuthError> {
        for (header, body) in records {
            self.accept_record(header, body.as_deref())?;
        }
        Ok(())
    }

    /// The signed originals rebuild the causal graph. Persist exactly the
    /// member and role projection checked against that replay on open.
    pub fn member_view_bytes(&self) -> Result<Vec<u8>, p2panda_core::cbor::EncodeError> {
        let mut members = self.state.members(self.anchor.root);
        members.sort_by_key(|(id, _)| *id.as_bytes());
        p2panda_core::cbor::encode_cbor(&members)
    }

    /// Order-sensitive commitment to the anchor and complete verified
    /// originals. Signed header IDs already bind the body hash and length.
    pub fn revision(&self) -> Hash {
        self.revision
    }

    pub fn headers(&self) -> &[Vec<u8>] {
        &self.headers
    }

    /// Effective device membership; excludes the root's virtual Manage entry.
    pub fn nodes(&self) -> Vec<(VerifyingKey, Access)> {
        self.devices_in(&self.state).collect()
    }

    fn devices_in(&self, state: &State) -> impl Iterator<Item = (VerifyingKey, Access)> {
        state
            .members(self.anchor.root)
            .into_iter()
            .filter(move |(id, _)| *id != self.anchor.root)
    }

    pub fn effective_members(&self) -> impl Iterator<Item = EffectiveMember> {
        self.effective_members_in(&self.state)
    }

    fn effective_members_in(&self, state: &State) -> impl Iterator<Item = EffectiveMember> {
        self.devices_in(state).map(|(id, access)| EffectiveMember {
            id,
            administrator: access == Access::manage(),
        })
    }

    /// Current daily role only. Genesis actions require the root signature
    /// and are always checked against their own causal predecessor in policy.
    pub fn is_daily_administrator(&self, target: VerifyingKey) -> bool {
        self.target_access(target) == Some(Access::manage())
    }

    /// The verified membership at signed causal heads. Service records use
    /// this same graph rather than trusting a sender's role or current UI.
    pub fn nodes_at(
        &self,
        dependencies: &[Hash],
    ) -> Result<Vec<(VerifyingKey, Access)>, AuthError> {
        let state = self.causal_state(dependencies)?;
        Ok(self.devices_in(&state).collect())
    }

    fn causal_state(&self, dependencies: &[Hash]) -> Result<Cow<'_, State>, AuthError> {
        if dependencies.is_empty() || dependencies.iter().any(|id| !self.contains_operation(*id)) {
            return Err(AuthError::MissingHistory);
        }
        if dependencies.iter().copied().collect::<HashSet<_>>()
            == self.state.inner.heads_for_groups(&[self.anchor.root])
        {
            return Ok(Cow::Borrowed(&self.state));
        }
        // StrongRemove can rebuild stored historical states after a later
        // concurrent correction. Validate the originally signed predecessor
        // on its pruned graph, as process_checked does for management actions.
        let mut ancestors = HashSet::new();
        let mut pending = dependencies.to_vec();
        while let Some(id) = pending.pop() {
            if ancestors.insert(id) {
                pending.extend(
                    self.state
                        .inner
                        .operations
                        .get(&id)
                        .ok_or(AuthError::MissingHistory)?
                        .dependencies
                        .iter()
                        .copied(),
                );
            }
        }
        let mut state = self.state.clone();
        for id in self
            .state
            .inner
            .operations
            .keys()
            .filter(|id| !ancestors.contains(id))
        {
            state.inner.graph.remove_node(*id);
        }
        state
            .inner
            .operations
            .retain(|id, _| ancestors.contains(id));
        state.inner.states.retain(|id, _| ancestors.contains(id));
        state.inner = Resolver::process(state.inner).map_err(|_| AuthError::MissingHistory)?;
        Ok(Cow::Owned(state))
    }

    /// Every dependency of a service predecessor must remain in the signed
    /// management view of its successor.
    pub(crate) fn covers(&self, heads: &[Hash], required: &[Hash]) -> bool {
        required
            .iter()
            .all(|id| has_ancestor(*id, heads, &self.state))
    }

    pub fn authorization_origin_at(
        &self,
        target: VerifyingKey,
        dependencies: &[Hash],
        administrator: bool,
    ) -> Option<Hash> {
        if target == self.anchor.root {
            return None;
        }
        let state = self.causal_state(dependencies).ok()?;
        if !self
            .effective_members_in(&state)
            .any(|member| member.id == target && (!administrator || member.administrator))
        {
            return None;
        }
        // causal_state returns the graph at exactly these signed heads. All
        // operations in that graph are in scope. Collect the target's actual
        // losses once, including concurrent ones that can invalidate a grant.
        let losses: Vec<_> = state
            .inner
            .operations
            .values()
            .filter(|op| {
                !state.inner.ignore.contains(&op.id)
                    && loses_access(&op.action, target, administrator)
            })
            .map(|op| op.id)
            .collect();
        state
            .inner
            .operations
            .values()
            .filter(|grant| {
                !state.inner.ignore.contains(&grant.id)
                    && grants_access(&grant.action, target, administrator)
                    && losses
                        .iter()
                        .all(|loss| has_ancestor(*loss, &grant.dependencies, &state))
            })
            .map(|grant| grant.id)
            .min_by_key(|id| *id.as_bytes())
    }

    /// A previously recorded identity absent from the current member view.
    /// Unknown identities remain eligible for restricted bootstrap proof;
    /// known removed identities are rejected before requesting history.
    pub fn known_removed(&self, target: VerifyingKey) -> bool {
        self.observed.contains(&target) && self.target_access(target).is_none()
    }

    /// Device identities present in verified history but absent from the
    /// current authorization view. A later valid re-add removes the identity
    /// from this list.
    pub fn removed_nodes(&self) -> Vec<VerifyingKey> {
        let mut removed: Vec<_> = self
            .observed
            .iter()
            .copied()
            .filter(|&node| node != self.anchor.root && self.target_access(node).is_none())
            .collect();
        removed.sort_unstable();
        removed
    }

    pub fn contains_operation(&self, id: Hash) -> bool {
        self.state.inner.operations.contains_key(&id)
    }

    pub fn filtered_operation(&self, id: Hash) -> bool {
        self.state.inner.ignore.contains(&id)
    }

    pub(crate) fn removal_applies_to(
        &self,
        decision: Hash,
        grant: Hash,
        target: VerifyingKey,
    ) -> bool {
        let Some(grant) = self.state.inner.operations.get(&grant) else {
            return false;
        };
        grants_membership(&grant.action, target)
            && !self.filtered_operation(decision)
            && self.state.inner.operations.get(&decision).is_some_and(|operation| {
                matches!(operation.action, GroupAction::Remove { member: GroupMember::Individual(node) } if node == target)
            })
            && !has_ancestor(decision, &grant.dependencies, &self.state)
    }

    pub fn removal_decision(&self, grant: Hash, target: VerifyingKey) -> Option<Hash> {
        if !self.known_removed(target) {
            return None;
        }
        self.headers
            .iter()
            .rev()
            .map(Hash::digest)
            .find(|decision| self.removal_applies_to(*decision, grant, target))
    }

    /// A reusable admission result must refer to this identity's still-valid
    /// membership episode. Current membership alone would let an old result
    /// resume after a valid removal and a later, separately authorized rejoin.
    /// Filtered removals remain corrections rather than permanent tombstones.
    pub fn membership_authorization_valid(&self, id: Hash, target: VerifyingKey) -> bool {
        if self.target_access(target).is_none() || self.filtered_operation(id) {
            return false;
        }
        let Some(grant) = self.state.inner.operations.get(&id) else {
            return false;
        };
        grants_membership(&grant.action, target) && !self.state.inner.operations.values().any(|operation| {
            !self.filtered_operation(operation.id)
                && matches!(operation.action, GroupAction::Remove { member: GroupMember::Individual(node) } if node == target)
                && has_ancestor(id, &operation.dependencies, &self.state)
        })
    }

    /// Bind precode issuance to a verified administrator authorization episode.
    /// A later or concurrent effective loss of Manage invalidates this origin,
    /// even if another root-signed grant subsequently restores Manage. Losses
    /// already in a new grant's ancestry belong to an earlier episode.
    pub fn administrator_authorization_valid(&self, id: Hash, target: VerifyingKey) -> bool {
        if !self.is_daily_administrator(target) || self.filtered_operation(id) {
            return false;
        }
        let Some(grant) = self.state.inner.operations.get(&id) else {
            return false;
        };
        grants_access(&grant.action, target, true)
            && !self.state.inner.operations.values().any(|operation| {
                !self.filtered_operation(operation.id)
                    && loses_access(&operation.action, target, true)
                    && !has_ancestor(operation.id, &grant.dependencies, &self.state)
            })
    }

    pub(crate) fn service_cutoffs(
        &self,
    ) -> impl Iterator<Item = (VerifyingKey, Hash, &ServiceFrontierCutoff)> {
        self.demotion_cutoffs
            .iter()
            .filter_map(|(id, (actor, cutoff))| {
                if self.filtered_operation(*id) {
                    return None;
                }
                let demotion = self.verified_headers.get(id)?;
                let origin = self.authorization_origin_at(
                    *actor,
                    &demotion.extensions.group.dependencies,
                    true,
                )?;
                Some((*actor, origin, cutoff))
            })
    }

    pub fn administrator_authorization_origin(&self, target: VerifyingKey) -> Option<Hash> {
        self.authorization_origin_at(target, &self.tips(), true)
    }

    /// Current causal heads, including filtered operations retained in the graph.
    pub fn tips(&self) -> Vec<Hash> {
        let mut tips: HashSet<Hash> = self.state.inner.operations.keys().copied().collect();
        for operation in self.state.inner.operations.values() {
            for dependency in &operation.dependencies {
                tips.remove(dependency);
            }
        }
        let mut tips: Vec<_> = tips.into_iter().collect();
        tips.sort_by_key(|id| *id.as_bytes());
        tips
    }

    pub fn has_author_log_id(&self, author: VerifyingKey, log_id: [u8; 16]) -> bool {
        self.log_heads.contains_key(&(author, log_id))
    }
}

pub fn decode_complete(
    bytes: &[u8],
    body: Option<&[u8]>,
    anchor: NetworkAnchor,
) -> Result<Header<ManagementExtension>, AuthError> {
    let header = Header::<ManagementExtension>::decode(bytes)?;
    validate_complete_header(header, body, anchor)
}

/// Check the original body and network after p2panda verified the signature.
/// This is crate-private and receives an immutable typed header, never raw
/// network bytes whose signature has not been checked.
pub(crate) fn validate_complete_header(
    header: Header<ManagementExtension>,
    body: Option<&[u8]>,
    anchor: NetworkAnchor,
) -> Result<Header<ManagementExtension>, AuthError> {
    if header.extensions.version != 1 || header.extensions.group.group_id != anchor.root {
        return Err(AuthError::InvalidEnvelope);
    }
    if header.payload_size > 0 && body.is_none() {
        return Err(AuthError::IncompleteBody);
    }
    let operation = Operation {
        hash: header.hash(),
        header: header.clone(),
        body: body.map(Body::from_bytes),
    };
    validate_operation(&operation)?;
    Ok(header)
}

fn grants_membership(action: &GroupAction<VerifyingKey>, target: VerifyingKey) -> bool {
    grants_access(action, target, false)
}

fn grants_access(
    action: &GroupAction<VerifyingKey>,
    target: VerifyingKey,
    administrator: bool,
) -> bool {
    let target = GroupMember::Individual(target);
    match action {
        GroupAction::Create { initial_members } => {
            initial_members.iter().any(|(member, access)| {
                *member == target && (!administrator || *access == Access::manage())
            })
        }
        GroupAction::Add { member, access } => {
            *member == target && (!administrator || *access == Access::manage())
        }
        GroupAction::Promote { member, access } => {
            administrator && *member == target && *access == Access::manage()
        }
        _ => false,
    }
}

fn loses_access(
    action: &GroupAction<VerifyingKey>,
    target: VerifyingKey,
    administrator: bool,
) -> bool {
    let target = GroupMember::Individual(target);
    match action {
        GroupAction::Remove { member } => *member == target,
        GroupAction::Demote { member, access } => {
            administrator && *member == target && *access != Access::manage()
        }
        _ => false,
    }
}

fn has_ancestor(target: Hash, dependencies: &[Hash], state: &State) -> bool {
    let mut pending = dependencies.to_vec();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == target {
            return true;
        }
        if visited.insert(id) {
            if let Some(operation) = state.inner.operations.get(&id) {
                pending.extend(operation.dependencies.iter().copied());
            }
        }
    }
    false
}

fn policy(
    anchor: NetworkAnchor,
    causal: Option<&p2panda_auth::group::GroupMembersState<GroupMember<VerifyingKey>, ()>>,
    op: &GroupsOperation,
) -> bool {
    if let GroupAction::Create { initial_members } = &op.action {
        return causal.is_none()
            && op.id == anchor.genesis
            && op.author == anchor.root
            && op.dependencies.is_empty()
            && initial_members.len() == 2
            && initial_members.iter().any(|(member, access)| {
                *member == GroupMember::Individual(anchor.root) && *access == Access::manage()
            })
            && initial_members.iter().any(|(member, access)| {
                matches!(member, GroupMember::Individual(id) if *id != anchor.root)
                    && *access == Access::manage()
            });
    }

    let Some(causal) = causal else {
        return false;
    };
    let is_root = op.author == anchor.root;
    match &op.action {
        GroupAction::Add { member, access } => {
            let GroupMember::Individual(target) = member else {
                return false;
            };
            *target != anchor.root
                && (access == &Access::read() || (is_root && access == &Access::manage()))
        }
        GroupAction::Remove { member } => {
            let GroupMember::Individual(target) = member else {
                return false;
            };
            *target != anchor.root
                && (is_root
                    || causal
                        .access_levels()
                        .iter()
                        .any(|(id, access)| *id == *member && *access == Access::read()))
        }
        GroupAction::Promote { member, access } => {
            is_root
                && matches!(member, GroupMember::Individual(id) if *id != anchor.root)
                && *access == Access::manage()
        }
        GroupAction::Demote { member, access } => {
            is_root
                && matches!(member, GroupMember::Individual(id) if *id != anchor.root)
                && *access == Access::read()
        }
        GroupAction::Create { .. } => false,
    }
}

#[cfg(test)]
#[path = "management_auth_tests.rs"]
mod management_auth_tests;

#[cfg(test)]
mod decision_tests {
    use super::*;
    use p2panda_auth::group::GroupCrdtInnerError;

    #[test]
    fn only_a_root_signature_can_prepare_an_appointment_after_genesis() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let candidate = SigningKey::generate().verifying_key();
        let (anchor, original) = fixtures::create(&root, admin.verifying_key(), [1; 16], None);
        let create = original.header;
        let mut predecessor = ManagementAuth::new(anchor);
        predecessor.accept(&create).unwrap();
        let action = crate::management_action::ManagementAction::AppointAdministrator(candidate);
        assert!(ManagementRecord::author(&predecessor, &admin, action, None).is_err());
        let allowed = fixtures::author(&predecessor, &root, action, None, [2; 16], None).header;
        // Deliberately sign outside the authoring API to exercise hostile receipt.
        let denied = Header::<ManagementExtension>::builder()
            .build(
                &admin,
                ManagementExtension {
                    version: 1,
                    log_id: [2; 16],
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        dependencies: vec![anchor.genesis],
                        action: action.group_action(None),
                    },
                },
            )
            .encode();
        let mut auth = ManagementAuth::new(anchor);
        for bytes in [&denied, &allowed] {
            assert!(matches!(
                auth.evaluate_ready(bytes, None),
                Ok(RecordDecision::Pending)
            ));
        }
        auth.accept(&create).unwrap();
        assert!(auth.is_daily_administrator(admin.verifying_key()));
        assert!(!auth.is_daily_administrator(anchor.root));
        assert!(matches!(
            auth.evaluate_ready(&denied, None),
            Ok(RecordDecision::Rejected(AuthError::PolicyRejected(id))) if id == Hash::digest(&denied)
        ));
        let RecordDecision::Prepared(prepared) = auth.evaluate_ready(&allowed, None).unwrap()
        else {
            panic!("root appointment should be ready");
        };
        let preview = prepared.member_view_bytes(anchor).unwrap();
        assert!(!auth.is_daily_administrator(candidate));
        assert_eq!(auth.tips(), vec![anchor.genesis]);
        assert_eq!(auth.apply_prepared(prepared), Hash::digest(&allowed));
        assert!(auth.is_daily_administrator(candidate));
        assert_eq!(auth.member_view_bytes().unwrap(), preview);
        assert_eq!(auth.headers(), &[create, allowed]);
    }

    #[test]
    fn fixed_originals_bind_exact_bytes_roles_logs_and_filtered_heads() {
        let (anchor, records) = fixtures::fixed_history();
        let (repeated_anchor, repeated) = fixtures::fixed_history();
        assert_eq!(anchor, repeated_anchor);
        assert_eq!(records, repeated);
        let ids: Vec<_> = records.iter().map(|r| Hash::digest(r.header())).collect();
        assert_eq!(anchor.genesis, ids[0]);
        let admin = SigningKey::from_bytes(&[12; 32]).verifying_key();
        let mut heads = vec![ids[2], ids[3]];
        heads.sort_by_key(|id| *id.as_bytes());
        let parents = [vec![], vec![ids[0]], vec![ids[1]], vec![ids[1]], heads];
        let mut auth = ManagementAuth::new(anchor);
        for (i, record) in records.iter().enumerate() {
            let header = record.verify_complete(anchor).unwrap();
            assert_eq!(header.hash(), ids[i]);
            assert_eq!(header.extensions.group.group_id, anchor.root);
            assert_eq!(header.extensions.group.dependencies, parents[i]);
            assert_eq!(header.extensions.log_id, [i as u8 + 1; 16]);
            assert_eq!((header.seq_num, header.backlink), (0, None));
            let author = if i == 1 || i == 2 { admin } else { anchor.root };
            assert_eq!(header.verifying_key, author);
            auth.accept_record(record.header(), record.body()).unwrap();
        }
        let originals: Vec<_> = records
            .iter()
            .map(|r| (r.header().to_vec(), r.body().map(Vec::from)))
            .collect();
        let mut replay = ManagementAuth::new(anchor);
        for page in originals.chunks(2) {
            replay.replay_page(page).unwrap();
            assert_eq!(replay.target_access(anchor.root), None);
            for (id, access) in replay.nodes() {
                assert_eq!(replay.target_access(id), Some(access));
                assert!(!replay.known_removed(id));
            }
        }
        assert_eq!(
            auth.member_view_bytes().unwrap(),
            replay.member_view_bytes().unwrap()
        );
        assert_eq!(auth.removed_nodes(), replay.removed_nodes());
        assert!(replay.replay_page(&[(vec![0], None)]).is_err());
        let snapshot = auth.clone();
        assert!(std::ptr::eq(auth.headers(), snapshot.headers()));
        assert!(auth.filtered_operation(ids[2]));
        assert_eq!(auth.tips(), vec![ids[4]]);
        assert_eq!(auth.target_access(admin), Some(Access::read()));
        let (_, _, cutoff) = auth.service_cutoffs().next().unwrap();
        assert_eq!(
            cutoff.heads().collect::<Vec<_>>(),
            [Hash::digest(b"observed service")]
        );
        assert!(matches!(
            records[3].preflight(&auth),
            Err(AuthError::InvalidLog)
        ));
    }

    #[test]
    fn a_cutoff_cannot_be_attached_to_an_ordinary_action() {
        use crate::management_action::ManagementAction;
        let (anchor, records) = fixtures::fixed_history();
        let auth = fixtures::replay(anchor, &records[..1]);
        let admin = SigningKey::from_bytes(&[12; 32]);
        let member = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let action = ManagementAction::AddMember(member);
        let cutoff = ServiceFrontierCutoff::from_heads([]);
        assert!(matches!(
            ManagementRecord::author(&auth, &admin, action, cutoff),
            Err(AuthError::InvalidEnvelope)
        ));
        let root = SigningKey::from_bytes(&[11; 32]);
        assert!(ManagementRecord::author(&auth, &root, action, None).is_err());
        assert_eq!(auth.tips(), vec![anchor.genesis]);
    }

    #[test]
    fn grant_uses_the_offered_heads_and_retries_only_the_same_effective_original() {
        let root = SigningKey::from_bytes(&[11; 32]);
        let admin = SigningKey::from_bytes(&[12; 32]);
        let target = SigningKey::from_bytes(&[14; 32]).verifying_key();
        let (anchor, records) = fixtures::fixed_history();
        let mut auth = ManagementAuth::new(anchor);
        auth.accept(records[0].header()).unwrap();
        let offer = auth.recovery_offer();
        let offered = auth.tips();
        auth.accept_record(records[1].header(), records[1].body())
            .unwrap();
        assert!(
            ManagementRecord::recovery_grant(&auth, &admin, target, auth.recovery_offer()).is_err()
        );
        let grant = ManagementRecord::recovery_grant(&auth, &root, target, offer).unwrap();
        assert!(
            grant
                .verify_recovery_grant(&auth, target, &[auth.tips()], None)
                .is_err()
        );
        let id = grant
            .verify_recovery_grant(&auth, target, &[offered], None)
            .unwrap();
        assert_eq!(auth.accept(grant.header()).unwrap(), id);
        assert_eq!(
            grant
                .verify_recovery_grant(&auth, target, &[], Some(id))
                .unwrap(),
            id
        );
        assert!(
            grant
                .verify_recovery_grant(&auth, target, &[], Some(anchor.genesis))
                .is_err()
        );
        let removal = crate::management_action::ManagementAction::RemoveMember(target);
        let removed = ManagementRecord::author(&auth, &root, removal, None).unwrap();
        auth.accept(removed.header()).unwrap();
        assert!(
            grant
                .verify_recovery_grant(&auth, target, &[], Some(id))
                .is_err()
        );
    }

    #[test]
    fn unavailable_internal_states_are_faults_with_the_original_diagnostic() {
        let missing = || GroupCrdtInnerError::StatesNotFound(vec![Hash::digest(b"state")]);
        for cause in [CrdtError::from(missing()), CrdtError::Resolver(missing())] {
            let error = AuthError::Group(cause);
            let message = error.to_string();
            let Err(fault) = RecordDecision::classify(error) else {
                panic!("an internal failure must not settle or quarantine the record");
            };
            assert_eq!(fault.to_string(), message);
            assert_eq!(AuthError::from(fault).to_string(), message);
        }
    }
}

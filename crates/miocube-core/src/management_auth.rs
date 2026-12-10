//! Narrow signed-management-record validation for MIOPUNCH-23.
//!
//! The root key is an authority identity, never a device. An authenticated
//! p2panda header carries a group action and causal dependencies. Every path
//! (local creation, remote receipt, or history replay) enters through `accept`.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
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
/// Log ids are per-author random values; their uniqueness and durable storage
/// are the responsibility of the later storage/lifecycle integration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagementExtension {
    pub version: u8,
    pub log_id: [u8; 16],
    pub group: GroupsExtensionArgs,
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

/// Verification graph shared by live receipt and durable replay.
#[derive(Clone)]
pub struct ManagementAuth {
    anchor: NetworkAnchor,
    state: State,
    log_heads: HashMap<(VerifyingKey, [u8; 16]), (u32, Hash)>,
    headers: Vec<Vec<u8>>,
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

impl ManagementAuth {
    pub fn new(anchor: NetworkAnchor) -> Self {
        Self {
            anchor,
            state: Crdt::init(),
            log_heads: HashMap::new(),
            headers: Vec::new(),
            verified_headers: HashMap::new(),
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

        let operation = GroupsOperation {
            id: header.hash(),
            author: header.verifying_key,
            dependencies: extension.group.dependencies.clone(),
            group_id: extension.group.group_id,
            action: extension.group.action.clone(),
        };
        if operation
            .dependencies
            .iter()
            .any(|id| !self.state.inner.operations.contains_key(id))
        {
            return Err(AuthError::MissingHistory);
        }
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
        self.log_heads.insert(
            (header.verifying_key, header.extensions.log_id),
            (header.seq_num, id),
        );
        self.headers.push(bytes);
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
        for (header, body) in records {
            auth.accept_record(header, body.as_deref())?;
        }
        Ok(auth)
    }

    /// The signed originals rebuild the causal graph. Persist exactly the
    /// member and role projection checked against that replay on open.
    pub fn member_view_bytes(&self) -> Result<Vec<u8>, p2panda_core::cbor::EncodeError> {
        let mut members = self.state.members(self.anchor.root);
        members.sort_by_key(|(id, _)| *id.as_bytes());
        p2panda_core::cbor::encode_cbor(&members)
    }

    pub fn headers(&self) -> &[Vec<u8>] {
        &self.headers
    }

    /// Effective device membership; excludes the root's virtual Manage entry.
    pub fn nodes(&self) -> Vec<(VerifyingKey, Access)> {
        self.state
            .members(self.anchor.root)
            .into_iter()
            .filter(|(id, _)| *id != self.anchor.root)
            .collect()
    }

    /// The verified membership at signed causal heads. Service records use
    /// this same graph rather than trusting a sender's role or current UI.
    pub fn nodes_at(
        &self,
        dependencies: &[Hash],
    ) -> Result<Vec<(VerifyingKey, Access)>, AuthError> {
        let state = self.causal_state(dependencies)?;
        Ok(state
            .members(self.anchor.root)
            .into_iter()
            .filter(|(id, _)| *id != self.anchor.root)
            .collect())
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
        let nodes = state.members(self.anchor.root);
        if !nodes
            .iter()
            .any(|(id, role)| *id == target && (!administrator || *role == Access::manage()))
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
        let observed =
            self.state
                .inner
                .operations
                .values()
                .any(|operation| match &operation.action {
                    GroupAction::Create { initial_members } => initial_members
                        .iter()
                        .any(|(member, _)| *member == GroupMember::Individual(target)),
                    GroupAction::Add { member, .. }
                    | GroupAction::Remove { member }
                    | GroupAction::Promote { member, .. }
                    | GroupAction::Demote { member, .. } => {
                        *member == GroupMember::Individual(target)
                    }
                });
        observed && !self.nodes().iter().any(|(id, _)| *id == target)
    }

    /// Device identities present in verified history but absent from the
    /// current authorization view. A later valid re-add removes the identity
    /// from this list.
    pub fn removed_nodes(&self) -> Vec<VerifyingKey> {
        let current = self.nodes();
        let mut removed = Vec::new();
        for operation in self.state.inner.operations.values() {
            let members: Vec<_> = match &operation.action {
                GroupAction::Create { initial_members } => {
                    initial_members.iter().map(|(member, _)| member).collect()
                }
                GroupAction::Add { member, .. }
                | GroupAction::Remove { member }
                | GroupAction::Promote { member, .. }
                | GroupAction::Demote { member, .. } => vec![member],
            };
            for member in members {
                if let GroupMember::Individual(node) = member
                    && *node != self.anchor.root
                    && !current.iter().any(|(id, _)| id == node)
                    && !removed.contains(node)
                {
                    removed.push(*node);
                }
            }
        }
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
        if !self.nodes().iter().any(|(node, _)| *node == target) || self.filtered_operation(id) {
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
        if !self.nodes().contains(&(target, Access::manage())) || self.filtered_operation(id) {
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

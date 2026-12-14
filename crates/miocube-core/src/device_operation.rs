//! Action-specific device decisions shared by Native and Browser hosts.
//!
//! A request is a description, never a bearer or an elevation window. A signed
//! approval binds its complete description to exactly one management record.

pub use miocube_types::device::DeviceAction;

use std::{io, sync::Arc};

use p2panda_auth::{
    Access, GroupsExtensionArgs,
    group::{GroupAction, GroupMember},
};
use p2panda_core::{Hash, Header, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{
    management_action::ManagementAction,
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor, ServiceFrontierCutoff},
    service_policy::ServiceAccess,
    service_protocol::ManagementRecords,
};

pub const DEVICE_ALPN: &[u8] = b"miocube/device-management/1";
/// A result-only scope remains usable after the initiator's own departure.
pub const DEVICE_RESULT_ALPN: &[u8] = b"miocube/device-result/2";
pub const MAX_OPERATIONS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    Member,
    Administrator,
}

impl DeviceRole {
    fn of(auth: &ManagementAuth, target: VerifyingKey) -> Option<Self> {
        auth.nodes().into_iter().find_map(|(id, access)| {
            (id == target).then_some(if access == Access::manage() {
                Self::Administrator
            } else {
                Self::Member
            })
        })
    }
}

/// Everything a custodian confirms. `target_authorization` distinguishes a
/// removed/rejoined or demoted/reappointed target from its earlier episode.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperationDescription {
    pub network: NetworkAnchor,
    pub nonce: [u8; 16],
    pub initiator: VerifyingKey,
    pub initiator_authorization: Hash,
    pub action: DeviceAction,
    pub target: VerifyingKey,
    pub target_role: DeviceRole,
    pub target_authorization: Hash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_frontier_cutoff: Option<ServiceFrontierCutoff>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceOperation {
    pub id: Hash,
    pub description: OperationDescription,
}

impl DeviceOperation {
    /// Create a proposal from one verified projection of management and service history.
    pub fn propose_from_access(
        network: NetworkAnchor,
        access: &ServiceAccess,
        action: DeviceAction,
        target: VerifyingKey,
    ) -> io::Result<Self> {
        let cutoff = if action == DeviceAction::DemoteAdministrator {
            Some(access.ledger.service_frontier_cutoff().map_err(|cause| {
                io::Error::other(format!(
                    "cannot capture the demotion frontier; sync and retry: {cause}"
                ))
            })?)
        } else {
            None
        };
        Self::propose_with_service_cutoff(
            network,
            &access.auth,
            access.local,
            action,
            target,
            cutoff,
        )
    }

    /// For operations such as migration departure that need only management history.
    pub fn propose(
        network: NetworkAnchor,
        auth: &ManagementAuth,
        initiator: VerifyingKey,
        action: DeviceAction,
        target: VerifyingKey,
    ) -> io::Result<Self> {
        if action == DeviceAction::DemoteAdministrator {
            return Err(io::Error::other(
                "demotion requires a verified service view",
            ));
        }
        Self::propose_with_service_cutoff(network, auth, initiator, action, target, None)
    }

    fn propose_with_service_cutoff(
        network: NetworkAnchor,
        auth: &ManagementAuth,
        initiator: VerifyingKey,
        action: DeviceAction,
        target: VerifyingKey,
        service_frontier_cutoff: Option<ServiceFrontierCutoff>,
    ) -> io::Result<Self> {
        let target_role = DeviceRole::of(auth, target).ok_or_else(rejected)?;
        let description = OperationDescription {
            network,
            nonce: rand::random(),
            service_frontier_cutoff,
            initiator,
            initiator_authorization: auth
                .authorization_origin_at(initiator, &auth.tips(), false)
                .ok_or_else(rejected)?,
            action,
            target,
            target_role,
            target_authorization: auth
                .authorization_origin_at(
                    target,
                    &auth.tips(),
                    target_role == DeviceRole::Administrator,
                )
                .ok_or_else(rejected)?,
        };
        let operation = Self {
            id: Hash::digest(serde_json::to_vec(&description)?),
            description,
        };
        operation.check_current(network, auth)?;
        Ok(operation)
    }

    pub fn check_description(&self, network: NetworkAnchor) -> io::Result<()> {
        let d = &self.description;
        if d.network != network || self.id != Hash::digest(serde_json::to_vec(d)?) {
            return Err(rejected());
        }
        if d.service_frontier_cutoff
            .as_ref()
            .is_some_and(|c| d.action != DeviceAction::DemoteAdministrator || !c.valid())
        {
            return Err(rejected());
        }
        match d.action {
            DeviceAction::AppointAdministrator if d.target_role != DeviceRole::Member => {
                return Err(rejected());
            }
            DeviceAction::DemoteAdministrator if d.target_role != DeviceRole::Administrator => {
                return Err(rejected());
            }
            DeviceAction::Leave if d.target != d.initiator => return Err(rejected()),
            _ => {}
        }
        Ok(())
    }

    pub fn check_current(&self, network: NetworkAnchor, auth: &ManagementAuth) -> io::Result<()> {
        self.check_description(network)?;
        let d = &self.description;
        if DeviceRole::of(auth, d.target) != Some(d.target_role)
            || auth.authorization_origin_at(d.initiator, &auth.tips(), false)
                != Some(d.initiator_authorization)
            || auth.authorization_origin_at(
                d.target,
                &auth.tips(),
                d.target_role == DeviceRole::Administrator,
            ) != Some(d.target_authorization)
        {
            return Err(rejected());
        }
        Ok(())
    }

    pub fn requires_genesis(&self) -> bool {
        self.management_action()
            .requires_genesis(self.current_access())
    }

    /// Secret-free, stable impact text for a host's confirmation surface.
    pub fn impact(&self) -> &'static str {
        match self.description.action {
            DeviceAction::AppointAdministrator => {
                "grant daily administration; do not copy the genesis credential"
            }
            DeviceAction::DemoteAdministrator => {
                "revoke daily administration; keep ordinary membership and retained root copies"
            }
            DeviceAction::RemoveMember => {
                "end membership when received; retained genesis copies cannot be invalidated"
            }
            DeviceAction::Leave => {
                "end this node's membership; rejoining requires fresh authorization"
            }
        }
    }

    fn management_action(&self) -> ManagementAction {
        let target = self.description.target;
        match self.description.action {
            DeviceAction::AppointAdministrator => ManagementAction::AppointAdministrator(target),
            DeviceAction::DemoteAdministrator => ManagementAction::DemoteAdministrator(target),
            DeviceAction::RemoveMember | DeviceAction::Leave => {
                ManagementAction::RemoveMember(target)
            }
        }
    }
    fn current_access(&self) -> Option<Access> {
        Some(match self.description.target_role {
            DeviceRole::Member => Access::read(),
            DeviceRole::Administrator => Access::manage(),
        })
    }

    pub fn approve(
        &self,
        network: NetworkAnchor,
        auth: &ManagementAuth,
        author: &SigningKey,
    ) -> io::Result<DeviceApproval> {
        self.check_current(network, auth)?;
        self.sign_current(auth, author)
    }

    fn approval_author(&self) -> VerifyingKey {
        if self.requires_genesis() {
            self.description.network.root
        } else {
            self.description.initiator
        }
    }

    fn sign_current(
        &self,
        auth: &ManagementAuth,
        author: &SigningKey,
    ) -> io::Result<DeviceApproval> {
        if author.verifying_key() != self.approval_author()
            || auth.has_author_log_id(author.verifying_key(), self.description.nonce)
        {
            return Err(rejected());
        }
        let record = ManagementExtension {
            version: 1,
            log_id: self.description.nonce,
            group: GroupsExtensionArgs {
                group_id: self.description.network.root,
                action: self.management_action().group_action(self.current_access()),
                dependencies: auth.tips(),
            },
        }
        .sign_with_service_cutoff(author, self.description.service_frontier_cutoff.clone())
        .map_err(io::Error::other)?;
        let mut check = auth.clone();
        check.accept(&record).map_err(io::Error::other)?;
        let signature = author
            .sign(&approval_statement(self, &record)?)
            .to_bytes()
            .to_vec();
        Ok(DeviceApproval {
            operation: self.clone(),
            record,
            signature,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceApproval {
    pub operation: DeviceOperation,
    pub record: Vec<u8>,
    pub signature: Vec<u8>,
}
impl DeviceApproval {
    pub fn verify(&self, expected: &DeviceOperation, network: NetworkAnchor) -> io::Result<()> {
        expected.check_description(network)?;
        if &self.operation != expected {
            return Err(rejected());
        }
        let header =
            Header::<ManagementExtension>::decode(&self.record).map_err(io::Error::other)?;
        let signature: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| rejected())?;
        if ManagementExtension::service_cutoff(&self.record).map_err(io::Error::other)?
            != expected.description.service_frontier_cutoff
            || header.extensions.log_id != expected.description.nonce
            || header.extensions.group.group_id != network.root
            || header.extensions.group.action
                != expected
                    .management_action()
                    .group_action(expected.current_access())
            || header.verifying_key != expected.approval_author()
            || !header.verifying_key.verify(
                &approval_statement(expected, &self.record)?,
                &Signature::from_bytes(&signature),
            )
        {
            return Err(rejected());
        }
        Ok(())
    }
    pub fn record_id(&self) -> Hash {
        Hash::digest(&self.record)
    }
    pub fn effect_current(&self, auth: &ManagementAuth) -> bool {
        if !auth.contains_operation(self.record_id()) || auth.filtered_operation(self.record_id()) {
            return false;
        }
        let target = self.operation.description.target;
        match self.operation.description.action {
            DeviceAction::AppointAdministrator => {
                auth.administrator_authorization_valid(self.record_id(), target)
            }
            DeviceAction::DemoteAdministrator => {
                DeviceRole::of(auth, target) == Some(DeviceRole::Member)
            }
            DeviceAction::RemoveMember | DeviceAction::Leave => {
                DeviceRole::of(auth, target).is_none()
                    && !auth.headers().iter().any(|bytes| {
                        let grant = Hash::digest(bytes);
                        !auth.filtered_operation(grant)
                            && auth.header_by_hash(grant).is_some_and(|header| {
                                matches!(
                                    &header.extensions.group.action,
                                    GroupAction::Add { member: GroupMember::Individual(node), .. }
                                        if *node == target
                                ) && auth.covers(&[grant], &[self.record_id()])
                                    && auth
                                        .authorization_origin_at(target, &[grant], false)
                                        .is_some()
                            })
                    })
            }
        }
    }
}

fn approval_statement(operation: &DeviceOperation, record: &[u8]) -> io::Result<Vec<u8>> {
    let mut statement = b"miocube/device-operation-approval/1\0".to_vec();
    statement.extend(serde_json::to_vec(&(operation, record))?);
    Ok(statement)
}

/// A projection, not permission to sign. Both request and collection use
/// the original operation id. Collection can outlive the proposal prestate.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ConfirmationRoutes {
    pub operation: Hash,
    pub confirm_here: bool,
    pub request: Vec<VerifyingKey>,
    pub collect: Vec<VerifyingKey>,
}

type Original = (Vec<u8>, Option<Vec<u8>>);

#[derive(Clone, Debug)]
pub struct OperationEntry {
    pub operation: DeviceOperation,
    pub approval: Option<DeviceApproval>,
    receipt_history: Vec<Arc<Original>>,
    first_delivery_recipient: Option<VerifyingKey>,
}
impl OperationEntry {
    pub fn confirmation_routes(
        &self,
        auth: &ManagementAuth,
        local: VerifyingKey,
        holds_genesis: bool,
    ) -> io::Result<ConfirmationRoutes> {
        let op = &self.operation;
        op.check_description(auth.anchor())?;
        if !op.requires_genesis() || self.approval.is_some() {
            return Err(rejected());
        }
        let current = op.check_current(auth.anchor(), auth).is_ok()
            && auth.effective_members().any(|member| member.id == local);
        let collect = if op.description.initiator == local {
            crate::credential_custody::confirmation_peers(auth, local)
        } else {
            Vec::new()
        };
        Ok(ConfirmationRoutes {
            operation: op.id,
            confirm_here: current && holds_genesis,
            request: if current { collect.clone() } else { Vec::new() },
            collect,
        })
    }

    /// Expand only the requested receipt, never substitute a newer branch.
    pub fn receipt_history(&self) -> ManagementRecords {
        self.receipt_history
            .iter()
            .map(|record| record.as_ref().clone())
            .collect()
    }

    pub fn is_local_leave(&self, local: VerifyingKey) -> bool {
        self.operation.description.action == DeviceAction::Leave
            && self.operation.description.initiator == local
    }

    pub(crate) fn departure_recipient(&self) -> Option<VerifyingKey> {
        self.first_delivery_recipient
    }

    pub fn view(&self, local: VerifyingKey, auth: &ManagementAuth) -> serde_json::Value {
        use serde_json::json;
        let mut view = json!({
            "operation": self.operation,
            "impact": self.operation.impact(),
            "requires_genesis": self.operation.requires_genesis(),
            "stage": if self.approval.is_some() {"confirmed"} else {"awaiting_confirmation"},
            "record": self.approval.as_ref().map(DeviceApproval::record_id),
            "effective_locally": self.approval.as_ref().is_some_and(|a| a.effect_current(auth)),
            "scope": "local verified state; other nodes apply after receipt"
        });
        if self.is_local_leave(local) && self.approval.is_some() {
            view["first_delivery"] = match self.first_delivery_recipient {
                Some(recipient) => json!({"stage": "confirmed", "recipient": recipient}),
                None => json!({"stage": "pending"}),
            };
        }
        view
    }
}

/// A custodian may confirm another node's request. Daily execution is always
/// restricted to the initiating node, even when retrying a signed result.
#[derive(Clone, Copy)]
pub enum ApprovalContext {
    Daily,
    ConfirmGenesis,
}

pub enum ApprovalDecision<'a> {
    Reuse(&'a DeviceApproval),
    SignDaily(PendingApproval<'a>),
    SignGenesis(PendingApproval<'a>),
}

/// An exact operation checked against the authorization state borrowed here.
pub struct PendingApproval<'a> {
    operation: &'a DeviceOperation,
    auth: &'a ManagementAuth,
}

impl PendingApproval<'_> {
    pub fn sign(self, key: &SigningKey) -> io::Result<DeviceApproval> {
        self.operation.sign_current(self.auth, key)
    }
}

#[derive(Clone, Default)]
pub struct OperationJournal {
    pub entries: Vec<OperationEntry>,
}

/// Ordered applied originals and historical evidence share one dictionary on disk.
#[derive(Clone, Default)]
pub struct PortableHistory {
    pub records: ManagementRecords,
    pub operations: OperationJournal,
}

const COMPACT_JOURNAL: &[u8] = b"MioCube-operations-3\n";
const MAX_EVIDENCE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalStorage {
    #[serde(with = "crate::management_record::stored_records")]
    originals: ManagementRecords,
    applied: usize,
    // Index zero is the empty history. Every edge points strictly backwards.
    edges: Vec<(usize, usize)>,
    entries: Vec<(
        DeviceOperation,
        Option<DeviceApproval>,
        Option<VerifyingKey>,
        usize,
    )>,
}

impl JournalStorage {
    fn pack(applied: &[Original], journal: &OperationJournal) -> Self {
        let mut originals = applied.to_vec();
        let mut edges = Vec::new();
        let mut entries = Vec::with_capacity(journal.entries.len());
        let mut records: std::collections::HashMap<_, _> =
            applied.iter().enumerate().map(|(i, r)| (r, i)).collect();
        let mut prefixes = std::collections::HashMap::new();
        for entry in &journal.entries {
            let mut tip = 0;
            for record in &entry.receipt_history {
                let index = *records.entry(record.as_ref()).or_insert_with(|| {
                    originals.push(record.as_ref().clone());
                    originals.len() - 1
                });
                let edge = (tip, index);
                tip = *prefixes.entry(edge).or_insert_with(|| {
                    edges.push(edge);
                    edges.len()
                });
            }
            entries.push((
                entry.operation.clone(),
                entry.approval.clone(),
                entry.first_delivery_recipient,
                tip,
            ));
        }
        Self {
            originals,
            applied: applied.len(),
            edges,
            entries,
        }
    }

    /// Charge unique payloads once, plus every live reference. Validate all
    /// offsets and the expansion budget before following any chain.
    fn check(&self, mut budget: usize) -> io::Result<()> {
        if self.entries.len() > MAX_OPERATIONS || self.applied > self.originals.len() {
            return Err(rejected());
        }
        for (header, body) in &self.originals {
            budget = budget
                .checked_sub(
                    std::mem::size_of::<Original>()
                        + header.len()
                        + body.as_ref().map_or(0, Vec::len),
                )
                .ok_or_else(rejected)?;
        }
        let mut costs = vec![0usize];
        for &(parent, index) in &self.edges {
            if index >= self.originals.len() {
                return Err(rejected());
            }
            let cost = costs
                .get(parent)
                .ok_or_else(rejected)?
                .checked_add(std::mem::size_of::<Arc<Original>>())
                .ok_or_else(rejected)?;
            costs.push(cost);
        }
        for (_, _, _, tip) in &self.entries {
            budget = budget
                .checked_sub(*costs.get(*tip).ok_or_else(rejected)?)
                .ok_or_else(rejected)?;
        }
        Ok(())
    }

    fn unpack(self, budget: usize) -> io::Result<PortableHistory> {
        self.check(budget)?;
        let originals: Vec<_> = self.originals.into_iter().map(Arc::new).collect();
        let mut operations = OperationJournal::default();
        for (operation, approval, first_delivery_recipient, mut tip) in self.entries {
            let mut receipt_history = Vec::new();
            while tip != 0 {
                let (parent, index) = self.edges[tip - 1];
                receipt_history.push(originals[index].clone());
                tip = parent;
            }
            receipt_history.reverse();
            operations.entries.push(OperationEntry {
                operation,
                approval,
                first_delivery_recipient,
                receipt_history,
            });
        }
        let records = originals
            .into_iter()
            .take(self.applied)
            .map(Arc::unwrap_or_clone)
            .collect();
        Ok(PortableHistory {
            records,
            operations,
        })
    }

    fn journal(self, budget: usize) -> io::Result<OperationJournal> {
        if self.applied != 0 {
            return Err(rejected());
        }
        Ok(self.unpack(budget)?.operations)
    }
}

impl Serialize for OperationJournal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let storage = JournalStorage::pack(&[], self);
        storage
            .check(MAX_EVIDENCE_BYTES)
            .map_err(serde::ser::Error::custom)?;
        storage.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for OperationJournal {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        JournalStorage::deserialize(de)?
            .journal(MAX_EVIDENCE_BYTES)
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for PortableHistory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let storage = JournalStorage::pack(&self.records, &self.operations);
        storage
            .check(MAX_EVIDENCE_BYTES)
            .map_err(serde::ser::Error::custom)?;
        storage.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PortableHistory {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        JournalStorage::deserialize(de)?
            .unpack(MAX_EVIDENCE_BYTES)
            .map_err(serde::de::Error::custom)
    }
}

impl OperationJournal {
    pub fn storage_bytes(&self, network: NetworkAnchor) -> io::Result<Vec<u8>> {
        self.verify(network)?;
        let mut bytes = COMPACT_JOURNAL.to_vec();
        serde_json::to_writer(&mut bytes, self)?;
        Ok(bytes)
    }

    pub fn from_storage_bytes(
        network: NetworkAnchor,
        bytes: &[u8],
        max_evidence_bytes: usize,
    ) -> io::Result<Self> {
        let payload = bytes.strip_prefix(COMPACT_JOURNAL).ok_or_else(rejected)?;
        let storage: JournalStorage = serde_json::from_slice(payload)?;
        let journal = storage.journal(max_evidence_bytes.min(MAX_EVIDENCE_BYTES))?;
        journal.verify(network)?;
        Ok(journal)
    }

    pub fn verify(&self, network: NetworkAnchor) -> io::Result<()> {
        if self.entries.len() > MAX_OPERATIONS {
            return Err(rejected());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut auth = ManagementAuth::new(network);
        let mut prefix: &[Arc<Original>] = &[];
        for entry in &self.entries {
            entry.operation.check_description(network)?;
            if !ids.insert(entry.operation.id) {
                return Err(rejected());
            }
            if let Some(approval) = &entry.approval {
                approval.verify(&entry.operation, network)?;
                if !entry.receipt_history.starts_with(prefix) {
                    auth = ManagementAuth::new(network);
                    prefix = &[];
                }
                for original in &entry.receipt_history[prefix.len()..] {
                    auth.accept_record(&original.0, original.1.as_deref())
                        .map_err(io::Error::other)?;
                }
                prefix = &entry.receipt_history;
                if !auth.contains_operation(approval.record_id()) {
                    return Err(rejected());
                }
            } else if !entry.receipt_history.is_empty() {
                return Err(rejected());
            }
        }
        Ok(())
    }
    pub fn get(&self, id: Hash) -> io::Result<&OperationEntry> {
        self.entries
            .iter()
            .find(|e| e.operation.id == id)
            .ok_or_else(rejected)
    }
    /// Reuse a verified decision without requiring its already-spent prestate.
    /// Only a new signature requires current authority and a host-held key.
    pub fn approval_decision<'a>(
        &'a self,
        id: Hash,
        network: NetworkAnchor,
        auth: &'a ManagementAuth,
        local: VerifyingKey,
        context: ApprovalContext,
    ) -> io::Result<ApprovalDecision<'a>> {
        let entry = self.get(id)?;
        let operation = &entry.operation;
        if matches!(context, ApprovalContext::Daily)
            && (operation.description.initiator != local || operation.requires_genesis())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this operation requires its own genesis confirmation",
            ));
        }
        // A retry can follow the change it installed (including a departure).
        // Verify the exact signed result, not a precondition already spent.
        if let Some(approval) = &entry.approval {
            approval.verify(operation, network)?;
            return Ok(ApprovalDecision::Reuse(approval));
        }
        operation.check_current(network, auth)?;
        let pending = PendingApproval { operation, auth };
        match context {
            ApprovalContext::Daily => Ok(ApprovalDecision::SignDaily(pending)),
            ApprovalContext::ConfirmGenesis if operation.requires_genesis() => {
                Ok(ApprovalDecision::SignGenesis(pending))
            }
            ApprovalContext::ConfirmGenesis => Err(rejected()),
        }
    }

    pub fn retain(&mut self, operation: DeviceOperation) -> io::Result<()> {
        if let Ok(existing) = self.get(operation.id) {
            return if existing.operation == operation {
                Ok(())
            } else {
                Err(rejected())
            };
        }
        if self.entries.len() >= MAX_OPERATIONS {
            return Err(rejected());
        }
        self.entries.push(OperationEntry {
            operation,
            approval: None,
            receipt_history: Vec::new(),
            first_delivery_recipient: None,
        });
        Ok(())
    }

    /// Register an ordinary member's explicit self-departure and its first
    /// delivery evidence. Supply the complete originals of `auth` before
    /// departure. The host must apply the returned record and persist this
    /// journal in the same commit, before reporting local departure.
    pub fn record_daily_departure(
        &mut self,
        auth: &ManagementAuth,
        key: &SigningKey,
        mut history: ManagementRecords,
    ) -> io::Result<DeviceApproval> {
        let local = key.verifying_key();
        let anchor = auth.anchor();
        let operation = DeviceOperation::propose(anchor, auth, local, DeviceAction::Leave, local)?;
        if operation.requires_genesis() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this operation requires its own genesis confirmation",
            ));
        }
        let approval = operation.approve(anchor, auth, key)?;
        history.push((approval.record.clone(), None));
        let mut next = self.clone();
        next.retain(operation)?;
        next.approve(approval.clone(), history)?;
        *self = next;
        Ok(approval)
    }

    pub fn approve(
        &mut self,
        approval: DeviceApproval,
        history: ManagementRecords,
    ) -> io::Result<()> {
        let entry = self.get(approval.operation.id)?;
        approval.verify(&entry.operation, entry.operation.description.network)?;
        if let Some(existing) = &entry.approval {
            if existing != &approval {
                return Err(rejected());
            }
            return Ok(());
        }
        let auth = ManagementAuth::replay_records(entry.operation.description.network, &history)
            .map_err(io::Error::other)?;
        if !auth.contains_operation(approval.record_id())
            || auth.filtered_operation(approval.record_id())
        {
            return Err(rejected());
        }
        let mut shared = std::collections::HashMap::new();
        for record in self.entries.iter().flat_map(|entry| &entry.receipt_history) {
            shared.entry(Hash::digest(&record.0)).or_insert(record);
        }
        let evidence = history
            .into_iter()
            .map(|record| match shared.get(&Hash::digest(&record.0)) {
                Some(&existing) if **existing == record => Arc::clone(existing),
                _ => Arc::new(record),
            })
            .collect();
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.operation.id == approval.operation.id)
            .ok_or_else(rejected)?;
        entry.receipt_history = evidence;
        entry.approval = Some(approval);
        Ok(())
    }

    pub fn migration_departure(
        &self,
        local: VerifyingKey,
        auth: &ManagementAuth,
    ) -> crate::migration_progress::SourceExit {
        use crate::migration_progress::SourceExit;
        for entry in self
            .entries
            .iter()
            .rev()
            .filter(|entry| entry.is_local_leave(local))
        {
            if let Some(approval) = &entry.approval
                && approval.effect_current(auth)
            {
                let record = approval.record_id();
                return match entry.departure_recipient() {
                    Some(recipient) => SourceExit::Delivered { record, recipient },
                    None => SourceExit::PendingDelivery { record },
                };
            }
        }
        match DeviceRole::of(auth, local) {
            Some(DeviceRole::Administrator) => SourceExit::GenesisConfirmationRequired,
            Some(DeviceRole::Member) => SourceExit::NotStarted,
            None => SourceExit::MembershipAlreadyEnded,
        }
    }

    pub fn pending_departure(
        &self,
        local: VerifyingKey,
        auth: &ManagementAuth,
    ) -> Option<&OperationEntry> {
        self.entries.iter().rev().find(|entry| {
            entry.is_local_leave(local)
                && entry.first_delivery_recipient.is_none()
                && entry
                    .approval
                    .as_ref()
                    .is_some_and(|approval| approval.effect_current(auth))
        })
    }

    pub fn confirm_departure_delivery(
        &mut self,
        local: VerifyingKey,
        operation: Hash,
        record: Hash,
        recipient: VerifyingKey,
    ) -> io::Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.operation.id == operation)
            .ok_or_else(rejected)?;
        if !entry.is_local_leave(local)
            || entry.approval.as_ref().map(DeviceApproval::record_id) != Some(record)
        {
            return Err(rejected());
        }
        entry.first_delivery_recipient.get_or_insert(recipient);
        Ok(())
    }
}

fn rejected() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "device operation is invalid or no longer current",
    )
}

#[cfg(test)]
mod operations_tests {
    //! Public domain invariants behind the real Native/Browser device operations.
    use super::{COMPACT_JOURNAL, JournalStorage};
    use crate::{
        credential_custody::{
            CustodyJournal, CustodyOffer, CustodyProbe, CustodyProof, CustodyReceipt,
        },
        device_operation::{
            ApprovalContext, ApprovalDecision, DeviceAction, DeviceOperation, OperationJournal,
        },
        management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
        service_protocol::ManagementRecords,
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};

    fn record(
        author: &SigningKey,
        anchor: VerifyingKey,
        action: GroupAction<VerifyingKey>,
        dependencies: Vec<Hash>,
        tag: u8,
    ) -> Vec<u8> {
        Header::<ManagementExtension>::builder()
            .build(
                author,
                ManagementExtension {
                    version: 1,
                    log_id: [tag; 16],
                    group: GroupsExtensionArgs {
                        group_id: anchor,
                        action,
                        dependencies,
                    },
                },
            )
            .encode()
    }

    fn network() -> (
        SigningKey,
        SigningKey,
        SigningKey,
        NetworkAnchor,
        ManagementAuth,
    ) {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let member = SigningKey::generate();
        let create = record(
            &root,
            root.verifying_key(),
            GroupAction::Create {
                initial_members: vec![
                    (
                        GroupMember::Individual(root.verifying_key()),
                        Access::manage(),
                    ),
                    (
                        GroupMember::Individual(admin.verifying_key()),
                        Access::manage(),
                    ),
                ],
            },
            vec![],
            1,
        );
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&create),
        };
        let mut auth = ManagementAuth::replay(anchor, &[create]).unwrap();
        let add = record(
            &admin,
            anchor.root,
            GroupAction::Add {
                member: GroupMember::Individual(member.verifying_key()),
                access: Access::read(),
            },
            auth.tips(),
            2,
        );
        auth.accept(&add).unwrap();
        (root, admin, member, anchor, auth)
    }

    #[test]
    fn ordinary_members_are_confirmation_contacts_but_cannot_sign_without_custody() {
        let (_, admin, member, anchor, auth) = network();
        let a = admin.verifying_key();
        let b = member.verifying_key();
        let op = DeviceOperation::propose(anchor, &auth, a, DeviceAction::AppointAdministrator, b)
            .unwrap();
        let id = op.id;
        let mut journal = OperationJournal::default();
        journal.retain(op).unwrap();
        let entry = journal.get(id).unwrap();
        let routes = entry.confirmation_routes(&auth, a, false).unwrap();
        assert_eq!(routes.operation, id);
        assert_eq!(routes.request, vec![b]);
        assert_eq!(routes.collect, vec![b]);
        assert!(!routes.confirm_here);
        assert!(
            entry
                .confirmation_routes(&auth, b, true)
                .unwrap()
                .confirm_here
        );
        assert!(
            !entry
                .confirmation_routes(&auth, b, false)
                .unwrap()
                .confirm_here
        );
        let ApprovalDecision::SignGenesis(pending) = journal
            .approval_decision(id, anchor, &auth, b, ApprovalContext::ConfirmGenesis)
            .unwrap()
        else {
            panic!("expected an exact genesis confirmation");
        };
        assert!(pending.sign(&member).is_err());
    }

    #[test]
    fn a_specific_approval_cannot_authorize_another_description_or_network() {
        let (root, admin, member, anchor, auth) = network();
        let operation = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        assert!(operation.approve(anchor, &auth, &admin).is_err());
        let approval = operation.approve(anchor, &auth, &root).unwrap();
        approval.verify(&operation, anchor).unwrap();
        let another = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        assert_ne!(operation.id, another.id);
        assert!(approval.verify(&another, anchor).is_err());
        let removal = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::RemoveMember,
            member.verifying_key(),
        )
        .unwrap();
        assert!(approval.verify(&removal, anchor).is_err());
        let mut wrong_network = anchor;
        wrong_network.genesis = Hash::digest(b"different original create");
        assert!(approval.verify(&operation, wrong_network).is_err());
        let mut changed = approval.clone();
        changed.signature[0] ^= 1;
        assert!(changed.verify(&operation, anchor).is_err());
    }

    #[test]
    fn only_a_new_demotion_requires_a_service_frontier() {
        let (_, admin, member, anchor, auth) = network();
        let local = admin.verifying_key();
        assert!(
            DeviceOperation::propose(
                anchor,
                &auth,
                local,
                DeviceAction::DemoteAdministrator,
                local
            )
            .is_err()
        );
        let access = crate::service_policy::ServiceAccess {
            local,
            ledger: crate::service_policy::ServiceLedger::replay(anchor, &auth, &[]).unwrap(),
            auth,
        };
        for (action, target) in [
            (DeviceAction::AppointAdministrator, member.verifying_key()),
            (DeviceAction::RemoveMember, member.verifying_key()),
            (DeviceAction::Leave, local),
        ] {
            let operation =
                DeviceOperation::propose_from_access(anchor, &access, action, target).unwrap();
            assert_eq!(operation.description.service_frontier_cutoff, None);
        }
    }

    #[test]
    fn legacy_demotion_id_and_signed_cutoff_round_trip() {
        let (root, admin, member, anchor, auth) = network();
        // Recreate the historical wire fixture, not a new host proposal.
        let old = DeviceOperation::propose_with_service_cutoff(
            anchor,
            &auth,
            member.verifying_key(),
            DeviceAction::DemoteAdministrator,
            admin.verifying_key(),
            None,
        )
        .unwrap();
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("service_frontier_cutoff"));
        let restored: DeviceOperation = serde_json::from_str(&json).unwrap();
        restored.check_description(anchor).unwrap();
        let signed = old.approve(anchor, &auth, &root).unwrap();
        let replayed: super::DeviceApproval =
            serde_json::from_slice(&serde_json::to_vec(&signed).unwrap()).unwrap();
        replayed.verify(&restored, anchor).unwrap();
        assert_eq!(replayed, signed);
        let cutoff =
            crate::management_auth::ServiceFrontierCutoff::from_heads([Hash::digest(b"observed")])
                .unwrap();
        let bound = DeviceOperation::propose_with_service_cutoff(
            anchor,
            &auth,
            member.verifying_key(),
            DeviceAction::DemoteAdministrator,
            admin.verifying_key(),
            Some(cutoff.clone()),
        )
        .unwrap();
        let approval = bound.approve(anchor, &auth, &root).unwrap();
        assert_eq!(
            ManagementExtension::service_cutoff(&approval.record).unwrap(),
            Some(cutoff)
        );
        approval.verify(&bound, anchor).unwrap();
        let mut tampered = bound;
        tampered.description.service_frontier_cutoff = None;
        assert!(tampered.check_description(anchor).is_err());
    }

    #[test]
    fn pending_confirmation_and_custody_offer_do_not_survive_removed_rejoined_episode() {
        let (root, admin, member, anchor, mut auth) = network();
        let operation = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        let offer = CustodyOffer::new(
            anchor,
            &auth,
            admin.verifying_key(),
            member.verifying_key(),
            &root,
        )
        .unwrap();
        let remove = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::RemoveMember,
            member.verifying_key(),
        )
        .unwrap();
        auth.accept(&remove.approve(anchor, &auth, &admin).unwrap().record)
            .unwrap();
        let rejoin = record(
            &admin,
            anchor.root,
            GroupAction::Add {
                member: GroupMember::Individual(member.verifying_key()),
                access: Access::read(),
            },
            auth.tips(),
            3,
        );
        auth.accept(&rejoin).unwrap();
        assert!(
            auth.nodes()
                .contains(&(member.verifying_key(), Access::read()))
        );
        let id = operation.id;
        let mut journal = OperationJournal::default();
        journal.retain(operation).unwrap();
        assert!(
            journal
                .approval_decision(
                    id,
                    anchor,
                    &auth,
                    admin.verifying_key(),
                    ApprovalContext::ConfirmGenesis
                )
                .is_err()
        );
        assert!(offer.check_current(anchor, &auth).is_err());
        DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap()
        .approve(anchor, &auth, &root)
        .unwrap();
    }

    #[test]
    fn queued_ordinary_removal_or_leave_cannot_bypass_a_later_administrator_role() {
        let (root, admin, member, anchor, mut auth) = network();
        let remove = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::RemoveMember,
            member.verifying_key(),
        )
        .unwrap();
        let leave = DeviceOperation::propose(
            anchor,
            &auth,
            member.verifying_key(),
            DeviceAction::Leave,
            member.verifying_key(),
        )
        .unwrap();
        assert!(!remove.requires_genesis() && !leave.requires_genesis());
        let appoint = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap()
        .approve(anchor, &auth, &root)
        .unwrap();
        auth.accept(&appoint.record).unwrap();
        assert!(remove.approve(anchor, &auth, &admin).is_err());
        assert!(leave.approve(anchor, &auth, &member).is_err());
        for (initiator, action) in [
            (&admin, DeviceAction::RemoveMember),
            (&member, DeviceAction::Leave),
        ] {
            let fresh = DeviceOperation::propose(
                anchor,
                &auth,
                initiator.verifying_key(),
                action,
                member.verifying_key(),
            )
            .unwrap();
            assert!(fresh.requires_genesis());
            assert!(fresh.approve(anchor, &auth, initiator).is_err());
            fresh.approve(anchor, &auth, &root).unwrap();
        }
    }

    #[test]
    fn original_result_remains_queryable_after_later_demotion_without_reexecuting() {
        let (root, admin, member, anchor, mut auth) = network();
        let operation = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::AppointAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        let mut journal = OperationJournal::default();
        journal.retain(operation.clone()).unwrap();
        let initiator = admin.verifying_key();
        let custodian = member.verifying_key();
        assert!(
            journal
                .approval_decision(
                    operation.id,
                    anchor,
                    &auth,
                    initiator,
                    ApprovalContext::Daily
                )
                .is_err()
        );
        let ApprovalDecision::SignGenesis(pending) = journal
            .approval_decision(
                operation.id,
                anchor,
                &auth,
                custodian,
                ApprovalContext::ConfirmGenesis,
            )
            .unwrap()
        else {
            panic!("a new appointment needs its own genesis signature")
        };
        assert!(pending.sign(&member).is_err());
        let ApprovalDecision::SignGenesis(pending) = journal
            .approval_decision(
                operation.id,
                anchor,
                &auth,
                custodian,
                ApprovalContext::ConfirmGenesis,
            )
            .unwrap()
        else {
            panic!("no approval has been committed")
        };
        let approval = pending.sign(&root).unwrap();
        auth.accept(&approval.record).unwrap();
        let receipt = auth
            .headers()
            .iter()
            .cloned()
            .map(|header| (header, None))
            .collect::<Vec<_>>();
        journal.approve(approval.clone(), receipt.clone()).unwrap();
        journal.approve(approval.clone(), receipt).unwrap();
        let access = crate::service_policy::ServiceAccess {
            local: admin.verifying_key(),
            auth: auth.clone(),
            ledger: crate::service_policy::ServiceLedger::replay(anchor, &auth, &[]).unwrap(),
        };
        let demotion = DeviceOperation::propose_from_access(
            anchor,
            &access,
            DeviceAction::DemoteAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        assert_eq!(
            demotion.description.service_frontier_cutoff,
            Some(access.ledger.service_frontier_cutoff().unwrap())
        );
        auth.accept(&demotion.approve(anchor, &auth, &root).unwrap().record)
            .unwrap();
        assert!(!approval.effect_current(&auth));
        journal.verify(anchor).unwrap();
        let restored: OperationJournal =
            serde_json::from_str(&serde_json::to_string(&journal).unwrap()).unwrap();
        restored.verify(anchor).unwrap();
        assert_eq!(restored.entries.len(), 1);
        assert!(matches!(
            restored.approval_decision(operation.id, anchor, &auth, custodian, ApprovalContext::ConfirmGenesis).unwrap(),
            ApprovalDecision::Reuse(original) if original == &approval
        ));
        assert!(
            restored
                .approval_decision(
                    operation.id,
                    anchor,
                    &auth,
                    initiator,
                    ApprovalContext::Daily
                )
                .is_err()
        );
    }

    #[test]
    fn custody_evidence_binds_recipient_network_and_fresh_challenge() {
        let (root, admin, member, anchor, auth) = network();
        let mut before = auth.nodes();
        before.sort_by_key(|(member, _)| *member.as_bytes());
        let offer = CustodyOffer::new(
            anchor,
            &auth,
            admin.verifying_key(),
            member.verifying_key(),
            &root,
        )
        .unwrap();
        let receipt = CustodyReceipt::saved(&offer, &root, &member).unwrap();
        receipt.verify(&offer).unwrap();
        assert!(CustodyReceipt::saved(&offer, &root, &admin).is_err());
        let another = CustodyOffer::new(
            anchor,
            &auth,
            admin.verifying_key(),
            member.verifying_key(),
            &root,
        )
        .unwrap();
        assert!(receipt.verify(&another).is_err());
        let probe = CustodyProbe {
            network: anchor,
            member: member.verifying_key(),
            member_authorization: auth
                .authorization_origin_at(member.verifying_key(), &auth.tips(), false)
                .unwrap(),
            challenge: [1; 32],
        };
        let proof = CustodyProof::sign(probe.clone(), &root).unwrap();
        proof.verify(&probe).unwrap();
        let mut fresh = probe;
        fresh.challenge[0] ^= 1;
        assert!(proof.verify(&fresh).is_err());
        let mut after = auth.nodes();
        after.sort_by_key(|(member, _)| *member.as_bytes());
        assert_eq!(
            after, before,
            "custody evidence must not change membership or roles"
        );
    }

    #[test]
    fn stopping_custody_preserves_history_and_requires_a_fresh_recipient_decision() {
        let (root, admin, member, anchor, auth) = network();
        let recipient = member.verifying_key();
        let offer =
            || CustodyOffer::new(anchor, &auth, admin.verifying_key(), recipient, &root).unwrap();
        let pending = offer();
        let completed = offer();
        let unconfirmed = offer();
        let outgoing =
            CustodyOffer::new(anchor, &auth, recipient, admin.verifying_key(), &root).unwrap();
        let mut journal = CustodyJournal::default();
        for offer in [&pending, &completed, &unconfirmed, &outgoing] {
            journal.retain(offer.clone()).unwrap();
        }
        journal.get_mut(pending.id).unwrap().accept().unwrap();
        journal.get_mut(completed.id).unwrap().accept().unwrap();
        let receipt = CustodyReceipt::saved(&completed, &root, &member).unwrap();
        journal.get_mut(completed.id).unwrap().receipt = Some(receipt.clone());
        journal.stop_received(recipient);
        journal.stop_received(recipient);
        journal.verify(anchor).unwrap();
        // A normal serialized reopen preserves the local stop, including offers
        // that had not yet been accepted when the user chose to stop custody.
        let mut reopened: CustodyJournal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        reopened.verify(anchor).unwrap();
        for id in [pending.id, unconfirmed.id] {
            let entry = reopened.get_mut(id).unwrap();
            assert!(entry.stopped);
            assert!(!entry.recipient_confirmed());
            assert!(entry.accept().is_err());
            assert!(entry.delivery().is_err());
        }
        let historical = reopened.get_mut(completed.id).unwrap();
        assert!(historical.stopped);
        assert!(historical.accept().is_err());
        assert_eq!(historical.delivery().unwrap(), Some(&receipt));
        assert_eq!(historical.receipt.as_ref(), Some(&receipt));
        assert!(!reopened.get(outgoing.id).unwrap().stopped);
        let fresh = offer();
        reopened.retain(fresh.clone()).unwrap();
        assert!(reopened.get(fresh.id).unwrap().delivery().is_err());
        reopened.get_mut(fresh.id).unwrap().accept().unwrap();
        assert!(reopened.get(fresh.id).unwrap().recipient_confirmed());
        assert_eq!(reopened.get(fresh.id).unwrap().delivery().unwrap(), None);
        reopened.verify(anchor).unwrap();
    }

    #[test]
    fn compact_journal_preserves_divergent_receipts_and_bounds_expansion() {
        let (_, _, member, anchor, auth) = network();
        let local = member.verifying_key();
        let mut journal = OperationJournal::default();
        for _ in 0..2 {
            let op =
                DeviceOperation::propose(anchor, &auth, local, DeviceAction::Leave, local).unwrap();
            let approval = op.approve(anchor, &auth, &member).unwrap();
            let mut history: ManagementRecords =
                auth.headers().iter().cloned().map(|h| (h, None)).collect();
            history.push((approval.record.clone(), None));
            journal.retain(op).unwrap();
            journal.approve(approval, history).unwrap();
        }
        let bytes = journal.storage_bytes(anchor).unwrap();
        let storage: JournalStorage =
            serde_json::from_slice(&bytes[COMPACT_JOURNAL.len()..]).unwrap();
        assert_eq!(storage.originals.len(), auth.headers().len() + 2);
        assert_eq!(storage.edges.len(), storage.originals.len());
        assert!(OperationJournal::from_storage_bytes(anchor, &bytes, 1).is_err());
        let restored = OperationJournal::from_storage_bytes(anchor, &bytes, 1024 * 1024).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &restored.entries[0].receipt_history[0],
            &restored.entries[1].receipt_history[0]
        ));
        let portable = super::PortableHistory {
            records: restored.entries[0].receipt_history(),
            operations: restored,
        };
        let encoded = serde_json::to_vec(&portable).unwrap();
        let packed: JournalStorage = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(packed.originals.len(), storage.originals.len());
        let reopened: super::PortableHistory = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(reopened.records, portable.records);
        reopened.operations.verify(anchor).unwrap();
        for entry in &journal.entries {
            assert_eq!(
                reopened
                    .operations
                    .get(entry.operation.id)
                    .unwrap()
                    .receipt_history(),
                entry.receipt_history()
            );
        }
    }

    #[test]
    fn daily_leave_retries_reuse_the_original_only_for_the_initiator() {
        let (_root, admin, member, anchor, mut auth) = network();
        let local = member.verifying_key();
        let other = admin.verifying_key();
        let operation =
            DeviceOperation::propose(anchor, &auth, local, DeviceAction::Leave, local).unwrap();
        let id = operation.id;
        let mut journal = OperationJournal::default();
        journal.retain(operation).unwrap();
        assert!(
            journal
                .approval_decision(id, anchor, &auth, other, ApprovalContext::Daily)
                .is_err()
        );
        assert!(
            journal
                .approval_decision(id, anchor, &auth, local, ApprovalContext::ConfirmGenesis)
                .is_err()
        );
        let ApprovalDecision::SignDaily(pending) = journal
            .approval_decision(id, anchor, &auth, local, ApprovalContext::Daily)
            .unwrap()
        else {
            panic!("a new ordinary leave is signed by the initiator")
        };
        let approval = pending.sign(&member).unwrap();
        auth.accept(&approval.record).unwrap();
        let history = auth.headers().iter().cloned().map(|r| (r, None)).collect();
        journal.approve(approval.clone(), history).unwrap();
        let reopened: OperationJournal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        reopened.verify(anchor).unwrap();
        for context in [ApprovalContext::Daily, ApprovalContext::ConfirmGenesis] {
            assert!(
                matches!(reopened.approval_decision(id, anchor, &auth, local, context).unwrap(),
                    ApprovalDecision::Reuse(original) if original == &approval
                )
            );
        }
        assert!(
            reopened
                .approval_decision(id, anchor, &auth, other, ApprovalContext::Daily)
                .is_err()
        );
    }

    #[test]
    fn another_operation_or_a_damaged_signature_cannot_supply_a_retry() {
        let (root, admin, member, anchor, auth) = network();
        let local = admin.verifying_key();
        let propose = || {
            DeviceOperation::propose(
                anchor,
                &auth,
                local,
                DeviceAction::AppointAdministrator,
                member.verifying_key(),
            )
            .unwrap()
        };
        let first = propose();
        let another = propose();
        let id = first.id;
        let other_id = another.id;
        let signed = first.approve(anchor, &auth, &root).unwrap();
        let mut journal = OperationJournal::default();
        journal.retain(first).unwrap();
        journal.retain(another).unwrap();
        // Exercise the decision on mismatched and corrupt persisted entries.
        journal.entries[1].approval = Some(signed.clone());
        assert!(
            journal
                .approval_decision(
                    other_id,
                    anchor,
                    &auth,
                    local,
                    ApprovalContext::ConfirmGenesis
                )
                .is_err()
        );
        let mut corrupt = signed;
        corrupt.signature[0] ^= 1;
        journal.entries[0].approval = Some(corrupt);
        assert!(
            journal
                .approval_decision(id, anchor, &auth, local, ApprovalContext::ConfirmGenesis)
                .is_err()
        );
    }

    #[test]
    fn daily_departure_registers_the_same_original_for_delivery_after_reopen() {
        let (_, admin, member, anchor, mut auth) = network();
        let local = member.verifying_key();
        let history: ManagementRecords = auth
            .headers()
            .iter()
            .cloned()
            .map(|header| (header, None))
            .collect();
        let mut journal = OperationJournal::default();
        assert!(
            journal
                .record_daily_departure(&auth, &admin, history.clone())
                .is_err()
        );
        assert!(
            journal
                .record_daily_departure(&auth, &member, Vec::new())
                .is_err()
        );
        assert!(journal.entries.is_empty());

        let approval = journal
            .record_daily_departure(&auth, &member, history)
            .unwrap();
        assert!(journal.pending_departure(local, &auth).is_none());
        auth.accept(&approval.record).unwrap();
        assert!(auth.target_access(local).is_none());

        let bytes = journal.storage_bytes(anchor).unwrap();
        let mut reopened =
            OperationJournal::from_storage_bytes(anchor, &bytes, usize::MAX).unwrap();
        let entry = reopened.pending_departure(local, &auth).unwrap();
        assert_eq!(entry.approval.as_ref(), Some(&approval));
        assert_eq!(
            entry.receipt_history().last(),
            Some(&(approval.record.clone(), None))
        );
        assert!(
            reopened
                .pending_departure(admin.verifying_key(), &auth)
                .is_none()
        );

        // A lost save receipt leaves the same record pending. Accept the
        // eventual acknowledgement for that exact approved original only.
        assert!(
            reopened
                .confirm_departure_delivery(
                    local,
                    approval.operation.id,
                    anchor.genesis,
                    admin.verifying_key(),
                )
                .is_err()
        );
        assert!(reopened.pending_departure(local, &auth).is_some());
        reopened
            .confirm_departure_delivery(
                local,
                approval.operation.id,
                approval.record_id(),
                admin.verifying_key(),
            )
            .unwrap();
        assert!(reopened.pending_departure(local, &auth).is_none());
    }

    #[test]
    fn old_leave_does_not_match_a_later_membership_episode() {
        use crate::migration_progress::SourceExit;

        let (_root, admin, member, anchor, mut auth) = network();
        let local = member.verifying_key();
        let leave =
            DeviceOperation::propose(anchor, &auth, local, DeviceAction::Leave, local).unwrap();
        let approval = leave.approve(anchor, &auth, &member).unwrap();
        let mut journal = OperationJournal::default();
        journal.retain(leave).unwrap();
        auth.accept(&approval.record).unwrap();
        let history = auth
            .headers()
            .iter()
            .cloned()
            .map(|header| (header, None))
            .collect();
        journal.approve(approval.clone(), history).unwrap();
        assert!(approval.effect_current(&auth));
        assert_eq!(
            journal.migration_departure(local, &auth),
            SourceExit::PendingDelivery {
                record: approval.record_id(),
            }
        );
        assert!(journal.pending_departure(local, &auth).is_some());
        let mut delivered = journal.clone();
        delivered
            .confirm_departure_delivery(
                local,
                approval.operation.id,
                approval.record_id(),
                admin.verifying_key(),
            )
            .unwrap();
        assert_eq!(
            delivered.migration_departure(local, &auth),
            SourceExit::Delivered {
                record: approval.record_id(),
                recipient: admin.verifying_key(),
            }
        );

        let rejoin = record(
            &admin,
            anchor.root,
            GroupAction::Add {
                member: GroupMember::Individual(local),
                access: Access::read(),
            },
            auth.tips(),
            3,
        );
        auth.accept(&rejoin).unwrap();
        assert!(!approval.effect_current(&auth));
        let removal = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::RemoveMember,
            local,
        )
        .unwrap()
        .approve(anchor, &auth, &admin)
        .unwrap();
        auth.accept(&removal.record).unwrap();
        assert!(removal.effect_current(&auth));
        assert!(!approval.effect_current(&auth));
        assert_eq!(
            journal.migration_departure(local, &auth),
            SourceExit::MembershipAlreadyEnded
        );
        assert!(journal.pending_departure(local, &auth).is_none());
        assert_eq!(
            delivered.migration_departure(local, &auth),
            SourceExit::MembershipAlreadyEnded
        );
    }
}

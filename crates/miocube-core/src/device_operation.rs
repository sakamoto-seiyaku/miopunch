//! Action-specific device decisions shared by Native and Browser hosts.
//!
//! A request is a description, never a bearer or an elevation window. A signed
//! approval binds its complete description to exactly one management record.

pub use miocube_types::device::DeviceAction;

use std::io;

use p2panda_auth::{
    Access, GroupsExtensionArgs,
    group::{GroupAction, GroupMember},
};
use p2panda_core::{Hash, Header, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{
    management_action::ManagementAction,
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
    service_protocol::ManagementRecords,
};

pub const DEVICE_ALPN: &[u8] = b"miopunch/device-management/1";
/// A result-only scope remains usable after the initiator's own departure.
pub const DEVICE_RESULT_ALPN: &[u8] = b"miopunch/device-result/1";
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
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceOperation {
    pub id: Hash,
    pub description: OperationDescription,
}

impl DeviceOperation {
    pub fn propose(
        network: NetworkAnchor,
        auth: &ManagementAuth,
        initiator: VerifyingKey,
        action: DeviceAction,
        target: VerifyingKey,
    ) -> io::Result<Self> {
        let target_role = DeviceRole::of(auth, target).ok_or_else(rejected)?;
        let description = OperationDescription {
            network,
            nonce: rand::random(),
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
        matches!(
            self.description.action,
            DeviceAction::AppointAdministrator | DeviceAction::DemoteAdministrator
        ) || self.description.target_role == DeviceRole::Administrator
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
        if self.requires_genesis() && author.verifying_key() != network.root
            || !self.requires_genesis() && author.verifying_key() != self.description.initiator
            || auth.has_author_log_id(author.verifying_key(), self.description.nonce)
        {
            return Err(rejected());
        }
        let record = Header::<ManagementExtension>::builder()
            .build(
                author,
                ManagementExtension {
                    version: 1,
                    log_id: self.description.nonce,
                    group: GroupsExtensionArgs {
                        group_id: network.root,
                        action: self.management_action().group_action(self.current_access()),
                        dependencies: auth.tips(),
                    },
                },
            )
            .encode();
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
        if header.extensions.log_id != expected.description.nonce
            || header.extensions.group.group_id != network.root
            || header.extensions.group.action
                != expected
                    .management_action()
                    .group_action(expected.current_access())
            || expected.requires_genesis() && header.verifying_key != network.root
            || !expected.requires_genesis()
                && header.verifying_key != expected.description.initiator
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
    let mut statement = b"miopunch/device-operation-approval/1\0".to_vec();
    statement.extend(serde_json::to_vec(&(operation, record))?);
    Ok(statement)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OperationEntry {
    pub operation: DeviceOperation,
    pub approval: Option<DeviceApproval>,
    #[serde(default)]
    pub receipt_history: ManagementRecords,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_delivery_recipient: Option<VerifyingKey>,
}
impl OperationEntry {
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

    /// Queries of an existing result are valid for both ordinary and genesis
    /// actions. Only a new genesis decision belongs on the confirm interface.
    pub fn confirmation(&self) -> io::Result<Option<&DeviceApproval>> {
        if self.approval.is_none() && !self.operation.requires_genesis() {
            return Err(rejected());
        }
        Ok(self.approval.as_ref())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct OperationJournal {
    pub entries: Vec<OperationEntry>,
}
impl OperationJournal {
    pub fn verify(&self, network: NetworkAnchor) -> io::Result<()> {
        if self.entries.len() > MAX_OPERATIONS {
            return Err(rejected());
        }
        let mut ids = std::collections::BTreeSet::new();
        for entry in &self.entries {
            entry.operation.check_description(network)?;
            if !ids.insert(entry.operation.id) {
                return Err(rejected());
            }
            if let Some(approval) = &entry.approval {
                approval.verify(&entry.operation, network)?;
                let auth = ManagementAuth::replay_records(network, &entry.receipt_history)
                    .map_err(io::Error::other)?;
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
    pub fn approve(
        &mut self,
        approval: DeviceApproval,
        history: ManagementRecords,
    ) -> io::Result<()> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.operation.id == approval.operation.id)
            .ok_or_else(rejected)?;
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
        entry.receipt_history = history;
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
    use crate::{
        credential_custody::{
            CustodyJournal, CustodyOffer, CustodyProbe, CustodyProof, CustodyReceipt,
        },
        device_operation::{DeviceAction, DeviceOperation, OperationJournal},
        management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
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
        assert!(operation.check_current(anchor, &auth).is_err());
        assert!(operation.approve(anchor, &auth, &root).is_err());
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
        let approval = operation.approve(anchor, &auth, &root).unwrap();
        let original = approval.record_id();
        let mut journal = OperationJournal::default();
        journal.retain(operation.clone()).unwrap();
        auth.accept(&approval.record).unwrap();
        let receipt = auth
            .headers()
            .iter()
            .cloned()
            .map(|header| (header, None))
            .collect::<Vec<_>>();
        journal.approve(approval.clone(), receipt.clone()).unwrap();
        journal.approve(approval.clone(), receipt).unwrap();
        let demotion = DeviceOperation::propose(
            anchor,
            &auth,
            admin.verifying_key(),
            DeviceAction::DemoteAdministrator,
            member.verifying_key(),
        )
        .unwrap();
        auth.accept(&demotion.approve(anchor, &auth, &root).unwrap().record)
            .unwrap();
        assert!(!approval.effect_current(&auth));
        assert_eq!(
            journal
                .get(operation.id)
                .unwrap()
                .approval
                .as_ref()
                .unwrap()
                .record_id(),
            original
        );
        journal.verify(anchor).unwrap();
        let restored: OperationJournal =
            serde_json::from_str(&serde_json::to_string(&journal).unwrap()).unwrap();
        restored.verify(anchor).unwrap();
        assert_eq!(restored.entries.len(), 1);
        assert_eq!(
            restored
                .get(operation.id)
                .unwrap()
                .approval
                .as_ref()
                .unwrap()
                .record_id(),
            original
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
    fn confirmation_queries_share_ordinary_and_genesis_result_eligibility() {
        let (_root, _admin, member, anchor, auth) = network();
        let operation = DeviceOperation::propose(
            anchor,
            &auth,
            member.verifying_key(),
            DeviceAction::Leave,
            member.verifying_key(),
        )
        .unwrap();
        let mut journal = OperationJournal::default();
        journal.retain(operation.clone()).unwrap();
        assert!(journal.get(operation.id).unwrap().confirmation().is_err());
        let approval = operation.approve(anchor, &auth, &member).unwrap();
        let mut completed_auth = auth.clone();
        completed_auth.accept(&approval.record).unwrap();
        let history = completed_auth
            .headers()
            .iter()
            .cloned()
            .map(|r| (r, None))
            .collect();
        journal.approve(approval.clone(), history).unwrap();
        let reopened: OperationJournal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        reopened.verify(anchor).unwrap();
        assert_eq!(
            reopened.get(operation.id).unwrap().confirmation().unwrap(),
            Some(&approval)
        );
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

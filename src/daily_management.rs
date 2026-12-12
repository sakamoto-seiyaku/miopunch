//! One explicit local confirmation can author one root-signed management record.
//! Remote receipt and durable replay continue to use the causal verifier.
use std::time::{Duration, Instant};

use p2panda_auth::{Access, GroupsExtensionArgs};
use p2panda_core::{Hash, SigningKey, VerifyingKey};
use thiserror::Error;

use crate::admission_rotation_wire::CommitConsent;
use crate::device_operation::{
    ApprovalContext, ApprovalDecision, DeviceApproval, OperationJournal,
};
use crate::genesis_recovery::GenesisCredential;
use crate::management_auth::{GenesisConfirmation, ManagementAuth, ManagementExtension};
use crate::management_store::{ManagementRecord, StoreError};
use crate::native_client::ClientError;
use crate::native_network::{NativeNetwork, NodeError};
use crate::recovery_card::RecoveryCard;

pub use crate::management_action::ManagementAction;

/// A committed record and the local effective view at return time. Later
/// causal correction may change that view; this is not global finality.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagementResult {
    pub record: Hash,
    pub action: ManagementAction,
    pub effective_access: Option<Access>,
}

#[derive(Debug, Error)]
pub enum ManagementError {
    #[error("management session belongs to another node instance or has ended")]
    InvalidSession,
    #[error("the exact genesis operation must be confirmed")]
    ElevationRequired,
    #[error("genesis credential does not match this network and canonical Create")]
    InvalidCredential,
    #[error("confirmation timeout must be between zero (exclusive) and 60 seconds")]
    InvalidWindow,
    #[error("management validation or storage failed: {0}")]
    Store(#[from] StoreError),
    #[error("management application failed: {0}")]
    Node(#[from] NodeError),
}

struct PendingManagement {
    confirmation: GenesisConfirmation,
    deadline: Instant,
}

/// A local, non-cloneable session tied to one open instance of a node.
pub struct ManagementSession {
    node_instance: [u8; 16],
    ended: bool,
    management: Option<PendingManagement>,
    // Once a rotation has started, its confirmation may wait for durable ACKs.
    // It signs at most one completion of this exact proposal.
    pub(crate) rotation: Option<CommitConsent>,
}

impl ManagementSession {
    pub fn exit_genesis_elevation(&mut self) {
        self.management = None;
        self.rotation = None;
    }

    pub fn end(&mut self) {
        self.exit_genesis_elevation();
        self.ended = true;
    }
}

impl NativeNetwork {
    pub(crate) fn checked_genesis_key(
        &self,
        credential: GenesisCredential,
    ) -> Result<SigningKey, ManagementError> {
        if credential.anchor() != self.anchor {
            return Err(ManagementError::InvalidCredential);
        }
        Ok(credential.into_signing_key())
    }

    /// Materialize one journal decision without installing a credential in a session.
    pub(crate) fn device_approval(
        &self,
        journal: &OperationJournal,
        id: Hash,
        auth: &ManagementAuth,
        context: ApprovalContext,
        card: Option<&RecoveryCard>,
    ) -> Result<DeviceApproval, ClientError> {
        Ok(
            match journal.approval_decision(
                id,
                self.anchor,
                auth,
                self.node_key.verifying_key(),
                context,
            )? {
                ApprovalDecision::Reuse(approval) => approval.clone(),
                ApprovalDecision::SignDaily(pending) => pending.sign(&self.node_key)?,
                ApprovalDecision::SignGenesis(pending) => {
                    let root = if let Some(card) = card {
                        if card.anchor() != self.anchor {
                            return Err("card belongs to another network".into());
                        }
                        SigningKey::from_bytes(&card.credential().0)
                    } else {
                        self.saved_genesis_credential()?.root
                    };
                    pending.sign(&root)?
                }
            },
        )
    }

    pub fn begin_management_session(&self) -> ManagementSession {
        ManagementSession {
            node_instance: self.management_instance,
            ended: false,
            management: None,
            rotation: None,
        }
    }

    pub(crate) fn check_management_session(
        &self,
        session: &ManagementSession,
    ) -> Result<(), ManagementError> {
        if session.ended || session.node_instance != self.management_instance {
            return Err(ManagementError::InvalidSession);
        }
        Ok(())
    }

    /// Confirm only this action, target and current target grant on this network.
    /// The timeout bounds the interaction before the first execution attempt.
    pub fn confirm_genesis_action(
        &self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        action: ManagementAction,
        timeout: Duration,
    ) -> Result<(), ManagementError> {
        self.check_management_session(session)?;
        session.management = None;
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(ManagementError::InvalidWindow);
        }
        let author = self.checked_genesis_key(credential)?;
        let current = self.management_target_access(action.target());
        let fingerprint = self.action_fingerprint(action, current)?;
        let confirmation = GenesisConfirmation::new(self.anchor, fingerprint, author)
            .ok_or(ManagementError::InvalidCredential)?;
        session.management = Some(PendingManagement {
            confirmation,
            deadline: Instant::now() + timeout,
        });
        Ok(())
    }

    /// Check a prerequisite for this exact management action without signing.
    /// Only `manage` can consume it to author the record.
    pub fn management_confirmation_matches(
        &self,
        session: &ManagementSession,
        action: ManagementAction,
    ) -> bool {
        let Some(pending) = session.management.as_ref() else {
            return false;
        };
        if self.check_management_session(session).is_err() || pending.deadline <= Instant::now() {
            return false;
        }
        let current = self.management_target_access(action.target());
        self.action_fingerprint(action, current)
            .is_ok_and(|fingerprint| pending.confirmation.matches(self.anchor, fingerprint))
    }

    fn management_target_access(&self, target: VerifyingKey) -> Option<Access> {
        self.store
            .nodes()
            .into_iter()
            .find_map(|(node, access)| (node == target).then_some(access))
    }

    fn action_fingerprint(
        &self,
        action: ManagementAction,
        current_access: Option<Access>,
    ) -> Result<Hash, StoreError> {
        let target = action.target();
        let current_grant = current_access.as_ref().and_then(|access| {
            let auth = self.store.authorization();
            auth.authorization_origin_at(target, &auth.tips(), *access == Access::manage())
        });
        let operation = action.group_action(current_access.clone());
        let bytes = p2panda_core::cbor::encode_cbor(&(
            "miopunch/genesis-management-confirmation/1",
            self.anchor,
            operation,
            current_access,
            current_grant,
        ))?;
        Ok(Hash::digest(bytes))
    }

    /// Author against verified current causal heads, preflight with the same
    /// policy as receipt/replay, then durably ingest and apply. A local session
    /// never substitutes for the signed root author on a privileged record.
    pub async fn manage(
        &mut self,
        session: &mut ManagementSession,
        action: ManagementAction,
    ) -> Result<ManagementResult, ManagementError> {
        self.check_management_session(session)?;
        // Spend the handle before any asynchronous work, even if the request
        // turns out to be stale, mismatched, or cannot be committed.
        let pending = session.management.take();
        self.store.apply_ready().await?;
        self.refresh_authorization();
        let target = action.target();
        let current = self.management_target_access(target);
        let privileged = action.requires_genesis(current.clone());
        let signed_action = action.group_action(current.clone());
        let author_id = if privileged {
            self.anchor.root
        } else {
            self.node_key.verifying_key()
        };
        let confirmed = if let Some(pending) = pending {
            let expected = self.action_fingerprint(action, current.clone())?;
            if pending.deadline <= Instant::now()
                || !pending.confirmation.matches(self.anchor, expected)
            {
                return Err(ManagementError::ElevationRequired);
            }
            Some((pending, expected))
        } else if privileged {
            return Err(ManagementError::ElevationRequired);
        } else {
            None
        };
        if matches!(action, ManagementAction::AddMember(_))
            || matches!(action, ManagementAction::AppointAdministrator(_)) && current.is_none()
        {
            self.store.ensure_admissions_open().await?;
        }
        let log_id = loop {
            let candidate = rand::random();
            if !self.store.has_author_log_id(author_id, candidate) {
                break candidate;
            }
        };
        let extension = ManagementExtension {
            version: 1,
            log_id,
            group: GroupsExtensionArgs {
                group_id: self.anchor.root,
                action: signed_action,
                dependencies: self.store.tips(),
            },
        };
        let cutoff = if matches!(action, ManagementAction::DemoteAdministrator(_)) {
            Some(
                crate::native_services::NativeServices::saved_service_cutoff(self)
                    .map_err(|error| NodeError::Io(std::io::Error::other(error)))?,
            )
        } else {
            None
        };
        let header = if privileged {
            let (pending, expected) = confirmed
                .filter(|(pending, _)| pending.deadline > Instant::now())
                .ok_or(ManagementError::ElevationRequired)?;
            let author = pending
                .confirmation
                .consume(self.anchor, expected)
                .ok_or(ManagementError::ElevationRequired)?;
            extension.sign_with_service_cutoff(&author, cutoff)
        } else {
            extension.sign_with_service_cutoff(&self.node_key, None)
        }
        .map_err(StoreError::from)?;
        self.store
            .validate_local_record(&ManagementRecord::new(header.clone(), None))?;
        let record = self.ingest_management_record(&header, None).await?;
        let effective_access = self.management_target_access(target);
        Ok(ManagementResult {
            record,
            action,
            effective_access,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn management_confirmation_is_spent_on_success_and_cannot_target_another_device() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let first = SigningKey::generate().verifying_key();
        let second = SigningKey::generate().verifying_key();
        let appoint = ManagementAction::AppointAdministrator(first);
        let other = ManagementAction::AppointAdministrator(second);
        let mut session = node.begin_management_session();

        node.confirm_genesis_action(
            &mut session,
            node.saved_genesis_credential().unwrap(),
            appoint,
            Duration::from_secs(60),
        )
        .unwrap();
        let appointed = node.manage(&mut session, appoint).await.unwrap();
        assert_eq!(appointed.effective_access, Some(Access::manage()));
        assert!(matches!(
            node.manage(&mut session, appoint).await,
            Err(ManagementError::ElevationRequired)
        ));

        node.confirm_genesis_action(
            &mut session,
            node.saved_genesis_credential().unwrap(),
            appoint,
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(matches!(
            node.manage(&mut session, other).await,
            Err(ManagementError::ElevationRequired)
        ));
        assert!(matches!(
            node.manage(&mut session, appoint).await,
            Err(ManagementError::ElevationRequired)
        ));
        assert_eq!(node.management_target_access(second), None);
        node.close().await;
    }
}

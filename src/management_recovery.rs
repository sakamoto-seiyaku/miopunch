//! Durable root recovery, separate from approval and precode redemption.
//!
//! Each retry proves the original root on a fresh restricted TLS session. An
//! ordinary member forwards signed history and the current pinned secret; the
//! new device itself signs its administrator grant with the independent root.

use std::time::Duration;

use crate::control_protocol::AuthenticatedControl;
use iroh_base::{EndpointId, SecretKey};
use p2panda_auth::group::{GroupAction, GroupMember};
use p2panda_auth::{Access, GroupsExtensionArgs};
use p2panda_core::{Hash, Header, Signature, VerifyingKey};
use sqlx::Row;
use thiserror::Error;

use crate::admission_gate::ProtocolScope;
use crate::admission_proof::{AdmissionScope, AdmissionSecret};
use crate::genesis_recovery::{
    DOMAIN, RecoveryError as ProofError, SessionGuard, endpoint_key, proof_statement,
    read_control_fixed, read_control_frame, write_control_fixed, write_control_frame,
};
use crate::management_auth::ManagementExtension;
use crate::management_recovery_wire::{history_binding, receive_history, send_history};
use crate::management_store::{ManagementRecord, ManagementStore, StoreError};
use crate::manual_admission::AdmissionNode;
use crate::native_network::{NativeNetwork, NodeError};

/// A distinct wire entry leaves the earlier one-shot proof validation intact.
pub const MANAGEMENT_RECOVERY_ALPN: &[u8] = crate::management_recovery_wire::RECOVERY_ALPN;
const MAX_GRANT_BYTES: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(crate) struct RecoveryBinding {
    pub(crate) contact: EndpointId,
    pub(crate) attempt: [u8; 16],
}

impl RecoveryBinding {
    pub(crate) fn encode(self) -> [u8; 48] {
        let mut bytes = [0; 48];
        bytes[..32].copy_from_slice(self.contact.as_bytes());
        bytes[32..].copy_from_slice(&self.attempt);
        bytes
    }

    pub(crate) fn decode(bytes: &[u8; 48]) -> Result<Self, NodeError> {
        Ok(Self {
            contact: EndpointId::from_bytes(bytes[..32].try_into().unwrap())
                .map_err(|_| NodeError::InvalidData)?,
            attempt: bytes[32..].try_into().unwrap(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryRequest {
    pub target: VerifyingKey,
    pub attempt: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryStage {
    AwaitingProof,
    ProofVerified,
    AuthorizationSaved,
    Complete,
}

/// Sender Complete is an authenticated acknowledgement. Local Complete is
/// independently derived from this device's valid saved grant and pinned secret.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryProgress {
    pub request: RecoveryRequest,
    pub authorization: Option<Hash>,
    pub stage: RecoveryStage,
}

#[derive(Debug, Error)]
pub enum ManagementRecoveryError {
    #[error("management recovery identity, proof or current authorization was rejected")]
    Rejected,
    #[error("management recovery connection failed or timed out")]
    PathUnavailable,
    #[error("root proof failed: {0}")]
    Proof(#[from] ProofError),
    #[error("durable node failed: {0}")]
    Node(#[from] NodeError),
    #[error("recovery storage failed: {0}")]
    Store(#[from] StoreError),
}

impl ManagementStore {
    pub(crate) async fn export_recovery_evidence(
        &self,
    ) -> Result<Vec<crate::management_recovery_wire::RecoveryProof>, StoreError> {
        use crate::management_recovery_wire::RecoveryProof;

        let rows = sqlx::query(
            "SELECT r.target, r.attempt, r.authorization, r.proof_statement, r.proof_signature,
                    r.phase, o.tips
             FROM management_recoveries r LEFT JOIN recovery_history_offers o USING (target, attempt)
             ORDER BY r.target, r.attempt, o.tips",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut proofs: Vec<RecoveryProof> = Vec::new();
        for row in rows {
            let target: &[u8] = row.try_get("target")?;
            let attempt: &[u8] = row.try_get("attempt")?;
            let proof = match proofs.last_mut() {
                Some(proof) if proof.target.as_bytes() == target && proof.attempt == attempt => proof,
                _ => {
                    let authorization: Option<Vec<u8>> = row.try_get("authorization")?;
                    let proof = RecoveryProof {
                        target: VerifyingKey::from_bytes(target.try_into()
                            .map_err(|_| StoreError::Corrupt("invalid recovery target"))?)
                            .map_err(|_| StoreError::Corrupt("invalid recovery target"))?,
                        attempt: attempt.try_into()
                            .map_err(|_| StoreError::Corrupt("invalid recovery attempt"))?,
                        authorization: authorization.map(|b| {
                            b.try_into().map(Hash::from_bytes)
                                .map_err(|_| StoreError::Corrupt("invalid recovery grant"))
                        }).transpose()?,
                        statement: row.try_get("proof_statement")?,
                        signature: row.try_get("proof_signature")?,
                        phase: row.try_get::<i64, _>("phase")? as u8,
                        offered_tips: Vec::new(),
                    };
                    proofs.push_mut(proof)
                }
            };
            if let Some(tips) = row.try_get::<Option<&[u8]>, _>("tips")? {
                proof.offered_tips.push(p2panda_core::cbor::decode_cbor_strict(tips)?);
            }
        }
        Ok(proofs)
    }
    pub(crate) async fn import_recovery_evidence(
        &self,
        proofs: &[crate::management_recovery_wire::RecoveryProof],
    ) -> Result<(), StoreError> {
        let records = self
            .applied_records()
            .await?
            .iter()
            .map(|r| (r.header().to_vec(), r.body().map(Vec::from)))
            .collect();
        for proof in proofs {
            proof
                .verify(self.anchor(), &records)
                .map_err(|_| StoreError::Corrupt("invalid portable recovery evidence"))?;
            let mut tx = self.pool.begin().await?;
            sqlx::query("INSERT INTO management_recoveries (target,attempt,authorization,proof_statement,proof_signature,phase) VALUES (?,?,?,?,?,?)")
                .bind(proof.target.as_bytes().as_slice()).bind(proof.attempt.as_slice()).bind(proof.authorization.map(|h|h.as_bytes().to_vec()))
                .bind(&proof.statement).bind(&proof.signature).bind(i64::from(proof.phase)).execute(&mut *tx).await?;
            for tips in &proof.offered_tips {
                Self::record_recovery_offer(&mut tx, RecoveryRequest { target: proof.target, attempt: proof.attempt }, tips).await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }
    async fn recovery_result(
        &self,
        request: RecoveryRequest,
    ) -> Result<RecoveryProgress, StoreError> {
        let row = sqlx::query("SELECT authorization, phase, proof_statement, proof_signature FROM management_recoveries WHERE target = ? AND attempt = ?")
            .bind(request.target.as_bytes().as_slice()).bind(request.attempt.as_slice())
            .fetch_optional(&self.pool).await?;
        let Some(row) = row else {
            return Ok(RecoveryProgress {
                request,
                authorization: None,
                stage: RecoveryStage::AwaitingProof,
            });
        };
        let statement: Vec<u8> = row.try_get("proof_statement")?;
        let signature: Vec<u8> = row.try_get("proof_signature")?;
        let signature: [u8; 64] = signature
            .try_into()
            .map_err(|_| StoreError::Corrupt("invalid recovery signature"))?;
        self.validate_saved_proof(request, &statement, &signature)?;
        let raw: Option<Vec<u8>> = row.try_get("authorization")?;
        let authorization = raw
            .map(|bytes| {
                bytes
                    .try_into()
                    .map(Hash::from_bytes)
                    .map_err(|_| StoreError::Corrupt("invalid recovery authorization hash"))
            })
            .transpose()?;
        let phase: i64 = row.try_get("phase")?;
        let stage = match (phase, authorization.is_some()) {
            (1, false) => RecoveryStage::ProofVerified,
            (2, true) => RecoveryStage::AuthorizationSaved,
            (3, true) => RecoveryStage::Complete,
            _ => return Err(StoreError::Corrupt("invalid recovery phase")),
        };
        Ok(RecoveryProgress {
            request,
            authorization,
            stage,
        })
    }

    fn validate_saved_proof(
        &self,
        request: RecoveryRequest,
        statement: &[u8],
        signature: &[u8; 64],
    ) -> Result<(), StoreError> {
        let anchor = self.anchor();
        let start = DOMAIN.len();
        if statement.len() != start + 32 * 5
            || !statement.starts_with(DOMAIN)
            || &statement[start..start + 32] != anchor.root.as_bytes()
            || &statement[start + 32..start + 64] != anchor.genesis.as_bytes()
            || &statement[start + 64..start + 96] != request.target.as_bytes()
            || !anchor
                .root
                .verify(statement, &Signature::from_bytes(signature))
        {
            return Err(StoreError::Corrupt("saved recovery proof is invalid"));
        }
        Ok(())
    }

    /// Retain genuine signed evidence for the stage, never a trusted flag.
    /// This evidence cannot authorize a retry: the live handler first verifies
    /// a NEW exporter-bound proof for that retry's actual TLS session.
    async fn save_root_proof(
        &self,
        request: RecoveryRequest,
        statement: &[u8],
        signature: &[u8; 64],
    ) -> Result<(), StoreError> {
        self.validate_saved_proof(request, statement, signature)?;
        sqlx::query("INSERT INTO management_recoveries (target, attempt, phase, proof_statement, proof_signature) VALUES (?, ?, 1, ?, ?) ON CONFLICT(target, attempt) DO UPDATE SET proof_statement=excluded.proof_statement, proof_signature=excluded.proof_signature")
            .bind(request.target.as_bytes().as_slice()).bind(request.attempt.as_slice())
            .bind(statement).bind(signature.as_slice())
            .execute(&self.pool).await?;
        Ok(())
    }

    async fn record_recovery_offer(
        connection: &mut sqlx::SqliteConnection,
        request: RecoveryRequest,
        tips: &[Hash],
    ) -> Result<(), StoreError> {
        sqlx::query("INSERT OR IGNORE INTO recovery_history_offers(target, attempt, tips) VALUES (?, ?, ?)")
            .bind(request.target.as_bytes().as_slice()).bind(request.attempt.as_slice())
            .bind(p2panda_core::cbor::encode_cbor(&tips)?)
            .execute(connection).await?;
        Ok(())
    }

    async fn offered_recovery_history(&self, request: RecoveryRequest, tips: &[Hash]) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM recovery_history_offers WHERE target=? AND attempt=? AND tips=?)")
            .bind(request.target.as_bytes().as_slice()).bind(request.attempt.as_slice())
            .bind(p2panda_core::cbor::encode_cbor(&tips)?)
            .fetch_one(&self.pool).await?)
    }

    /// Persist the exact signed grant and result atomically, before application
    /// or sending. A restarted device resumes these bytes, never another Add.
    async fn save_recovery_grant(
        &self,
        request: RecoveryRequest,
        record: &ManagementRecord,
    ) -> Result<Hash, StoreError> {
        let id = Hash::digest(record.header());
        let existing = self.recovery_result(request).await?;
        if let Some(old) = existing.authorization {
            if old != id {
                return Err(StoreError::Corrupt("recovery result changed"));
            }
            if self.get_record(id).await?.as_ref() != Some(record)
                || !self.administrator_authorization_valid(id, request.target)
            {
                return Err(StoreError::Corrupt("saved recovery grant is invalid"));
            }
            return Ok(id);
        }
        // Retry or a verified relay history can already contain these exact
        // signed bytes. Rechecking their current authority is required; feeding
        // an applied sequence-zero operation through NEW authoring preflight
        // would correctly fail append-only log continuity.
        if let Some(applied) = self.get_record(id).await? {
            if applied != *record || !self.administrator_authorization_valid(id, request.target) {
                return Err(StoreError::Corrupt("relayed recovery grant is invalid"));
            }
        } else {
            self.validate_local_record(record)?;
        }
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE management_recoveries SET authorization = ?, phase = 2 WHERE target = ? AND attempt = ? AND authorization IS NULL")
            .bind(id.as_bytes().as_slice()).bind(request.target.as_bytes().as_slice())
            .bind(request.attempt.as_slice()).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(StoreError::Corrupt("root proof is absent"));
        }
        let header = record.verify_complete(self.anchor())?;
        Self::insert_record(&mut tx, &header, record.header(), record.body()).await?;
        sqlx::query("DELETE FROM recovery_history_offers WHERE target=? AND attempt=?")
            .bind(request.target.as_bytes().as_slice()).bind(request.attempt.as_slice())
            .execute(&mut *tx).await?;
        tx.commit().await?;
        #[cfg(feature = "replica-test-hooks")]
        self.observe(crate::management_store::RecordCheckpoint::RecoveryGrantCommitted);
        Ok(id)
    }

    async fn complete_recovery(&self, progress: RecoveryProgress) -> Result<(), StoreError> {
        let authorization = progress
            .authorization
            .ok_or(StoreError::Corrupt("recovery has no grant"))?;
        let changed = sqlx::query("UPDATE management_recoveries SET phase = 3 WHERE target = ? AND attempt = ? AND authorization = ?")
            .bind(progress.request.target.as_bytes().as_slice()).bind(progress.request.attempt.as_slice())
            .bind(authorization.as_bytes().as_slice()).execute(&self.pool).await?;
        if changed.rows_affected() != 1 {
            return Err(StoreError::Corrupt("recovery result changed"));
        }
        Ok(())
    }
}

impl NativeNetwork {
    /// Historical completion permits switching to a fresh ordinary request;
    /// it grants no current membership. Reopening that request may have lost
    /// its secret, so the completed durable stage remains usable only alongside
    /// the actual original root proof and applied, signed grant for this node.
    pub(crate) async fn has_completed_root_recovery(
        &self,
        binding: RecoveryBinding,
    ) -> Result<bool, StoreError> {
        let request = RecoveryRequest {
            target: self.node_key.verifying_key(),
            attempt: binding.attempt,
        };
        let progress = self.store.recovery_result(request).await?;
        let Some(id) = progress.authorization else {
            return Ok(false);
        };
        let Some(record) = self.store.get_record(id).await? else {
            return Ok(false);
        };
        let header = Header::<ManagementExtension>::decode(record.header())
            .map_err(|_| StoreError::Corrupt("invalid historical recovery grant"))?;
        if header.verifying_key != self.anchor.root
            || header.seq_num != 0
            || header.backlink.is_some()
            || !matches!(&header.extensions.group.action,
                GroupAction::Add { member: GroupMember::Individual(node), access }
                    if *node == request.target && *access == Access::manage())
        {
            return Ok(false);
        }
        if progress.stage == RecoveryStage::Complete {
            return Ok(true);
        }
        let Some(secret) = &self.secret else {
            return Ok(false);
        };
        self.store
            .current_admission_matches(&self.scope, &secret.fingerprint(&self.scope))
            .await
    }

    pub(crate) async fn seal_completed_root_recovery(
        &self,
        binding: RecoveryBinding,
    ) -> Result<(), StoreError> {
        let request = RecoveryRequest {
            target: self.node_key.verifying_key(),
            attempt: binding.attempt,
        };
        self.store
            .complete_recovery(self.store.recovery_result(request).await?)
            .await
    }

    fn recovery_connection(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<(), ManagementRecoveryError> {
        if connection.alpn() != MANAGEMENT_RECOVERY_ALPN
            || !self.gate.allows(connection, ProtocolScope::GenesisRecovery)
        {
            return Err(ManagementRecoveryError::Rejected);
        }
        Ok(())
    }

    fn valid_recovery(&self, progress: RecoveryProgress) -> Result<Hash, ManagementRecoveryError> {
        let grant = progress
            .authorization
            .ok_or(ManagementRecoveryError::Rejected)?;
        if !self
            .store
            .administrator_authorization_valid(grant, progress.request.target)
        {
            return Err(ManagementRecoveryError::Rejected);
        }
        Ok(grant)
    }

    pub async fn recovery_progress(&self) -> Result<RecoveryProgress, ManagementRecoveryError> {
        let binding = self.recovery.ok_or(ManagementRecoveryError::Rejected)?;
        let request = RecoveryRequest {
            target: self.node_key.verifying_key(),
            attempt: binding.attempt,
        };
        let mut progress = self.store.recovery_result(request).await?;
        if progress.authorization.is_some() {
            self.valid_recovery(progress)?;
            progress.stage = if self.secret.is_some() {
                RecoveryStage::Complete
            } else {
                RecoveryStage::AuthorizationSaved
            };
        }
        Ok(progress)
    }

    /// Current durable relay result, without giving a query the authority to
    /// approve anything. A removed/demoted result is no longer a valid delivery.
    pub async fn served_management_recovery(
        &mut self,
        request: RecoveryRequest,
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        self.store.apply_ready().await?;
        self.refresh_authorization();
        let progress = self.store.recovery_result(request).await?;
        if progress.authorization.is_some() {
            self.valid_recovery(progress)?;
        }
        Ok(progress)
    }

    pub async fn restore_management(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        let (_permit, _session) = SessionGuard::begin(connection)?;
        tokio::time::timeout(TIMEOUT, self.restore_management_inner(connection))
            .await
            .unwrap_or(Err(ManagementRecoveryError::PathUnavailable))
    }

    async fn restore_management_inner(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        self.store.ensure_admissions_open().await?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        self.recovery_connection(connection)?;
        let binding = self.recovery.ok_or(ManagementRecoveryError::Rejected)?;
        if connection.remote_id() != binding.contact {
            return Err(ManagementRecoveryError::Rejected);
        }
        let credential = self.saved_genesis_credential()?;
        let local = SecretKey::from_bytes(self.node_key.as_bytes()).public();
        let request = RecoveryRequest {
            target: self.node_key.verifying_key(),
            attempt: binding.attempt,
        };
        let statement = proof_statement(connection, self.anchor, local, binding.contact)?;
        let exchange = connection
            .open_control_exchange()
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        let signature = credential.root.sign(&statement).to_bytes();
        write_control_fixed(&exchange, &signature)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        write_control_fixed(&exchange, &request.attempt)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;

        let history_binding = history_binding(self.anchor, binding.contact, binding.attempt);
        let previous = self.store.admission_history_checkpoint().await?;
        let store = &self.store;
        let (server_grant, raw, auth) = receive_history::<Option<Hash>, _>(
            &exchange,
            history_binding,
            previous,
            |checkpoint| async move {
                store
                    .save_admission_history(&checkpoint)
                    .await
                    .map_err(std::io::Error::other)
            },
        )
        .await
        .map_err(recovery_history_error)?;
        let contact = endpoint_key(binding.contact)?;
        if !auth.nodes().iter().any(|(id, _)| *id == contact) {
            return Err(ManagementRecoveryError::Rejected);
        }
        if let Some(grant) = server_grant {
            if !auth.administrator_authorization_valid(grant, request.target) {
                return Err(ManagementRecoveryError::Rejected);
            }
        }
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::RecoveryHistoryVerified);
        self.store
            .save_root_proof(request, &statement, &signature)
            .await?;
        let offered_tips = auth.tips();
        self.store.apply_verified_history(&raw, auth).await?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        if !self.is_member(contact) {
            return Err(ManagementRecoveryError::Rejected);
        }
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::RecoveryHistorySaved);
        let previous = self.store.recovery_result(request).await?;
        let grant = match previous.authorization.or(server_grant) {
            Some(id) => {
                if server_grant.is_some_and(|server| server != id) {
                    return Err(ManagementRecoveryError::Rejected);
                }
                self.store
                    .get_record(id)
                    .await?
                    .ok_or(ManagementRecoveryError::Rejected)?
            }
            None => {
                let log_id = loop {
                    let log = rand::random();
                    if !self.store.has_author_log_id(self.anchor.root, log) {
                        break log;
                    }
                };
                ManagementRecord::new(
                    Header::<ManagementExtension>::builder()
                        .build(
                            &credential.root,
                            ManagementExtension {
                                version: 1,
                                log_id,
                                group: GroupsExtensionArgs {
                                    group_id: self.anchor.root,
                                    action: GroupAction::Add {
                                        member: GroupMember::Individual(request.target),
                                        access: Access::manage(),
                                    },
                                    dependencies: offered_tips,
                                },
                            },
                        )
                        .encode(),
                    None,
                )
            }
        };
        let grant_id = self.store.save_recovery_grant(request, &grant).await?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        self.valid_recovery(self.store.recovery_result(request).await?)?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::AuthorizationSaved);
        write_control_frame(&exchange, grant.header()).await?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::AuthorizationSent);
        let mut acknowledged = [0; 32];
        read_control_fixed(&exchange, &mut acknowledged)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        if acknowledged != *grant_id.as_bytes() {
            return Err(ManagementRecoveryError::Rejected);
        }
        write_control_fixed(&exchange, b"AUTH")
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::AuthorizationAcknowledged);
        let mut material = [0; 40];
        read_control_fixed(&exchange, &mut material)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::SecretReceived);
        self.valid_recovery(self.store.recovery_result(request).await?)?;
        self.save_admission_material(
            AdmissionScope::new(
                *self.anchor.root.as_bytes(),
                u64::from_be_bytes(material[..8].try_into().unwrap()),
            ),
            AdmissionSecret::from_saved(material[8..].try_into().unwrap()),
        )
        .await?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::SecretSaved);
        self.store
            .complete_recovery(self.store.recovery_result(request).await?)
            .await?;
        write_control_fixed(&exchange, b"SAVE")
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::CompletionSent);
        exchange
            .finish_send()
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        let mut done = [0; 4];
        read_control_fixed(&exchange, &mut done)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        if &done != b"DONE" {
            return Err(ManagementRecoveryError::Rejected);
        }
        self.store.clear_admission_history().await?;
        self.recovery_progress().await
    }

    pub async fn serve_management_recovery(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        Self::serve_recovery_exchange(AdmissionNode::Direct(self), connection).await
    }

    pub(crate) async fn serve_recovery_exchange(
        owner: AdmissionNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        let (_permit, _session) = SessionGuard::begin(connection)?;
        tokio::time::timeout(
            TIMEOUT,
            Self::serve_management_recovery_inner(owner, connection),
        )
        .await
        .unwrap_or(Err(ManagementRecoveryError::PathUnavailable))
    }

    async fn recovery_provider_secret(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        scope: &AdmissionScope,
    ) -> Result<&AdmissionSecret, ManagementRecoveryError> {
        self.recovery_connection(connection)?;
        let local = self.node_key.verifying_key();
        if !self.is_member(local) || local == self.anchor.root || &self.scope != scope {
            return Err(ManagementRecoveryError::Rejected);
        }
        self.store.ensure_admissions_open().await?;
        let secret = self
            .secret
            .as_ref()
            .ok_or(ManagementRecoveryError::Rejected)?;
        if !self
            .store
            .current_admission_matches(scope, &secret.fingerprint(scope))
            .await?
        {
            return Err(ManagementRecoveryError::Rejected);
        }
        Ok(secret)
    }

    async fn serve_management_recovery_inner(
        mut owner: AdmissionNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RecoveryProgress, ManagementRecoveryError> {
        let (anchor, scope, statement) = {
            let mut node = owner.lock().await;
            node.store.ensure_admissions_open().await?;
            node.store.apply_ready().await?;
            node.refresh_authorization();
            node.recovery_provider_secret(connection, &node.scope)
                .await?;
            let local = SecretKey::from_bytes(node.node_key.as_bytes()).public();
            let statement =
                proof_statement(connection, node.anchor, connection.remote_id(), local)?;
            (node.anchor, node.scope.clone(), statement)
        };
        let exchange = connection
            .accept_control_exchange()
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        let mut signature = [0; 64];
        read_control_fixed(&exchange, &mut signature)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        if !anchor
            .root
            .verify(&statement, &Signature::from_bytes(&signature))
        {
            return Err(ManagementRecoveryError::Rejected);
        }
        let mut attempt = [0; 16];
        read_control_fixed(&exchange, &mut attempt)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        let request = RecoveryRequest {
            target: endpoint_key(connection.remote_id())?,
            attempt,
        };
        {
            let (records, authorization) = {
                let mut node = owner.lock().await;
                // Finish any cancelled caller's pending publication so the
                // offered tips and the originals below describe one snapshot.
                node.store.apply_ready().await?;
                node.recovery_provider_secret(connection, &scope).await?;
                node.store
                    .save_root_proof(request, &statement, &signature)
                    .await?;
                #[cfg(feature = "replica-test-hooks")]
                node.store
                    .observe(crate::management_store::RecordCheckpoint::RecoveryProofSaved);
                let progress = node.store.recovery_result(request).await?;
                if progress.authorization.is_some() {
                    node.valid_recovery(progress)?;
                } else {
                    let tips = node.store.tips();
                    let mut connection = node.store.pool.acquire().await.map_err(StoreError::from)?;
                    ManagementStore::record_recovery_offer(&mut connection, request, &tips).await?;
                }
                let records = node
                    .store
                    .applied_records()
                    .await?
                    .into_iter()
                    .map(|record| (record.header, record.body))
                    .collect();
                (records, progress.authorization)
            };
            send_history(&exchange, anchor, &records, &authorization)
                .await
                .map_err(recovery_history_error)?;
        }
        let grant =
            ManagementRecord::new(read_control_frame(&exchange, MAX_GRANT_BYTES).await?, None);
        let header = Header::<ManagementExtension>::decode(grant.header())
            .map_err(|_| ManagementRecoveryError::Rejected)?;
        if header.verifying_key != anchor.root
            || header.seq_num != 0
            || header.backlink.is_some()
            || !matches!(&header.extensions.group.action,
                GroupAction::Add { member: GroupMember::Individual(node), access }
                    if *node == request.target && *access == Access::manage())
        {
            return Err(ManagementRecoveryError::Rejected);
        }
        let (progress, grant_id) = {
            let mut node = owner.lock().await;
            node.recovery_provider_secret(connection, &scope).await?;
            // History, including another recovery, can advance while the recipient signs.
            let current = node.store.recovery_result(request).await?;
            if let Some(existing) = current.authorization {
                if Hash::digest(grant.header()) != existing {
                    return Err(ManagementRecoveryError::Rejected);
                }
                node.valid_recovery(current)?;
            } else if node.store.has_author_log_id(anchor.root, header.extensions.log_id)
                || !node.store.offered_recovery_history(request, &header.extensions.group.dependencies).await?
            {
                return Err(ManagementRecoveryError::Rejected);
            }
            let grant_id = node.store.save_recovery_grant(request, &grant).await?;
            node.store.apply_ready().await?;
            node.refresh_authorization();
            let progress = node.store.recovery_result(request).await?;
            node.valid_recovery(progress)?;
            (progress, grant_id)
        };
        write_control_fixed(&exchange, grant_id.as_bytes())
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        #[cfg(feature = "replica-test-hooks")]
        owner
            .lock()
            .await
            .store
            .observe(crate::management_store::RecordCheckpoint::AuthorizationSent);
        let mut ack = [0; 4];
        read_control_fixed(&exchange, &mut ack)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        if &ack != b"AUTH" {
            return Err(ManagementRecoveryError::Rejected);
        }
        {
            // Order the short credential release against revocation and rotation.
            // The peer's durable receipt is awaited after releasing the node.
            let node = owner.lock().await;
            node.valid_recovery(progress)?;
            let secret = node.recovery_provider_secret(connection, &scope).await?;
            let mut material = [0; 40];
            material[..8].copy_from_slice(&scope.secret_generation().to_be_bytes());
            material[8..].copy_from_slice(secret.saved_bytes());
            #[cfg(feature = "replica-test-hooks")]
            node.store
                .observe(crate::management_store::RecordCheckpoint::SecretPrepared);
            write_control_fixed(&exchange, &material)
                .await
                .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
            #[cfg(feature = "replica-test-hooks")]
            node.store
                .observe(crate::management_store::RecordCheckpoint::SecretSent);
        }
        read_control_fixed(&exchange, &mut ack)
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        if &ack != b"SAVE" {
            return Err(ManagementRecoveryError::Rejected);
        }
        let complete = {
            let node = owner.lock().await;
            #[cfg(feature = "replica-test-hooks")]
            node.store
                .observe(crate::management_store::RecordCheckpoint::CompletionAcknowledged);
            node.valid_recovery(progress)?;
            node.store.complete_recovery(progress).await?;
            #[cfg(feature = "replica-test-hooks")]
            node.store
                .observe(crate::management_store::RecordCheckpoint::DeliveryComplete);
            node.store.recovery_result(request).await?
        };
        write_control_fixed(&exchange, b"DONE")
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        exchange
            .finish_send()
            .await
            .map_err(|_| ManagementRecoveryError::PathUnavailable)?;
        // Let the recipient read DONE before closing this one-use TLS session.
        let _ = connection.revocation_handle().closed().await;
        Ok(complete)
    }
}

fn recovery_history_error(error: std::io::Error) -> ManagementRecoveryError {
    if error.kind() == std::io::ErrorKind::InvalidData {
        ManagementRecoveryError::Rejected
    } else {
        ManagementRecoveryError::PathUnavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn portable_recovery_preserves_only_the_history_offered_to_each_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(dir.path().join("provider")).await.unwrap();
        let root = node.saved_genesis_credential().unwrap().root;
        let target = p2panda_core::SigningKey::generate().verifying_key();
        // The backup stores this historical proof. Live recovery separately
        // requires a fresh proof for the current session.
        let mut statement = DOMAIN.to_vec();
        for field in [node.anchor.root.as_bytes(), node.anchor.genesis.as_bytes(),
            target.as_bytes(), node.node_key.verifying_key().as_bytes(), &[7; 32]] {
            statement.extend_from_slice(field);
        }
        let signature = root.sign(&statement).to_bytes();
        let first = RecoveryRequest { target, attempt: [1; 16] };
        let second = RecoveryRequest { target, attempt: [2; 16] };
        let first_tips = node.store.tips();
        node.store.save_root_proof(first, &statement, &signature).await.unwrap();
        {
            let mut conn = node.store.pool.acquire().await.unwrap();
            ManagementStore::record_recovery_offer(&mut conn, first, &first_tips).await.unwrap();
        }
        let mut session = node.begin_management_session();
        node.manage(&mut session, crate::daily_management::ManagementAction::AddMember(target))
            .await.unwrap();
        let later_tips = node.store.tips();
        node.store.save_root_proof(second, &statement, &signature).await.unwrap();
        {
            let mut conn = node.store.pool.acquire().await.unwrap();
            for request in [first, second] {
                ManagementStore::record_recovery_offer(&mut conn, request, &later_tips).await.unwrap();
            }
        }
        let evidence = node.store.export_recovery_evidence().await.unwrap();
        assert_eq!(evidence.len(), 2);
        let encoded = serde_json::to_vec(&evidence).unwrap();
        let mut imported = ManagementStore::open(dir.path().join("restored.sqlite"), node.anchor)
            .await.unwrap();
        for original in node.management_history().await.unwrap() {
            imported.ingest(&original).await.unwrap();
        }
        imported.apply_ready().await.unwrap();
        let evidence: Vec<_> = serde_json::from_slice(&encoded).unwrap();
        imported.import_recovery_evidence(&evidence).await.unwrap();
        assert!(imported.offered_recovery_history(first, &first_tips).await.unwrap());
        assert!(imported.offered_recovery_history(first, &later_tips).await.unwrap());
        assert!(imported.offered_recovery_history(second, &later_tips).await.unwrap());
        assert!(!imported.offered_recovery_history(second, &first_tips).await.unwrap());
        imported.close().await;
        node.close().await;
    }
}

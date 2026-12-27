//! Durable admission-secret rotation. Signed control statements contain only
//! identities, generations and credential tags; secret bytes stay in private
//! files and admitted TLS streams. Staged credentials never grant business.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "replica-test-hooks")]
use crate::admission_rotation_wire::{ACK_DOMAIN, Acknowledgement};
use crate::control_protocol::{AuthenticatedControl, ControlOwner};
use p2panda_core::{Hash, Signature, SigningKey, VerifyingKey};
use thiserror::Error;
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, timeout_at};
use zeroize::Zeroizing;

use crate::admission_gate::ProtocolScope;
use crate::admission_proof::{AdmissionScope, AdmissionSecret, BootstrapProof};
pub use crate::admission_rotation_wire::{
    ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN, RotationInitiatorConfirmation,
    RotationProgress, RotationStage,
};
use crate::admission_rotation_wire::{
    COMPLETION_QUERY, CommitConsent, CommitDecision, CompletionQuery, MAX_QUERY_PROPOSALS,
    PROPOSAL_DOMAIN, Proposal, Reconciliation, RotationExchange, RotationHistory, RoundEvidence,
    SavedRotation, Signed, TakeoverSearch, WireError, decode, encode, next_generation,
    retained_members, rotation_deadline, send_history, verify_ack, verify_completion,
    verify_proposal, wire_io,
};
use crate::daily_management::{ManagementAction, ManagementError, ManagementSession};
use crate::genesis_recovery::GenesisCredential;
use crate::management_store::{ManagementRecord, ManagementStore, StoreError};
use crate::native_network::{NativeNetwork, NodeError, write_private};

const MAX_UNRESOLVED_ROTATIONS: i64 = MAX_QUERY_PROPOSALS as i64;

/// One verified durable round together with this runtime's local consent.
#[derive(Debug)]
pub struct RotationStatus {
    pub progress: RotationProgress,
    pub activation_pending: bool,
    pub confirmation: RotationInitiatorConfirmation,
}

/// Wire-only mutations after genuine durable receipt. Available exclusively
/// to explicit fault builds; signing, transport and storage remain real.
#[cfg(feature = "replica-test-hooks")]
pub enum RotationAckFault {
    ForgedSignature,
    ForgedForwardedSignature,
    WrongIdentity(SigningKey),
    PreviousRotation,
}

enum ReceiptMode {
    Normal,
    #[cfg(feature = "replica-test-hooks")]
    Fault(RotationAckFault),
}

#[derive(Debug, Error)]
pub enum RotationError {
    #[error("rotation identity, generation, signature or current membership rejected")]
    Rejected,
    #[error("retained members still require durable acknowledgement")]
    Waiting,
    #[error("current retained membership changed; no switch was made")]
    RetainedChanged,
    #[error("too many unreconciled rotations; finish or recover a saved round before replacing it")]
    ReconciliationRequired,
    #[error("rotation connection failed; saved progress remains retryable")]
    PathUnavailable,
    #[error("rotation needs confirmation for this operation: {0}")]
    Management(#[from] ManagementError),
    #[error("rotation storage failed: {0}")]
    Store(#[from] StoreError),
    #[error("rotation node persistence failed: {0}")]
    Node(#[from] NodeError),
}

impl From<WireError> for RotationError {
    fn from(value: WireError) -> Self {
        match value {
            WireError::Rejected => Self::Rejected,
            WireError::PathUnavailable => Self::PathUnavailable,
        }
    }
}

// The low-level API already has exclusive access to the node. The SDK owns a
// shared node and borrows it only for each authorization or storage phase.
enum RotationNode<'a> {
    Exclusive(&'a mut NativeNetwork),
    Shared(&'a Mutex<NativeNetwork>),
}

enum RotationAccess<'a> {
    Exclusive(&'a mut NativeNetwork),
    Shared(MutexGuard<'a, NativeNetwork>),
}

impl RotationNode<'_> {
    async fn access(&mut self, deadline: Instant) -> Result<RotationAccess<'_>, RotationError> {
        match self {
            Self::Exclusive(node) => Ok(RotationAccess::Exclusive(node)),
            Self::Shared(node) => timeout_at(deadline, node.lock())
                .await
                .map(RotationAccess::Shared)
                .map_err(|_| RotationError::PathUnavailable),
        }
    }
}

impl Deref for RotationAccess<'_> {
    type Target = NativeNetwork;

    fn deref(&self) -> &NativeNetwork {
        match self {
            Self::Exclusive(node) => node,
            Self::Shared(node) => node,
        }
    }
}

impl DerefMut for RotationAccess<'_> {
    fn deref_mut(&mut self) -> &mut NativeNetwork {
        match self {
            Self::Exclusive(node) => node,
            Self::Shared(node) => node,
        }
    }
}

impl ManagementStore {
    pub(crate) async fn ensure_admissions_open(&self) -> Result<(), StoreError> {
        let pending: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admission_rotations WHERE completion IS NULL)
                 OR EXISTS(SELECT 1 FROM admission_rotation_activation)",
        )
        .fetch_one(&self.pool)
        .await?;
        if pending != 0 {
            return Err(StoreError::AdmissionPaused);
        }
        Ok(())
    }

    async fn decided_rotation(&self) -> Result<Option<SavedRotation>, RotationError> {
        let row = sqlx::query_as(
            "SELECT r.generation, r.proposal, r.completion FROM admission_rotation_activation a
             JOIN admission_rotations r ON r.generation=a.generation WHERE a.singleton=1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        row.map(|row| {
            let rotation = self.decode_rotation(row)?;
            rotation
                .completion
                .as_ref()
                .ok_or(RotationError::Rejected)?;
            Ok(rotation)
        })
        .transpose()
    }

    async fn activation_due(&self) -> Result<bool, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admission_rotation_activation)")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn saved_rotation(&self) -> Result<Option<SavedRotation>, RotationError> {
        Ok(self
            .rotation_projection()
            .await?
            .map(|(rotation, _)| rotation))
    }

    async fn rotation_projection(
        &self,
    ) -> Result<Option<(SavedRotation, Option<Vec<[u8; 32]>>)>, RotationError> {
        let row = sqlx::query_as("SELECT generation, proposal, completion FROM admission_rotations ORDER BY generation DESC LIMIT 1")
            .fetch_optional(&self.pool).await.map_err(StoreError::from)?;
        row.map(|row| self.decode_projection(row)).transpose()
    }

    async fn rotation_at(&self, generation: u64) -> Result<Option<SavedRotation>, RotationError> {
        let row = sqlx::query_as(
            "SELECT generation, proposal, completion FROM admission_rotations WHERE generation=?",
        )
        .bind(generation as i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        row.map(|row| self.decode_rotation(row)).transpose()
    }

    async fn pending_rotations(&self) -> Result<Vec<SavedRotation>, RotationError> {
        let rows = sqlx::query_as(
            "SELECT generation, proposal, completion FROM admission_rotations
             WHERE completion IS NULL ORDER BY generation DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)?;
        rows.into_iter()
            .map(|row| self.decode_rotation(row))
            .collect()
    }

    fn decode_rotation(
        &self,
        (generation, bytes, completion): (i64, Vec<u8>, Option<Vec<u8>>),
    ) -> Result<SavedRotation, RotationError> {
        Ok(self.decode_projection((generation, bytes, completion))?.0)
    }

    fn decode_projection(
        &self,
        (generation, bytes, completion): (i64, Vec<u8>, Option<Vec<u8>>),
    ) -> Result<(SavedRotation, Option<Vec<[u8; 32]>>), RotationError> {
        let signed = decode(&bytes)?;
        let proposal = verify_proposal(self.anchor(), &signed)?;
        if generation < 0 || generation as u64 != proposal.generation {
            return Err(RotationError::Rejected);
        }
        let result = SavedRotation::new(
            signed,
            proposal,
            completion.as_deref().map(decode).transpose()?,
        )?;
        let retained = result
            .completion
            .as_ref()
            .map(|signed| verify_completion(&result, self.anchor().root, signed))
            .transpose()?
            .map(|complete| complete.retained);
        Ok((result, retained))
    }

    async fn predecessor_completion(
        &self,
        generation: u64,
    ) -> Result<Option<(Signed, Signed)>, RotationError> {
        Ok(self.rotation_at(generation).await?.and_then(|rotation| {
            rotation
                .completion
                .map(|completion| (rotation.signed, completion))
        }))
    }

    pub(crate) async fn rotation_high_water(&self) -> Result<u64, RotationError> {
        // Pending proposals may already exceed the last committed fence.
        let generation: i64 = sqlx::query_scalar(
            "SELECT max(coalesce((SELECT max(generation) FROM admission_rotations), 0),
                        coalesce((SELECT generation FROM admission_rotation_high_water), 0))",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)?;
        u64::try_from(generation).map_err(|_| RotationError::Rejected)
    }

    /// Only the highest saved proposal may produce ACKs. Inserting a newer
    /// proposal durably fences its predecessors in the same commit, retaining
    /// their exact signed decisions' inputs until one of the rounds commits.
    async fn save_rotation(&self, signed: &Signed) -> Result<(), RotationError> {
        let proposal = verify_proposal(self.anchor(), signed)?;
        let mut tx = self.pool.begin().await.map_err(StoreError::from)?;
        let activating: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admission_rotation_activation)")
                .fetch_one(&mut *tx)
                .await
                .map_err(StoreError::from)?;
        if activating {
            return Err(StoreError::AdmissionPaused.into());
        }
        let current = sqlx::query_as(
            "SELECT generation, proposal, completion FROM admission_rotations
             ORDER BY generation DESC LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(StoreError::from)?
        .map(|row| self.decode_rotation(row))
        .transpose()?;
        if let Some(current) = current {
            if current.proposal.generation == proposal.generation {
                return if current.completion.is_none() && &current.signed == signed {
                    Ok(())
                } else {
                    Err(RotationError::Rejected)
                };
            }
            if current.proposal.generation >= proposal.generation {
                return Err(RotationError::Rejected);
            }
            let same_base = if current.completion.is_none() {
                current.proposal.previous_generation == proposal.previous_generation
            } else {
                current.proposal.generation <= proposal.previous_generation
            };
            if !same_base {
                return Err(RotationError::Rejected);
            }
        }
        let unresolved: i64 =
            sqlx::query_scalar("SELECT count(*) FROM admission_rotations WHERE completion IS NULL")
                .fetch_one(&mut *tx)
                .await
                .map_err(StoreError::from)?;
        if unresolved >= MAX_UNRESOLVED_ROTATIONS {
            return Err(RotationError::ReconciliationRequired);
        }
        sqlx::query("INSERT INTO admission_rotations (generation, proposal) VALUES (?, ?)")
            .bind(proposal.generation as i64)
            .bind(encode(signed)?)
            .execute(&mut *tx)
            .await
            .map_err(StoreError::from)?;
        tx.commit().await.map_err(StoreError::from)?;
        self.changes.publish();
        Ok(())
    }

    async fn stored_rotation_acks(
        &self,
        rotation: &SavedRotation,
    ) -> Result<Vec<Signed>, RotationError> {
        let bytes: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT acknowledgement FROM admission_rotation_acks WHERE rotation=? ORDER BY member",
        )
        .bind(rotation.proposal.id.as_slice())
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)?;
        bytes
            .iter()
            .map(|bytes| decode(bytes).map_err(RotationError::from))
            .collect()
    }

    async fn rotation_acks(
        &self,
        rotation: &SavedRotation,
    ) -> Result<Vec<([u8; 32], Signed)>, RotationError> {
        self.stored_rotation_acks(rotation)
            .await?
            .into_iter()
            .map(|ack| Ok((verify_ack(&ack, rotation)?, ack)))
            .collect()
    }

    async fn has_rotation_ack(
        &self,
        rotation: &SavedRotation,
        member: VerifyingKey,
    ) -> Result<bool, RotationError> {
        let Some(ack) = self.rotation_ack(rotation, member).await? else {
            return Ok(false);
        };
        if verify_ack(&ack, rotation)? != *member.as_bytes() {
            return Err(RotationError::Rejected);
        }
        Ok(true)
    }

    async fn rotation_ack(
        &self,
        rotation: &SavedRotation,
        member: VerifyingKey,
    ) -> Result<Option<Signed>, RotationError> {
        let saved: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT acknowledgement FROM admission_rotation_acks WHERE rotation=? AND member=?",
        )
        .bind(rotation.proposal.id.as_slice())
        .bind(member.as_bytes().as_slice())
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)?;
        Ok(saved.as_deref().map(decode).transpose()?)
    }

    async fn save_rotation_ack(
        &self,
        rotation: &SavedRotation,
        signed: &Signed,
    ) -> Result<(), RotationError> {
        let member = verify_ack(signed, rotation)?;
        let receipt = (member, encode(signed)?);
        self.save_verified_rotation_acks(rotation, std::iter::once(Ok(receipt)))
            .await
    }

    async fn save_verified_rotation_acks(
        &self,
        rotation: &SavedRotation,
        receipts: impl Iterator<Item = Result<([u8; 32], Vec<u8>), WireError>> + Send + 'static,
    ) -> Result<(), RotationError> {
        let mut tx = self.pool.begin().await.map_err(StoreError::from)?;
        let proposal = encode(&rotation.signed)?;
        let mut changed = false;
        for receipt in receipts {
            let (member, bytes) = receipt?;
            let inserted = sqlx::query(
                "INSERT OR IGNORE INTO admission_rotation_acks
             SELECT ?, ?, ? FROM admission_rotations
             WHERE generation=(SELECT max(generation) FROM admission_rotations)
               AND generation=? AND proposal=? AND completion IS NULL",
            )
            .bind(rotation.proposal.id.as_slice())
            .bind(member.as_slice())
            .bind(&bytes)
            .bind(rotation.proposal.generation as i64)
            .bind(&proposal)
            .execute(&mut *tx)
            .await
            .map_err(StoreError::from)?;
            let saved: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT acknowledgement FROM admission_rotation_acks WHERE rotation=? AND member=?
             AND EXISTS (SELECT 1 FROM admission_rotations
                 WHERE generation=(SELECT max(generation) FROM admission_rotations)
                   AND generation=? AND proposal=? AND completion IS NULL)",
            )
            .bind(rotation.proposal.id.as_slice())
            .bind(member.as_slice())
            .bind(rotation.proposal.generation as i64)
            .bind(&proposal)
            .fetch_optional(&mut *tx)
            .await
            .map_err(StoreError::from)?;
            if saved.as_deref() != Some(bytes.as_slice()) {
                return Err(RotationError::Rejected);
            }
            changed |= inserted.rows_affected() != 0;
        }
        tx.commit().await.map_err(StoreError::from)?;
        if changed {
            self.changes.publish();
        }
        Ok(())
    }

    async fn save_rotation_completion(
        &self,
        rotation: &SavedRotation,
        signed: &Signed,
        accept_fenced: bool,
        settlement: Option<(u64, &[u64])>,
    ) -> Result<(), RotationError> {
        verify_completion(rotation, self.anchor().root, signed)?;
        let bytes = encode(signed)?;
        if let Some(existing) = &rotation.completion {
            return if encode(existing)? == bytes {
                Ok(())
            } else {
                Err(RotationError::Rejected)
            };
        }
        let mut tx = self.pool.begin().await.map_err(StoreError::from)?;
        let updated = sqlx::query(
            "UPDATE admission_rotations SET completion=? WHERE generation=? AND proposal=?
             AND completion IS NULL
             AND (? OR generation=(SELECT max(generation) FROM admission_rotations))
             AND generation > coalesce((SELECT max(generation) FROM admission_rotations WHERE completion IS NOT NULL), -1)",
        )
            .bind(bytes).bind(rotation.proposal.generation as i64).bind(encode(&rotation.signed)?)
            .bind(accept_fenced)
            .execute(&mut *tx).await.map_err(StoreError::from)?;
        if updated.rows_affected() != 1 {
            return Err(RotationError::Rejected);
        }
        // A decision cannot become visible without its local activation fence.
        sqlx::query("INSERT INTO admission_rotation_activation VALUES (1, ?)")
            .bind(rotation.proposal.generation as i64)
            .execute(&mut *tx)
            .await
            .map_err(StoreError::from)?;
        // Any still-uncommitted proposal is a sibling based on the old active
        // credential. Record the numeric fence even when a lower one won.
        sqlx::query(
            "INSERT INTO admission_rotation_high_water
             SELECT 1, max(generation) FROM admission_rotations WHERE true
             ON CONFLICT(singleton) DO UPDATE SET generation=max(generation, excluded.generation)",
        )
        .execute(&mut *tx)
        .await
        .map_err(StoreError::from)?;
        let discarded: Vec<Vec<u8>> = sqlx::query_scalar(
            "DELETE FROM admission_rotations WHERE completion IS NULL RETURNING proposal",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(StoreError::from)?;
        let mut retired = Vec::new();
        for bytes in discarded {
            let proposal = verify_proposal(self.anchor(), &decode(&bytes)?)?;
            retired.push(proposal.generation);
            sqlx::query("DELETE FROM admission_rotation_acks WHERE rotation=?")
                .bind(proposal.id.as_slice())
                .execute(&mut *tx)
                .await
                .map_err(StoreError::from)?;
        }
        if let Some((high_water, siblings)) = settlement {
            retired.sort_unstable();
            let fence: i64 =
                sqlx::query_scalar("SELECT generation FROM admission_rotation_high_water")
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(StoreError::from)?;
            if retired != siblings || fence != high_water as i64 {
                return Err(RotationError::Rejected);
            }
        }
        tx.commit().await.map_err(StoreError::from)?;
        #[cfg(feature = "replica-test-hooks")]
        self.observe(crate::management_store::RecordCheckpoint::RotationCommitSaved);
        self.changes.publish();
        Ok(())
    }
}

fn material_name(generation: u64) -> String {
    format!("rotation.material.{generation:016x}")
}

fn staged_material(
    path: &Path,
    rotation: &SavedRotation,
) -> Result<AdmissionSecret, RotationError> {
    let bytes = Zeroizing::new(
        fs::read(path.join(material_name(rotation.proposal.generation)))
            .map_err(NodeError::from)?,
    );
    let secret = AdmissionSecret::from_saved(
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| RotationError::Rejected)?,
    );
    let scope = AdmissionScope::new(rotation.proposal.network, rotation.proposal.generation);
    if secret.fingerprint(&scope) != rotation.proposal.fingerprint {
        return Err(RotationError::Rejected);
    }
    Ok(secret)
}

async fn save_staged(
    store: &ManagementStore,
    path: &Path,
    proposal: &Proposal,
    secret: &AdmissionSecret,
) -> Result<(), RotationError> {
    let path = path.to_owned();
    let proposal = proposal.clone();
    let secret = secret.clone();
    store
        .rotation_files
        .run(move || stage_material(&path, &proposal, &secret))
        .await
        .map_err(NodeError::from)?
}

fn stage_material(
    path: &Path,
    proposal: &Proposal,
    secret: &AdmissionSecret,
) -> Result<(), RotationError> {
    let scope = AdmissionScope::new(proposal.network, proposal.generation);
    if secret.fingerprint(&scope) != proposal.fingerprint {
        return Err(RotationError::Rejected);
    }
    let target = path.join(material_name(proposal.generation));
    // A restart may find orphaned material from before a proposal was
    // committed. The root-signed fingerprint, not that file, owns this slot.
    match fs::read(&target) {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            if bytes.as_slice() != secret.saved_bytes() {
                return Ok(atomic_private(path, &target, secret.saved_bytes())?);
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(atomic_private(path, &target, secret.saved_bytes())?);
        }
        Err(error) => return Err(NodeError::from(error).into()),
    }
    crate::native_files::sync_directory(path).map_err(NodeError::from)?;
    Ok(())
}

fn atomic_private(directory: &Path, target: &Path, bytes: &[u8]) -> Result<(), NodeError> {
    let temporary = directory.join(format!(
        ".rotation-material-{:032x}",
        rand::random::<u128>()
    ));
    let result = (|| {
        write_private(&temporary, bytes)?;
        crate::native_files::replace_file(&temporary, target)?;
        crate::native_files::sync_directory(directory)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    result
}

/// A durable completion makes discarded generation files unreferenced. Clear
/// their bytes before unlinking, including when a crash interrupted cleanup.
/// A generation above the high-water mark may be an uncommitted local start.
fn retire_rotation_material(
    path: &Path,
    high_water: u64,
    retained: &[i64],
) -> Result<(), RotationError> {
    let mut changed = false;
    for entry in fs::read_dir(path).map_err(NodeError::from)? {
        let entry = entry.map_err(NodeError::from)?;
        let name = entry.file_name();
        let Some(generation) = name
            .to_str()
            .and_then(|name| name.strip_prefix("rotation.material."))
            .filter(|suffix| suffix.len() == 16)
            .and_then(|suffix| u64::from_str_radix(suffix, 16).ok())
        else {
            continue;
        };
        if generation > high_water || retained.binary_search(&(generation as i64)).is_ok() {
            continue;
        }
        let file_path = entry.path();
        if entry.file_type().map_err(NodeError::from)?.is_file() {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(&file_path)
                .map_err(NodeError::from)?;
            file.write_all(&[0; 32]).map_err(NodeError::from)?;
            file.sync_all().map_err(NodeError::from)?;
        }
        fs::remove_file(file_path).map_err(NodeError::from)?;
        changed = true;
    }
    if changed {
        crate::native_files::sync_directory(path).map_err(NodeError::from)?;
    }
    Ok(())
}

/// Both startup and live retries prepare the same durable credential. The
/// obligation remains until a node has also installed it in its live gate.
async fn prepare_activation(
    store: &mut ManagementStore,
    path: &Path,
    rotation: &SavedRotation,
) -> Result<Option<(AdmissionScope, AdmissionSecret)>, RotationError> {
    let generation = rotation.proposal.generation;
    let pinned: Option<i64> =
        sqlx::query_scalar("SELECT generation FROM management_admission WHERE singleton=1")
            .fetch_optional(&store.pool)
            .await
            .map_err(StoreError::from)?;
    if pinned.is_some_and(|active| active > generation as i64) {
        return Ok(None);
    }
    let high_water = store.rotation_high_water().await?;
    let retained: Vec<i64> =
        sqlx::query_scalar("SELECT generation FROM admission_rotations ORDER BY generation")
            .fetch_all(&store.pool)
            .await
            .map_err(StoreError::from)?;
    let directory = path.to_owned();
    let decision = SavedRotation::new(
        rotation.signed.clone(),
        rotation.proposal.clone(),
        rotation.completion.clone(),
    )?;
    let secret = store
        .rotation_files
        .run(move || {
            let path = directory.as_path();
            let published = path.join("admission.material");
            if published.is_file() {
                let bytes = Zeroizing::new(fs::read(published).map_err(NodeError::from)?);
                if bytes.len() != 40
                    || u64::from_be_bytes(bytes[..8].try_into().unwrap()) > generation
                {
                    return Err(RotationError::Rejected);
                }
            }
            let secret = staged_material(path, &decision)?;
            retire_rotation_material(path, high_water, &retained)?;
            publish_current_material(path, &decision, &secret)?;
            Ok(secret)
        })
        .await
        .map_err(NodeError::from)??;
    #[cfg(feature = "replica-test-hooks")]
    store.observe(crate::management_store::RecordCheckpoint::RotationMaterialPublished);
    let scope = AdmissionScope::new(rotation.proposal.network, generation);
    store.set_current_admission(&scope, &secret).await?;
    #[cfg(feature = "replica-test-hooks")]
    store.observe(crate::management_store::RecordCheckpoint::RotationCredentialPinned);
    Ok(Some((scope, secret)))
}

pub(crate) async fn recover_rotation_material(
    store: &mut ManagementStore,
    path: &Path,
) -> Result<(), NodeError> {
    async {
        if let Some(rotation) = store.decided_rotation().await? {
            prepare_activation(store, path, &rotation).await?;
        } else if let Some(rotation) = store.saved_rotation().await?
            && rotation.completion.is_none()
            && path
                .join(material_name(rotation.proposal.generation))
                .exists()
        {
            staged_material(path, &rotation)?;
        }
        Ok::<_, RotationError>(())
    }
    .await
    .map_err(|error| match error {
        RotationError::Store(error) => NodeError::Store(error),
        RotationError::Node(error) => error,
        _ => NodeError::InvalidData,
    })
}

fn publish_current_material(
    path: &Path,
    rotation: &SavedRotation,
    secret: &AdmissionSecret,
) -> Result<(), NodeError> {
    let mut bytes = Zeroizing::new([0; 40]);
    bytes[..8].copy_from_slice(&rotation.proposal.generation.to_be_bytes());
    bytes[8..].copy_from_slice(secret.saved_bytes());
    atomic_private(path, &path.join("admission.material"), &bytes[..])
}

impl NativeNetwork {
    fn retained_members(&self) -> Vec<[u8; 32]> {
        retained_members(&self.store.authorization(), self.anchor.root)
    }

    pub(crate) async fn restore_rotation_gate(&mut self) -> Result<(), NodeError> {
        let result = async {
            self.resume_rotation_activation().await?;
            if let Some(rotation) = self.store.saved_rotation().await? {
                if rotation.completion.is_none()
                    && self
                        .directory
                        .join(material_name(rotation.proposal.generation))
                        .exists()
                {
                    self.stage_rotation_gate(&rotation).await?;
                    if rotation.proposal.initiator == *self.node_key.verifying_key().as_bytes() {
                        let ack = self.durable_rotation_ack(&rotation)?;
                        self.store.save_rotation_ack(&rotation, &ack).await?;
                    }
                }
            }
            Ok::<_, RotationError>(())
        }
        .await;
        result.map_err(|_| NodeError::InvalidData)
    }

    async fn stage_rotation_gate(&self, rotation: &SavedRotation) -> Result<(), RotationError> {
        // The normal push gate has one staged slot. A local initiator will
        // activate its own new round before sending completion, so keep its
        // last acknowledged predecessor reachable on that slot instead.
        // The completion query covers every other retained staged generation.
        let local = self.node_key.verifying_key();
        if rotation.proposal.initiator == *local.as_bytes() {
            for old in self.store.pending_rotations().await? {
                if old.proposal.generation < rotation.proposal.generation
                    && self.store.has_rotation_ack(&old, local).await?
                {
                    let secret = staged_material(&self.directory, &old)?;
                    self.gate.stage_rotation_secret(
                        AdmissionScope::new(old.proposal.network, old.proposal.generation),
                        secret,
                    );
                    return Ok(());
                }
            }
        }
        let secret = staged_material(&self.directory, rotation)?;
        self.gate.stage_rotation_secret(
            AdmissionScope::new(rotation.proposal.network, rotation.proposal.generation),
            secret,
        );
        Ok(())
    }

    pub async fn rotation_progress(&self) -> Result<Option<RotationProgress>, RotationError> {
        let Some((rotation, retained)) = self.store.rotation_projection().await? else {
            return Ok(None);
        };
        Ok(Some(self.projection_progress(&rotation, retained).await?))
    }

    fn initiator_confirmation(
        &self,
        rotation: &SavedRotation,
        consent: Option<&CommitConsent>,
    ) -> RotationInitiatorConfirmation {
        let local = self.node_key.verifying_key();
        let staged = rotation.completion.is_none()
            && rotation.proposal.initiator == *local.as_bytes()
            && staged_material(&self.directory, rotation).is_ok();
        rotation.initiator_confirmation(
            local,
            self.scope.secret_generation(),
            &self.retained_members(),
            staged,
            consent,
        )
    }

    pub(crate) async fn rotation_status_with_consent(
        &self,
        consent: Option<&CommitConsent>,
    ) -> Result<Option<RotationStatus>, RotationError> {
        let Some((rotation, retained)) = self.store.rotation_projection().await? else {
            return Ok(None);
        };
        let confirmation = self.initiator_confirmation(&rotation, consent);
        let progress = self.projection_progress(&rotation, retained).await?;
        Ok(Some(RotationStatus {
            activation_pending: rotation.completion.is_some()
                && progress.stage == RotationStage::Distributing,
            progress,
            confirmation,
        }))
    }

    /// Management surfaces can re-arm this round, but never start a successor
    /// or take over. Check and arm under the caller's single node write guard.
    pub(crate) async fn confirm_pending_initiator_rotation(
        &mut self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        id: [u8; 16],
    ) -> Result<RotationProgress, RotationError> {
        self.check_management_session(session)?;
        let author = self.checked_genesis_key(credential)?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        if self.secret.is_none() {
            return Err(RotationError::Rejected);
        }
        let rotation = self
            .store
            .saved_rotation()
            .await?
            .ok_or(RotationError::Rejected)?;
        match self.initiator_confirmation(&rotation, session.rotation.as_ref()) {
            RotationInitiatorConfirmation::Required(current) if current == id => {
                self.arm_rotation(session, &rotation, author).await
            }
            RotationInitiatorConfirmation::Confirmed(current) if current == id => {
                self.progress_of(&rotation).await
            }
            _ => Err(RotationError::Rejected),
        }
    }

    async fn projection_progress(
        &self,
        rotation: &SavedRotation,
        retained: Option<Vec<[u8; 32]>>,
    ) -> Result<RotationProgress, RotationError> {
        if let Some(retained) = retained {
            let mut progress = rotation.progress(&retained, retained.iter().copied())?;
            if self.store.activation_due().await? {
                progress.stage = RotationStage::Distributing;
            }
            return Ok(progress);
        }
        self.progress_of(rotation).await
    }

    async fn progress_of(
        &self,
        rotation: &SavedRotation,
    ) -> Result<RotationProgress, RotationError> {
        if let Some(mut progress) = rotation.completed_progress(self.anchor.root)? {
            if self.store.activation_due().await? {
                progress.stage = RotationStage::Distributing;
            }
            return Ok(progress);
        }
        let acknowledged = self.store.rotation_acks(rotation).await?;
        Ok(rotation.progress(
            &self.retained_members(),
            acknowledged.into_iter().map(|(member, _)| member),
        )?)
    }

    pub async fn begin_admission_rotation(
        &mut self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
    ) -> Result<RotationProgress, RotationError> {
        self.confirm_rotation(session, credential, None, false, None)
            .await
    }

    /// Confirm continuation of this exact round. An expanded retained set or
    /// a different current initiator needs a new, independently acknowledged
    /// proposal. Cross-device takeover uses the SDK confirmation entry so it
    /// can query reachable peers before authorizing that replacement.
    pub async fn resume_admission_rotation(
        &mut self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        id: [u8; 16],
    ) -> Result<RotationProgress, RotationError> {
        self.confirm_rotation(session, credential, Some(id), false, None)
            .await
    }

    /// Explicitly retire this pending round and distribute a fresh secret.
    pub async fn replace_admission_rotation(
        &mut self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        id: [u8; 16],
    ) -> Result<RotationProgress, RotationError> {
        self.confirm_rotation(session, credential, Some(id), true, None)
            .await
    }

    pub(crate) async fn confirm_rotation(
        &mut self,
        session: &mut ManagementSession,
        credential: GenesisCredential,
        expected: Option<[u8; 16]>,
        replace: bool,
        search: Option<&TakeoverSearch>,
    ) -> Result<RotationProgress, RotationError> {
        self.check_management_session(session)?;
        let author = self.checked_genesis_key(credential)?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        let local = self.node_key.verifying_key();
        if !self.is_member(local) || self.secret.is_none() {
            return Err(RotationError::Rejected);
        }
        self.resume_rotation_activation().await?;
        let existing = self.store.saved_rotation().await?;
        let retained = self.retained_members();
        match (&existing, expected) {
            (Some(current), Some(id))
                if current.proposal.id == id && current.completion.is_some() =>
            {
                session.rotation = None;
                return self.progress_of(current).await;
            }
            (Some(current), Some(id))
                if current.proposal.id == id && current.completion.is_none() =>
            {
                if current.proposal.previous_generation != self.scope.secret_generation() {
                    return Err(RotationError::Rejected);
                }
                if !replace
                    && current.proposal.can_resume(
                        local.as_bytes(),
                        &retained,
                        self.directory
                            .join(material_name(current.proposal.generation))
                            .exists(),
                    )
                {
                    return self.arm_rotation(session, current, author).await;
                }
                if current.proposal.initiator != *local.as_bytes() {
                    let search = search.ok_or(RotationError::Rejected)?;
                    let progress = self.progress_of(current).await?;
                    search.check_replacement(current, local, &progress.retained)?;
                }
            }
            (_, Some(_)) => return Err(RotationError::Rejected),
            (Some(current), None) if current.completion.is_none() => {
                return Err(RotationError::Rejected);
            }
            (_, None) => {}
        }
        self.start_rotation(session, retained, author).await
    }

    async fn start_rotation(
        &mut self,
        session: &mut ManagementSession,
        retained: Vec<[u8; 32]>,
        author: SigningKey,
    ) -> Result<RotationProgress, RotationError> {
        let active_generation = self.scope.secret_generation();
        let generation =
            next_generation(active_generation, self.store.rotation_high_water().await?)?;
        let scope = AdmissionScope::new(*self.anchor.root.as_bytes(), generation);
        // A crash before publishing a proposal can leave the private staged
        // material for this still-unused generation.
        let orphan = self.directory.join(material_name(generation));
        let secret = if orphan.exists() {
            let bytes = Zeroizing::new(fs::read(orphan).map_err(NodeError::from)?);
            AdmissionSecret::from_saved(
                bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| RotationError::Rejected)?,
            )
        } else {
            AdmissionSecret::generate()
        };
        let proposal = Proposal {
            network: *self.anchor.root.as_bytes(),
            genesis: *self.anchor.genesis.as_bytes(),
            id: rand::random(),
            initiator: *self.node_key.verifying_key().as_bytes(),
            previous_generation: active_generation,
            generation,
            retained,
            fingerprint: secret.fingerprint(&scope),
        };
        let signed = Signed::sign(PROPOSAL_DOMAIN, &proposal, &author)?;
        verify_proposal(self.anchor, &signed)?;
        save_staged(&self.store, &self.directory, &proposal, &secret).await?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::RotationInitialMaterialSaved);
        self.store.save_rotation(&signed).await?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::RotationProposalSaved);
        let rotation = SavedRotation::new(signed, proposal, None)?;
        self.arm_rotation(session, &rotation, author).await
    }

    async fn arm_rotation(
        &self,
        session: &mut ManagementSession,
        rotation: &SavedRotation,
        author: SigningKey,
    ) -> Result<RotationProgress, RotationError> {
        self.stage_rotation_gate(rotation).await?;
        let ack = self.durable_rotation_ack(rotation)?;
        self.store.save_rotation_ack(rotation, &ack).await?;
        let confirmation = CommitConsent::new(self.anchor, rotation.proposal_hash, author)
            .ok_or(ManagementError::InvalidCredential)?;
        session.rotation = Some(confirmation);
        self.progress_of(rotation).await
    }

    /// Removal commits independently of rotation. An administrator removal
    /// also needs its own exact management confirmation on the session.
    pub async fn remove_member_and_rotate(
        &mut self,
        session: &mut ManagementSession,
        target: VerifyingKey,
        credential: GenesisCredential,
    ) -> Result<RotationProgress, RotationError> {
        self.check_management_session(session)?;
        let author = self.checked_genesis_key(credential)?;
        let existing = self.store.saved_rotation().await?;
        if existing
            .as_ref()
            .is_some_and(|rotation| rotation.completion.is_none())
            || target == self.node_key.verifying_key()
            || !self.is_member(self.node_key.verifying_key())
            || self.secret.is_none()
        {
            return Err(RotationError::Rejected);
        }
        self.resume_rotation_activation().await?;
        self.manage(session, ManagementAction::RemoveMember(target))
            .await?;
        self.start_rotation(session, self.retained_members(), author)
            .await
    }

    fn durable_rotation_ack(&self, rotation: &SavedRotation) -> Result<Signed, RotationError> {
        staged_material(&self.directory, rotation)?;
        Ok(rotation.sign_ack(&self.node_key)?)
    }

    fn rotation_connection(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<(), RotationError> {
        let allowed = if connection.alpn() == ADMISSION_ROTATION_ALPN {
            self.gate.allows(connection, ProtocolScope::Rotation)
        } else if connection.alpn() == ROTATION_DELIVERY_ALPN {
            self.gate
                .allows(connection, ProtocolScope::AdmissionRequest)
        } else {
            false
        };
        if !allowed {
            return Err(RotationError::Rejected);
        }
        Ok(())
    }

    /// Ordinary approval and root recovery remain distinct evidence. Only the
    /// original node's durable, still-valid pending result enables this narrow
    /// exception; a TLS identity or a caller's claimed membership cannot.
    async fn pending_rotation_profile(&self, peer: VerifyingKey) -> Result<u8, RotationError> {
        let grants: Vec<Vec<u8>> = sqlx::query_scalar("SELECT authorization FROM admission_deliveries WHERE applicant=? AND authorization IS NOT NULL AND phase<3")
            .bind(peer.as_bytes().as_slice()).fetch_all(&self.store.pool).await.map_err(StoreError::from)?;
        for grant in grants {
            let id = Hash::from_bytes(grant.try_into().map_err(|_| RotationError::Rejected)?);
            if self.store.membership_authorization_valid(id, peer) {
                return Ok(1);
            }
        }
        let grants: Vec<Vec<u8>> = sqlx::query_scalar("SELECT authorization FROM management_recoveries WHERE target=? AND authorization IS NOT NULL AND phase<3")
            .bind(peer.as_bytes().as_slice()).fetch_all(&self.store.pool).await.map_err(StoreError::from)?;
        for grant in grants {
            let id = Hash::from_bytes(grant.try_into().map_err(|_| RotationError::Rejected)?);
            if self.store.administrator_authorization_valid(id, peer) {
                return Ok(2);
            }
        }
        Err(RotationError::Rejected)
    }

    /// Resume an already signed switch, and select recipients for the current
    /// proposal. A non-initiator serves only its own pending material grants.
    pub(crate) async fn rotation_delivery_plan(
        &mut self,
    ) -> Result<Option<(RotationProgress, BTreeMap<iroh::EndpointId, &'static [u8]>)>, RotationError>
    {
        Ok(self
            .rotation_targets(false)
            .await?
            .map(|(_, progress, peers)| (progress, peers)))
    }

    pub(crate) async fn rotation_targets(
        &mut self,
        collect_forwarded: bool,
    ) -> Result<
        Option<(
            [u8; 32],
            RotationProgress,
            BTreeMap<iroh::EndpointId, &'static [u8]>,
        )>,
        RotationError,
    > {
        let Some((rotation, retained)) = self.store.rotation_projection().await? else {
            return Ok(None);
        };
        let local = self.node_key.verifying_key();
        if !self.is_member(local) || !rotation.proposal.retained.contains(local.as_bytes()) {
            return Ok(None);
        }
        if rotation.completion.is_some() {
            self.resume_rotation_activation().await?;
            if self.scope.secret_generation() != rotation.proposal.generation {
                return Ok(None);
            }
        }
        let progress = self.projection_progress(&rotation, retained).await?;
        let mut pending_peers = std::collections::BTreeSet::new();
        if progress.forwarding_pending(local) {
            let pending: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT applicant FROM admission_deliveries WHERE authorization IS NOT NULL AND phase<3 \
                 UNION SELECT target FROM management_recoveries WHERE authorization IS NOT NULL AND phase<3",
            )
            .fetch_all(&self.store.pool)
            .await
            .map_err(StoreError::from)?;
            for bytes in pending {
                let peer = VerifyingKey::from_bytes(
                    &bytes.try_into().map_err(|_| RotationError::Rejected)?,
                )
                .map_err(|_| RotationError::Rejected)?;
                if peer != local
                    && progress.retained.contains(&peer)
                    && rotation
                        .proposal
                        .retained
                        .binary_search(peer.as_bytes())
                        .is_ok()
                    && self.pending_rotation_profile(peer).await.is_ok()
                {
                    pending_peers.insert(peer);
                }
            }
        }
        let member = |peer| self.is_member(peer);
        let pending = |peer| pending_peers.contains(&peer);
        let recipients = if collect_forwarded {
            // Legacy peers can relay another member's ACK only on delivery.
            let mut all = progress.recipients(&rotation, local, member, pending)?;
            let missing = progress.material_recipients(&rotation, local, member, pending)?;
            all.retain(|peer, _| !missing.contains_key(peer));
            all
        } else {
            progress.material_recipients(&rotation, local, member, pending)?
        };
        Ok(Some((rotation.proposal_hash, progress, recipients)))
    }

    pub(crate) async fn resume_rotation_activation(&mut self) -> Result<(), RotationError> {
        let Some(rotation) = self.store.decided_rotation().await? else {
            return Ok(());
        };
        let generation = rotation.proposal.generation;
        if self.scope.secret_generation() < generation {
            let previous_material = self
                .secret
                .as_ref()
                .map(|old_sec| (self.scope.clone(), old_sec.clone()));
            let (scope, secret) = prepare_activation(&mut self.store, &self.directory, &rotation)
                .await?
                .ok_or(RotationError::Rejected)?;
            if !self.store.decided_rotation().await?.is_some_and(|live| {
                live.proposal_hash == rotation.proposal_hash
                    && live.completion == rotation.completion
            }) || !self
                .store
                .current_admission_matches(&scope, &secret.fingerprint(&scope))
                .await?
            {
                return Err(RotationError::Rejected);
            }
            let mut resealed_policy = None;
            if let Some((old_scope, old_secret)) = previous_material
                && let Ok(genesis) = self.saved_genesis_credential()
            {
                let genesis_key = genesis.into_signing_key();
                if let Some(policy_rt) = self.network_policy_listener.upgrade() {
                    if let Ok(Some(resealed)) = policy_rt
                        .reseal_and_apply_on_rotation(
                            &self.store.pool,
                            &genesis_key,
                            &old_scope,
                            &old_secret,
                            &scope,
                            &secret,
                        )
                        .await
                    {
                        resealed_policy = Some(resealed);
                    }
                } else if let Ok(Some(resealed)) =
                    crate::native_network_policy::reseal_persisted_policy_on_rotation(
                        &self.store.pool,
                        &genesis_key,
                        &old_scope,
                        &old_secret,
                        &scope,
                        &secret,
                    )
                    .await
                {
                    resealed_policy = Some(resealed);
                }
            }
            let rotated_secret = secret.clone();
            self.gate.rotate_secret(scope.clone(), secret.clone());
            self.scope = scope;
            self.secret = Some(secret);
            self.refresh_authorization();
            if let Some(resealed) = resealed_policy
                && let Some(policy_rt) = self.network_policy_listener.upgrade()
            {
                tokio::spawn(async move {
                    policy_rt
                        .apply_resealed_on_rotation(resealed, generation, &rotated_secret)
                        .await;
                });
            }
        }
        // Reopening, or cancellation during the final DELETE, can leave the
        // live gate already current. Never reinstall a suspended credential.
        let secret = self.secret.as_ref().ok_or(RotationError::Rejected)?;
        let fingerprint = secret.fingerprint(&self.scope);
        if self.scope.secret_generation() == generation
            && fingerprint != rotation.proposal.fingerprint
            || !self
                .store
                .current_admission_matches(&self.scope, &fingerprint)
                .await?
        {
            return Err(RotationError::Rejected);
        }
        let published = Zeroizing::new(
            fs::read(self.directory.join("admission.material")).map_err(NodeError::from)?,
        );
        if published.len() != 40
            || published[..8] != self.scope.secret_generation().to_be_bytes()
            || published[8..] != secret.saved_bytes()[..]
        {
            return Err(RotationError::Rejected);
        }
        sqlx::query("DELETE FROM admission_rotation_activation WHERE generation=?")
            .bind(generation as i64)
            .execute(&self.store.pool)
            .await
            .map_err(StoreError::from)?;
        self.store.changes.publish();
        Ok(())
    }

    pub async fn finish_admission_rotation(
        &mut self,
        session: &mut ManagementSession,
    ) -> Result<RotationProgress, RotationError> {
        self.check_management_session(session)?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        let rotation = self
            .store
            .saved_rotation()
            .await?
            .ok_or(RotationError::Rejected)?;
        if session
            .rotation
            .as_ref()
            .is_some_and(|consent| !consent.matches(&rotation))
        {
            session.rotation = None;
        }
        if rotation.proposal.initiator != *self.node_key.verifying_key().as_bytes()
            || !self.is_member(self.node_key.verifying_key())
        {
            return Err(RotationError::Rejected);
        }
        if rotation.completion.is_none() {
            if rotation.proposal.previous_generation != self.scope.secret_generation()
                || self.secret.is_none()
            {
                return Err(RotationError::Rejected);
            }
            let consent = session
                .rotation
                .as_mut()
                .ok_or(ManagementError::ElevationRequired)?;
            let receipts = self.store.stored_rotation_acks(&rotation).await?;
            // Recover any newly committed records after loading durable ACKs,
            // then take the actual retained view directly before signing.
            self.store.apply_ready().await?;
            self.refresh_authorization();
            let outcome = {
                let auth = self.store.authorization();
                let retained = retained_members(&auth, self.anchor.root);
                consent.decide(&rotation, retained, &receipts)?
            };
            let decision = match outcome {
                CommitDecision::Waiting => return Err(RotationError::Waiting),
                CommitDecision::RetainedChanged => return Err(RotationError::RetainedChanged),
                CommitDecision::Ready(decision) => decision,
            };
            self.store
                .save_rotation_completion(&rotation, &decision, false, None)
                .await?;
            session.rotation = None;
        }
        self.resume_rotation_activation().await?;
        self.rotation_progress()
            .await?
            .ok_or(RotationError::Rejected)
    }

    /// Send replacement material (old active proof) or an already durable
    /// signed completion (fresh new-generation proof). Retrying never counts
    /// an acknowledgement before its own SQLite commit.
    pub async fn distribute_admission_rotation(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RotationProgress, RotationError> {
        Self::distribute_rotation_inner(&mut RotationNode::Exclusive(self), connection, None).await
    }

    pub(crate) async fn deliver_current_rotation(
        node: &Mutex<Self>,
        connection: &(impl AuthenticatedControl + ?Sized),
        id: [u8; 16],
        stage: RotationStage,
    ) -> Result<RotationProgress, RotationError> {
        Self::distribute_rotation_inner(
            &mut RotationNode::Shared(node),
            connection,
            Some((id, stage)),
        )
        .await
    }

    async fn distribute_rotation_inner(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        expected: Option<([u8; 16], RotationStage)>,
    ) -> Result<RotationProgress, RotationError> {
        let result = Self::send_rotation(node, connection, expected).await;
        if result.is_err() {
            connection.close(0u32.into(), b"rotation delivery ended");
        }
        result
    }

    async fn send_rotation(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        expected: Option<([u8; 16], RotationStage)>,
    ) -> Result<RotationProgress, RotationError> {
        let deadline = rotation_deadline(connection);
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| RotationError::Rejected)?;
        let (rotation, profile, anchor, local) = {
            let mut state = node.access(deadline).await?;
            state.rotation_connection(connection)?;
            state.store.apply_ready().await?;
            state.refresh_authorization();
            let rotation = state
                .store
                .saved_rotation()
                .await?
                .ok_or(RotationError::Rejected)?;
            if rotation.completion.is_some() {
                state.resume_rotation_activation().await?;
            }
            let saved = (rotation.proposal.id, rotation.stage());
            if expected.is_some_and(|expected| expected != saved) {
                return Err(RotationError::Rejected);
            }
            state.check_rotation_recipient(connection, peer, &rotation)?;
            let profile = if connection.alpn() == ROTATION_DELIVERY_ALPN {
                if rotation.completion.is_some() {
                    return Err(RotationError::Rejected);
                }
                Some(state.pending_rotation_profile(peer).await?)
            } else {
                None
            };
            let local = iroh_base::SecretKey::from_bytes(state.node_key.as_bytes()).public();
            (rotation, profile, state.anchor, local)
        };
        let exchange = RotationExchange {
            control: wire_io(deadline, connection.open_control_exchange()).await?,
            deadline,
        };
        let mut _root_session = None;
        if let Some(profile) = profile {
            exchange.write_fixed(&[profile]).await?;
            if profile == 2 {
                _root_session = Some(
                    crate::genesis_recovery::SessionGuard::begin(connection)
                        .map_err(|_| RotationError::Rejected)?,
                );
                let statement = crate::genesis_recovery::proof_statement(
                    connection,
                    anchor,
                    connection.remote_id(),
                    local,
                )
                .map_err(|_| RotationError::Rejected)?;
                let mut signature = [0; 64];
                exchange.read_fixed(&mut signature).await?;
                if !anchor
                    .root
                    .verify(&statement, &Signature::from_bytes(&signature))
                {
                    return Err(RotationError::Rejected);
                }
            }
        }
        Self::send_rotation_payload(node, connection, &exchange, peer, &rotation, profile, None)
            .await
    }

    async fn send_rotation_payload(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        exchange: &RotationExchange,
        peer: VerifyingKey,
        rotation: &SavedRotation,
        profile: Option<u8>,
        query_proof: Option<&BootstrapProof>,
    ) -> Result<RotationProgress, RotationError> {
        let deadline = exchange.deadline;
        let (history, predecessor) = {
            let state = node.access(deadline).await?;
            state.check_rotation_recipient(connection, peer, rotation)?;
            if let Some(proof) = query_proof {
                if !proof.applies_to(connection, &state.scope) {
                    return Err(RotationError::Rejected);
                }
            } else {
                state.check_current_rotation(rotation).await?;
            }
            if let Some(profile) = profile
                && profile != state.pending_rotation_profile(peer).await?
            {
                return Err(RotationError::Rejected);
            }
            let records = state.store.applied_records().await?;
            let history: Vec<_> = records
                .into_iter()
                .map(|r| (r.header().to_vec(), r.body().map(<[u8]>::to_vec)))
                .collect();
            (
                history,
                state
                    .store
                    .predecessor_completion(rotation.proposal.previous_generation)
                    .await?,
            )
        };
        send_history(exchange, rotation, predecessor, &history).await?;
        if rotation.completion.is_none() {
            // The peer may have lost its grant while reading history.
            // Serialize this last check and short private-material release.
            let state = node.access(deadline).await?;
            state.check_current_rotation(rotation).await?;
            state.check_rotation_recipient(connection, peer, rotation)?;
            if let Some(profile) = profile
                && profile != state.pending_rotation_profile(peer).await?
            {
                return Err(RotationError::Rejected);
            }
            let secret = staged_material(&state.directory, rotation)?;
            exchange.write_fixed(secret.saved_bytes()).await?;
        }
        if rotation.completion.is_none() {
            let (ack, forwarded): (Signed, Vec<Signed>) = decode(&exchange.read_frame().await?)?;
            let state = node.access(deadline).await?;
            #[cfg(feature = "replica-test-hooks")]
            state.store.observe(
                crate::management_store::RecordCheckpoint::RotationAcknowledgementReceived,
            );
            state.check_current_rotation(rotation).await?;
            state.check_rotation_recipient(connection, peer, rotation)?;
            let receipts = crate::admission_rotation_wire::verify_delivery_acks(
                rotation,
                peer,
                &state.retained_members(),
                ack,
                forwarded,
            )?;
            state.rotation_connection(connection)?;
            // Own the batch across SQL awaits and encode only one receipt at a time.
            let receipts = receipts
                .into_iter()
                .map(|(member, signed)| Ok((*member.as_bytes(), encode(&signed)?)));
            state
                .store
                .save_verified_rotation_acks(rotation, receipts)
                .await?;
            #[cfg(feature = "replica-test-hooks")]
            state
                .store
                .observe(crate::management_store::RecordCheckpoint::RotationAcknowledgementSaved);
        } else {
            let mut ack = [0; 4];
            exchange.read_fixed(&mut ack).await?;
            if &ack != b"DONE" {
                return Err(RotationError::Rejected);
            }
        }
        exchange.write_fixed(b"SAVE").await?;
        exchange.finish_send().await?;
        let mut received = [0; 4];
        exchange.read_fixed(&mut received).await?;
        if &received != b"RCVD" {
            return Err(RotationError::Rejected);
        }
        let state = node.access(deadline).await?;
        if query_proof.is_none() {
            state.check_current_rotation(rotation).await?;
        }
        state.progress_of(rotation).await
    }

    fn check_rotation_recipient(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        peer: VerifyingKey,
        rotation: &SavedRotation,
    ) -> Result<(), RotationError> {
        self.rotation_connection(connection)?;
        let local = self.node_key.verifying_key();
        if !rotation.proposal.retained.contains(local.as_bytes())
            || !self.is_member(local)
            || !rotation.proposal.retained.contains(peer.as_bytes())
            || !self.is_member(peer)
            || rotation.completion.is_some()
                && self.scope.secret_generation() != rotation.proposal.generation
        {
            return Err(RotationError::Rejected);
        }
        Ok(())
    }

    fn check_current_rotation<'a>(
        &'a self,
        expected: &SavedRotation,
    ) -> impl Future<Output = Result<(), RotationError>> + Send + use<'a> {
        let expected = (expected.proposal_hash, expected.stage());
        let saved = self.store.saved_rotation();
        async move {
            let current = saved.await?.ok_or(RotationError::Rejected)?;
            if (current.proposal_hash, current.stage()) != expected {
                return Err(RotationError::Rejected);
            }
            Ok(())
        }
    }

    pub(crate) async fn takeover_search(
        &self,
        id: [u8; 16],
        retained: &[VerifyingKey],
    ) -> Result<TakeoverSearch, RotationError> {
        let rotation = self
            .store
            .saved_rotation()
            .await?
            .filter(|r| r.proposal.id == id && r.completion.is_none())
            .ok_or(RotationError::Rejected)?;
        Ok(TakeoverSearch::new(
            &rotation,
            self.node_key.verifying_key(),
            retained,
        ))
    }

    async fn reconciliation(
        &self,
        rounds: Vec<SavedRotation>,
    ) -> Result<Reconciliation, RotationError> {
        let local = self.node_key.verifying_key();
        let mut evidence = Vec::with_capacity(rounds.len());
        for round in rounds {
            evidence.push(RoundEvidence {
                local_ack: self.store.rotation_ack(&round, local).await?,
                proposal: round.signed,
            });
        }
        Ok(Reconciliation::from_staged(
            self.anchor,
            self.scope.secret_generation(),
            local,
            self.store.rotation_high_water().await?,
            &evidence,
        )?)
    }

    pub(crate) async fn rotation_reconciliation_plan(
        &self,
    ) -> Result<BTreeMap<iroh::EndpointId, Vec<[u8; 32]>>, RotationError> {
        let rotations = self.store.pending_rotations().await?;
        if rotations.len() < 2 {
            return Ok(BTreeMap::new());
        }
        let plan = self.reconciliation(rotations).await?;
        plan.queries(&self.store.authorization())?
            .into_iter()
            .map(|(peer, proposals)| {
                let endpoint = iroh::EndpointId::from_bytes(peer.as_bytes())
                    .map_err(|_| RotationError::Rejected)?;
                Ok((endpoint, proposals))
            })
            .collect()
    }

    /// Ask a known member whether it has committed one of our exact staged
    /// rounds. This restricted profile releases neither history nor a secret
    /// to TLS identity alone; the selected generation must first pass SCRAM.
    pub(crate) async fn query_rotation_completion(
        shared: &Mutex<Self>,
        connection: &(impl AuthenticatedControl + ?Sized),
        proposals: &[[u8; 32]],
    ) -> Result<bool, RotationError> {
        let deadline = rotation_deadline(connection);
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| RotationError::Rejected)?;
        let mut node = RotationNode::Shared(shared);
        node.access(deadline)
            .await?
            .check_rotation_sender(connection, peer)?;
        let query = CompletionQuery::new(proposals)?;
        if connection.alpn() != ROTATION_DELIVERY_ALPN {
            return Err(RotationError::Rejected);
        }
        let exchange = RotationExchange {
            control: wire_io(deadline, connection.open_control_exchange()).await?,
            deadline,
        };
        exchange.write_fixed(&query.header()).await?;
        let mut remaining = proposals;
        while let Some((proposal, rest)) = remaining.split_first() {
            exchange.write_fixed(proposal).await?;
            remaining = rest;
        }
        let mut available = [0];
        exchange.read_fixed(&mut available).await?;
        if !CompletionQuery::available(available[0])? {
            return Ok(false);
        }
        let mut binding = [0; 32];
        exchange.read_fixed(&mut binding).await?;
        query.check_binding(binding)?;
        let (scope, secret) = {
            let state = node.access(deadline).await?;
            state.check_rotation_sender(connection, peer)?;
            let plan = state
                .reconciliation(state.store.pending_rotations().await?)
                .await?;
            let rotation = plan.selected(&state.store.authorization(), peer, &query, binding)?;
            (
                AdmissionScope::new(rotation.proposal.network, rotation.proposal.generation),
                staged_material(&state.directory, rotation)?,
            )
        };
        let _proof = crate::admission_proof::prove_client(connection, &scope, &secret)
            .await
            .map_err(|_| RotationError::Rejected)?;
        Self::receive_rotation_payload(
            &mut node,
            connection,
            &exchange,
            ReceiptMode::Normal,
            None,
            Some((&query, binding)),
        )
        .await?;
        // The proof owns this connection. Let the server receive RCVD before
        // dropping it, just as on the original restricted delivery profile.
        let _ = timeout_at(deadline, connection.revocation_handle().closed()).await;
        Ok(true)
    }

    async fn serve_rotation_completion_query(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        exchange: &RotationExchange,
    ) -> Result<Option<RotationProgress>, RotationError> {
        let deadline = exchange.deadline;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| RotationError::Rejected)?;
        let mut count = [0];
        exchange.read_fixed(&mut count).await?;
        CompletionQuery::count(usize::from(count[0]))?;
        let mut proposals = Vec::with_capacity(usize::from(count[0]));
        for _ in 0..count[0] {
            let mut proposal = [0; 32];
            exchange.read_fixed(&mut proposal).await?;
            proposals.push(proposal);
        }
        let available = {
            let mut state = node.access(deadline).await?;
            state.store.apply_ready().await?;
            state.refresh_authorization();
            state.check_rotation_sender(connection, peer)?;
            state.resume_rotation_activation().await?;
            let active = state
                .store
                .rotation_at(state.scope.secret_generation())
                .await?;
            let query = CompletionQuery::new(&proposals)?;
            if let Some(rotation) = query.answer(active, state.anchor.root, peer)? {
                state.check_rotation_recipient(connection, peer, &rotation)?;
                Some((
                    rotation,
                    state.scope.clone(),
                    state.secret.clone().ok_or(RotationError::Rejected)?,
                ))
            } else {
                None
            }
        };
        let Some((rotation, scope, secret)) = available else {
            exchange.write_fixed(&[0]).await?;
            exchange.finish_send().await?;
            return Ok(None);
        };
        exchange.write_fixed(&[1]).await?;
        exchange.write_fixed(&rotation.proposal_hash).await?;
        let proof = crate::admission_proof::prove_server(connection, &scope, &secret)
            .await
            .map_err(|_| RotationError::Rejected)?;
        Self::send_rotation_payload(
            node,
            connection,
            exchange,
            peer,
            &rotation,
            None,
            Some(&proof),
        )
        .await
        .map(Some)
    }

    pub async fn receive_admission_rotation(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<RotationProgress, RotationError> {
        Self::receive_rotation_with_mode(
            &mut RotationNode::Exclusive(self),
            connection,
            ReceiptMode::Normal,
        )
        .await?
        .ok_or(RotationError::Waiting)
    }

    pub(crate) fn receive_current_rotation(
        node: &Arc<Mutex<Self>>,
        connection: &ControlOwner,
    ) -> impl Future<Output = Result<Option<RotationProgress>, RotationError>> + Send + 'static + use<>
    {
        Self::receive_rotation_exchange(Arc::clone(node), connection.clone())
    }

    async fn receive_rotation_exchange(
        node: Arc<Mutex<Self>>,
        connection: ControlOwner,
    ) -> Result<Option<RotationProgress>, RotationError> {
        let mut node = RotationNode::Shared(&node);
        Self::receive_rotation_with_mode(&mut node, &connection, ReceiptMode::Normal).await
    }

    #[cfg(feature = "replica-test-hooks")]
    pub async fn receive_admission_rotation_fixture(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        fault: RotationAckFault,
    ) -> Result<RotationProgress, RotationError> {
        Self::receive_rotation_with_mode(
            &mut RotationNode::Exclusive(self),
            connection,
            ReceiptMode::Fault(fault),
        )
        .await?
        .ok_or(RotationError::Waiting)
    }

    async fn receive_rotation_with_mode(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        mode: ReceiptMode,
    ) -> Result<Option<RotationProgress>, RotationError> {
        let result = Self::receive_rotation_inner(node, connection, mode).await;
        if result.is_err() {
            connection.close(0u32.into(), b"rotation receipt ended");
        }
        result
    }

    async fn receive_rotation_inner(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        mode: ReceiptMode,
    ) -> Result<Option<RotationProgress>, RotationError> {
        let deadline = rotation_deadline(connection);
        node.access(deadline)
            .await?
            .rotation_connection(connection)?;
        let exchange = RotationExchange {
            control: wire_io(deadline, connection.accept_control_exchange()).await?,
            deadline,
        };
        let mut _root_session = None;
        let profile = if connection.alpn() == ROTATION_DELIVERY_ALPN {
            let mut profile = [0];
            exchange.read_fixed(&mut profile).await?;
            if profile[0] == COMPLETION_QUERY {
                return Self::serve_rotation_completion_query(node, connection, &exchange).await;
            }
            let proof = {
                let state = node.access(deadline).await?;
                state.check_original_rotation_provider(profile[0], connection.remote_id())?;
                match profile[0] {
                    2 => {
                        _root_session = Some(
                            crate::genesis_recovery::SessionGuard::begin(connection)
                                .map_err(|_| RotationError::Rejected)?,
                        );
                        let credential = state.saved_genesis_credential()?;
                        let local =
                            iroh_base::SecretKey::from_bytes(state.node_key.as_bytes()).public();
                        let statement = crate::genesis_recovery::proof_statement(
                            connection,
                            state.anchor,
                            local,
                            connection.remote_id(),
                        )
                        .map_err(|_| RotationError::Rejected)?;
                        Some(credential.root.sign(&statement).to_bytes())
                    }
                    _ => None,
                }
            };
            if let Some(proof) = proof {
                exchange.write_fixed(&proof).await?;
            }
            Some(profile[0])
        } else {
            None
        };
        Self::receive_rotation_payload(node, connection, &exchange, mode, profile, None)
            .await
            .map(Some)
    }

    async fn receive_rotation_payload(
        node: &mut RotationNode<'_>,
        connection: &(impl AuthenticatedControl + ?Sized),
        exchange: &RotationExchange,
        mode: ReceiptMode,
        profile: Option<u8>,
        queried_proposal: Option<(&CompletionQuery<'_>, [u8; 32])>,
    ) -> Result<RotationProgress, RotationError> {
        let deadline = exchange.deadline;
        let offer = RotationHistory::decode(&exchange.read_frame().await?)?;
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
            .map_err(|_| RotationError::Rejected)?;
        let (binding, expected, history_stage) = {
            let state = node.access(deadline).await?;
            state.rotation_connection(connection)?;
            if let Some(profile) = profile {
                state.check_original_rotation_provider(profile, connection.remote_id())?;
            }
            let proposal = verify_proposal(state.anchor, &offer.proposal)?;
            if let Some((_, binding)) = queried_proposal {
                offer.check_query_hit(state.anchor, binding)?;
            }
            let initiator = VerifyingKey::from_bytes(&proposal.initiator)
                .map_err(|_| RotationError::Rejected)?;
            if !proposal.retained.contains(peer.as_bytes())
                || !proposal
                    .retained
                    .contains(state.node_key.verifying_key().as_bytes())
            {
                return Err(RotationError::Rejected);
            }
            // A current, root-authorized proposal already applies to these
            // proved members. Persist its pause before a long history transfer;
            // staged originals alone never create a rotation or a receipt.
            if offer.completion.is_none()
                && proposal.previous_generation == state.scope.secret_generation()
                && state.is_member(state.node_key.verifying_key())
                && state.is_member(peer)
                && state.is_member(initiator)
            {
                state.check_rotation_sender(connection, peer)?;
                state.store.save_rotation(&offer.proposal).await?;
            }
            let (binding, expected) =
                offer.binding(state.anchor, *connection.remote_id().as_bytes())?;
            (binding, expected, state.store.rotation_history_stage())
        };
        let (history, verified) = if let Some(history) = offer.inline {
            (history, None)
        } else {
            let previous = history_stage.checkpoint().await;
            let (authorization, records, verified) = wire_io(
                deadline,
                crate::admission_history_wire::receive(
                    &exchange.control,
                    crate::admission_history_wire::PAGED_HISTORY,
                    binding,
                    previous,
                    |checkpoint| {
                        let history_stage = history_stage.clone();
                        async move {
                            if checkpoint.authorization != expected {
                                return Err(std::io::ErrorKind::InvalidData.into());
                            }
                            history_stage
                                .save(&checkpoint)
                                .await
                                .map_err(std::io::Error::other)
                        }
                    },
                ),
            )
            .await?;
            if authorization != expected {
                return Err(RotationError::Rejected);
            }
            (records, verified)
        };
        let signed = offer.proposal;
        let completion = offer.completion;
        let predecessor = offer.predecessor;
        let pending = {
            let mut state = node.access(deadline).await?;
            state.rotation_connection(connection)?;
            if let Some(profile) = profile {
                state.check_original_rotation_provider(profile, connection.remote_id())?;
            }
            let proposal = verify_proposal(state.anchor, &signed)?;
            if !proposal
                .retained
                .contains(connection.remote_id().as_bytes())
                || !proposal
                    .retained
                    .contains(state.node_key.verifying_key().as_bytes())
            {
                return Err(RotationError::Rejected);
            }
            if let Some(verified) = verified {
                state
                    .store
                    .apply_verified_history(&history, verified)
                    .await?;
            } else {
                for (header, body) in history {
                    state
                        .store
                        .ingest(&ManagementRecord::new(header, body.as_deref()))
                        .await?;
                }
                state.store.apply_ready().await?;
            }
            state.refresh_authorization();
            state.check_rotation_sender(connection, peer)?;
            // An acknowledged predecessor can still be staged at this recipient
            // after the initiator has begun the next round. Apply only its exact
            // durable root decision, never infer completion from a later proposal.
            if state.scope.secret_generation() < proposal.previous_generation
                && let Some(previous) = state
                    .store
                    .rotation_at(proposal.previous_generation)
                    .await?
            {
                let (previous_signed, previous_completion) =
                    predecessor.ok_or(RotationError::Rejected)?;
                if previous.signed != previous_signed {
                    return Err(RotationError::Rejected);
                }
                state
                    .accept_rotation_completion(previous, previous_completion)
                    .await?;
                state.rotation_connection(connection)?;
            }
            if let Some(completion) = completion {
                let rotation = state
                    .store
                    .rotation_at(proposal.generation)
                    .await?
                    .filter(|rotation| rotation.signed == signed)
                    .ok_or(RotationError::Rejected)?;
                if let Some((query, selected)) = queried_proposal {
                    // History may have changed membership during the proof. Rebuild
                    // from durable evidence while holding the final writer lease.
                    let plan = state
                        .reconciliation(state.store.pending_rotations().await?)
                        .await?;
                    let secret = staged_material(&state.directory, &rotation)?;
                    let settlement = plan.settle(
                        &state.store.authorization(),
                        peer,
                        query,
                        selected,
                        completion,
                        &secret,
                    )?;
                    let decision = settlement
                        .winner
                        .completion
                        .as_ref()
                        .ok_or(RotationError::Rejected)?;
                    state
                        .store
                        .save_rotation_completion(
                            &rotation,
                            decision,
                            true,
                            Some((settlement.high_water, &settlement.retire)),
                        )
                        .await?;
                    state.resume_rotation_activation().await?;
                } else {
                    state
                        .accept_rotation_completion(rotation, completion)
                        .await?;
                }
                None
            } else {
                let initiator = VerifyingKey::from_bytes(&proposal.initiator)
                    .map_err(|_| RotationError::Rejected)?;
                if !state.is_member(initiator)
                    || (connection.alpn() == ADMISSION_ROTATION_ALPN
                        && proposal.previous_generation != state.scope.secret_generation())
                    || (connection.alpn() == ROTATION_DELIVERY_ALPN
                        && proposal.generation <= state.scope.secret_generation())
                {
                    return Err(RotationError::Rejected);
                }
                // Persist the non-secret, root-authorized pause before waiting for
                // replacement bytes. A crash before secret commit reopens paused
                // with no acknowledgement, rather than resuming admission early.
                state.store.save_rotation(&signed).await?;
                Some(SavedRotation::new(signed, proposal, None)?)
            }
        };
        if let Some(rotation) = pending {
            let mut bytes = Zeroizing::new([0; 32]);
            exchange.read_fixed(&mut *bytes).await?;
            {
                let state = node.access(deadline).await?;
                state.check_current_rotation(&rotation).await?;
                state.check_rotation_sender(connection, peer)?;
                if let Some(profile) = profile {
                    state.check_original_rotation_provider(profile, connection.remote_id())?;
                }
                #[cfg(feature = "replica-test-hooks")]
                state
                    .store
                    .observe(crate::management_store::RecordCheckpoint::RotationSecretReceived);
                let secret = AdmissionSecret::from_saved(*bytes);
                let proposal = &rotation.proposal;
                save_staged(&state.store, &state.directory, proposal, &secret).await?;
                state.check_current_rotation(&rotation).await?;
                state.check_rotation_sender(connection, peer)?;
                state.stage_rotation_gate(&rotation).await?;
                #[cfg(feature = "replica-test-hooks")]
                state
                    .store
                    .observe(crate::management_store::RecordCheckpoint::RotationSecretSaved);
                let ack = state.durable_rotation_ack(&rotation)?;
                state.store.save_rotation_ack(&rotation, &ack).await?;
                #[cfg(feature = "replica-test-hooks")]
                let mut tamper_forwarded = false;
                let wire_ack = match mode {
                    ReceiptMode::Normal => ack,
                    #[cfg(feature = "replica-test-hooks")]
                    ReceiptMode::Fault(RotationAckFault::ForgedForwardedSignature) => {
                        tamper_forwarded = true;
                        ack
                    }
                    #[cfg(feature = "replica-test-hooks")]
                    ReceiptMode::Fault(RotationAckFault::ForgedSignature) => {
                        let mut forged = ack;
                        forged.signature[0] ^= 1;
                        forged
                    }
                    #[cfg(feature = "replica-test-hooks")]
                    ReceiptMode::Fault(RotationAckFault::WrongIdentity(key)) => Signed::sign(
                        ACK_DOMAIN,
                        &Acknowledgement {
                            proposal: rotation.proposal_hash,
                            member: *key.verifying_key().as_bytes(),
                        },
                        &key,
                    )?,
                    #[cfg(feature = "replica-test-hooks")]
                    ReceiptMode::Fault(RotationAckFault::PreviousRotation) => {
                        let previous: Vec<u8> = sqlx::query_scalar("SELECT proposal FROM admission_rotations WHERE generation<? ORDER BY generation DESC LIMIT 1")
                        .bind(rotation.proposal.generation as i64).fetch_one(&state.store.pool).await.map_err(StoreError::from)?;
                        let signed: Signed = decode(&previous)?;
                        let proposal = verify_proposal(state.anchor, &signed)?;
                        let saved: Vec<u8> = sqlx::query_scalar("SELECT acknowledgement FROM admission_rotation_acks WHERE rotation=? AND member=?")
                        .bind(proposal.id.as_slice()).bind(state.node_key.verifying_key().as_bytes().as_slice())
                        .fetch_one(&state.store.pool).await.map_err(StoreError::from)?;
                        let stale: Signed = decode(&saved)?;
                        verify_ack(&stale, &SavedRotation::new(signed, proposal, None)?)?;
                        stale
                    }
                };
                let retained = state.retained_members();
                let forwarded = state
                    .store
                    .rotation_acks(&rotation)
                    .await?
                    .into_iter()
                    .filter(|(member, _)| {
                        retained.contains(member)
                            && member != state.node_key.verifying_key().as_bytes()
                    })
                    .map(|(_, ack)| ack)
                    .collect::<Vec<_>>();
                #[cfg(feature = "replica-test-hooks")]
                let forwarded = if tamper_forwarded {
                    let mut mutated = forwarded;
                    let other = mutated
                        .iter_mut()
                        .find(|ack| {
                            verify_ack(ack, &rotation).is_ok_and(|member| {
                                member != *state.node_key.verifying_key().as_bytes()
                            })
                        })
                        .ok_or(RotationError::Rejected)?;
                    other.signature[0] ^= 1;
                    mutated
                } else {
                    forwarded
                };
                // Keep the fence and the wire ACK ordered under the node lock.
                exchange
                    .write_frame(&encode(&(wire_ack, forwarded))?)
                    .await?;
                #[cfg(feature = "replica-test-hooks")]
                state.store.observe(
                    crate::management_store::RecordCheckpoint::RotationAcknowledgementSent,
                );
            }
        } else {
            exchange.write_fixed(b"DONE").await?;
        }
        let mut saved = [0; 4];
        exchange.read_fixed(&mut saved).await?;
        if &saved != b"SAVE" {
            return Err(RotationError::Rejected);
        }
        exchange.write_fixed(b"RCVD").await?;
        exchange.finish_send().await?;
        if profile == Some(2) {
            let _ = timeout_at(deadline, connection.revocation_handle().closed()).await;
        }
        let progress = node
            .access(deadline)
            .await?
            .rotation_progress()
            .await?
            .ok_or(RotationError::Rejected)?;
        if progress.stage == RotationStage::Complete {
            history_stage.clear(Some((binding, expected))).await?;
        }
        Ok(progress)
    }

    fn check_rotation_sender(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        peer: VerifyingKey,
    ) -> Result<(), RotationError> {
        self.rotation_connection(connection)?;
        if !self.is_member(self.node_key.verifying_key()) || !self.is_member(peer) {
            return Err(RotationError::Rejected);
        }
        Ok(())
    }

    fn check_original_rotation_provider(
        &self,
        profile: u8,
        provider: iroh::EndpointId,
    ) -> Result<(), RotationError> {
        let original = match profile {
            1 => self.join.map(|binding| binding.invitation.contact),
            2 => self.recovery.map(|binding| binding.contact),
            _ => None,
        };
        if original == Some(provider) {
            Ok(())
        } else {
            Err(RotationError::Rejected)
        }
    }

    async fn accept_rotation_completion(
        &mut self,
        rotation: SavedRotation,
        signed: Signed,
    ) -> Result<(), RotationError> {
        let local = self.node_key.verifying_key();
        let completed = verify_completion(&rotation, self.anchor.root, &signed)?;
        if !completed.retained.contains(local.as_bytes())
            || (rotation.completion.is_none()
                && !self.store.has_rotation_ack(&rotation, local).await?)
        {
            return Err(RotationError::Rejected);
        }
        if self.scope.secret_generation() < rotation.proposal.generation {
            staged_material(&self.directory, &rotation)?;
        }
        self.store
            .save_rotation_completion(&rotation, &signed, true, None)
            .await?;
        self.resume_rotation_activation().await
    }
}

#[cfg(test)]
mod paged_rotation_tests {
    use super::*;
    use crate::admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN};
    use crate::management_auth::ManagementExtension;
    use crate::manual_admission::{AdmissionStage, ManualAdmissionError, ManualExchange};
    use iroh::endpoint::{ControlConnection, RestrictedEndpoint};
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::Header;
    use std::{
        net::Ipv4Addr,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    async fn control_pair(
        client: &RestrictedEndpoint,
        server: &RestrictedEndpoint,
        alpn: &[u8],
    ) -> (Arc<ControlConnection>, Arc<ControlConnection>) {
        let target = iroh::EndpointAddr::new(server.id()).with_addrs(server.addr().addrs);
        let (outgoing, incoming) = tokio::join!(client.connect_control(target, alpn), async {
            server
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
        },);
        (Arc::new(outgoing.unwrap()), Arc::new(incoming.unwrap()))
    }

    async fn admit(admin: &mut NativeNetwork, path: &Path) -> NativeNetwork {
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let code = admin.issue_precode(expires, Some(1)).await.unwrap();
        let mut member = NativeNetwork::join(path, code.invitation()).await.unwrap();
        let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let me = member.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        ae.set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec()]);
        for contact in 0..16 {
            let (client, server) = control_pair(&me, &ae, ADMISSION_REQUEST_ALPN).await;
            let receiving = async {
                let ManualExchange::Materials(material) =
                    member.request_precode_admission(&client, &code).await?
                else {
                    panic!("a valid precode must deliver authorized material")
                };
                member.complete_manual_admission(material).await
            };
            let (received, sent) = tokio::join!(receiving, admin.serve_precode_admission(&server));
            client.close(0u32.into(), b"admission contact finished");
            server.close(0u32.into(), b"admission contact finished");
            if matches!(received, Ok(AdmissionStage::Complete)) {
                assert!(matches!(sent, Ok(AdmissionStage::Complete)));
                assert_eq!(admin.precode_usage(&code).await.unwrap(), 1);
                me.close().await;
                ae.close().await;
                return member;
            }
            eprintln!(
                "PAGED_ROTATION_NEW_ADMISSION_RETRY contact={contact} received={received:?} sent={sent:?}"
            );
        }
        panic!("new-generation admission did not complete")
    }

    async fn deliver(admin: &mut NativeNetwork, member: &mut NativeNetwork) {
        let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let me = member.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        for contact in 0..16 {
            let (client, server) = control_pair(&ae, &me, ADMISSION_ROTATION_ALPN).await;
            let (sent, received) = tokio::join!(
                admin.distribute_admission_rotation(&client),
                member.receive_admission_rotation(&server),
            );
            if sent.is_ok() && received.is_ok() {
                ae.close().await;
                me.close().await;
                return;
            }
            let saved = member.store.rotation_history_stage().checkpoint().await;
            eprintln!(
                "PAGED_ROTATION_RETRY contact={contact} cursor={} sent={sent:?} received={received:?}",
                saved
                    .as_ref()
                    .map_or(0, |checkpoint| checkpoint.records.len())
            );
        }
        panic!("rotation did not complete within explicit resumed contacts")
    }

    async fn takeover_after_miss(
        successor: NativeNetwork,
        reachable: &mut NativeNetwork,
        offline: VerifyingKey,
        session: &mut ManagementSession,
        credential: GenesisCredential,
    ) -> (NativeNetwork, RotationProgress) {
        use crate::admission_rotation_wire::ProbeOutcome;
        let progress = successor.rotation_progress().await.unwrap().unwrap();
        let mut lookup = successor
            .takeover_search(progress.id, &progress.retained)
            .await
            .unwrap();
        lookup.record(offline, ProbeOutcome::Unreachable);
        let client_endpoint = successor.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let server_endpoint = reachable.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let (client, server) =
            control_pair(&client_endpoint, &server_endpoint, ROTATION_DELIVERY_ALPN).await;
        let shared = Mutex::new(successor);
        let proposals = [lookup.binding()];
        let mut serving = RotationNode::Exclusive(reachable);
        let (found, served) = tokio::join!(
            NativeNetwork::query_rotation_completion(&shared, &client, &proposals),
            NativeNetwork::receive_rotation_with_mode(&mut serving, &server, ReceiptMode::Normal)
        );
        assert!(!found.unwrap());
        assert!(served.unwrap().is_none());
        lookup.record(reachable.node_key.verifying_key(), ProbeOutcome::Miss);
        client_endpoint.close().await;
        server_endpoint.close().await;
        let mut successor = shared.into_inner();
        let next = successor
            .confirm_rotation(session, credential, Some(progress.id), false, Some(&lookup))
            .await
            .unwrap();
        (successor, next)
    }

    #[cfg(feature = "replica-test-hooks")]
    #[tokio::test]
    async fn interrupted_local_and_received_decisions_stay_fenced_until_active() {
        use crate::management_store::RecordCheckpoint::{self, *};
        use futures_util::FutureExt;
        use std::panic::AssertUnwindSafe;

        let interrupts: [fn(RecordCheckpoint); 3] = [
            |event| assert_ne!(event, RotationCommitSaved),
            |event| assert_ne!(event, RotationMaterialPublished),
            |event| assert_ne!(event, RotationCredentialPinned),
        ];
        for interrupt in interrupts {
            for reopen in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut admin = NativeNetwork::create(dir.path().join("admin"))
                    .await
                    .unwrap();
                let mut member = admit(&mut admin, &dir.path().join("member")).await;
                let mut session = admin.begin_management_session();
                let credential = admin.saved_genesis_credential().unwrap();
                let start = admin
                    .begin_admission_rotation(&mut session, credential)
                    .await
                    .unwrap();
                deliver(&mut admin, &mut member).await;
                admin.store.set_checkpoint_observer(interrupt);
                assert!(
                    AssertUnwindSafe(admin.finish_admission_rotation(&mut session))
                        .catch_unwind()
                        .await
                        .is_err()
                );
                let saved = admin.store.saved_rotation().await.unwrap().unwrap();
                let decision = saved.completion.unwrap();
                let proposal = member.store.saved_rotation().await.unwrap().unwrap();
                member.store.set_checkpoint_observer(interrupt);
                assert!(
                    AssertUnwindSafe(member.accept_rotation_completion(proposal, decision.clone()))
                        .catch_unwind()
                        .await
                        .is_err()
                );
                for mut node in [admin, member] {
                    assert!(matches!(
                        node.store.ensure_admissions_open().await,
                        Err(StoreError::AdmissionPaused)
                    ));
                    assert_eq!(
                        node.rotation_progress().await.unwrap().unwrap().stage,
                        RotationStage::Distributing
                    );
                    assert_eq!(node.scope.secret_generation(), 0);
                    if reopen {
                        let path = node.directory.clone();
                        node.close().await;
                        node = NativeNetwork::open(path).await.unwrap();
                    } else {
                        node.store.set_checkpoint_observer(|_| {});
                        node.resume_rotation_activation().await.unwrap();
                    }
                    node.store.ensure_admissions_open().await.unwrap();
                    assert_eq!(
                        node.rotation_progress().await.unwrap().unwrap().stage,
                        RotationStage::Complete
                    );
                    assert_eq!(node.scope.secret_generation(), start.generation);
                    let tag = node.secret.as_ref().unwrap().fingerprint(&node.scope);
                    assert_eq!(tag, saved.proposal.fingerprint);
                    assert!(
                        node.store
                            .current_admission_matches(&node.scope, &tag)
                            .await
                            .unwrap()
                    );
                    let bytes: Vec<u8> =
                        sqlx::query_scalar("SELECT completion FROM admission_rotations")
                            .fetch_one(&node.store.pool)
                            .await
                            .unwrap();
                    assert_eq!(bytes, encode(&decision).unwrap());
                    node.close().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn recipient_retries_failed_publication_without_another_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let mut admin = NativeNetwork::create(dir.path().join("admin"))
            .await
            .unwrap();
        let mut member = admit(&mut admin, &dir.path().join("member")).await;
        let mut session = admin.begin_management_session();
        let credential = admin.saved_genesis_credential().unwrap();
        admin
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        deliver(&mut admin, &mut member).await;
        let completed = admin.finish_admission_rotation(&mut session).await.unwrap();
        let saved = admin.store.saved_rotation().await.unwrap().unwrap();
        let decision = saved.completion.unwrap();
        let proposal = member.store.saved_rotation().await.unwrap().unwrap();
        let target = member.directory.join("admission.material");
        let old = member.directory.join("prior");
        fs::rename(&target, &old).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(
            member
                .accept_rotation_completion(proposal, decision.clone())
                .await
                .is_err()
        );
        assert!(matches!(
            member.store.ensure_admissions_open().await,
            Err(StoreError::AdmissionPaused)
        ));
        assert_eq!(member.scope.secret_generation(), 0);
        assert_eq!(
            member.rotation_progress().await.unwrap().unwrap().stage,
            RotationStage::Distributing
        );
        fs::remove_dir(&target).unwrap();
        fs::rename(old, target).unwrap();
        member.rotation_delivery_plan().await.unwrap();
        member.store.ensure_admissions_open().await.unwrap();
        assert_eq!(
            member.rotation_progress().await.unwrap().unwrap(),
            completed
        );
        assert_eq!(member.scope, admin.scope);
        let retried = member.store.saved_rotation().await.unwrap().unwrap();
        assert!(retried.completion.as_ref() == Some(&decision));
        member.close().await;
        admin.close().await;
    }

    #[tokio::test]
    async fn historical_completion_never_reactivates_suspended_rejoin_material() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let mut node = NativeNetwork::create(&path).await.unwrap();
        let invitation = node.manual_invitation().unwrap();
        let mut session = node.begin_management_session();
        let credential = node.saved_genesis_credential().unwrap();
        node.begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        let complete = node.finish_admission_rotation(&mut session).await.unwrap();
        let removal = ManagementAction::RemoveMember(node.status().node_id);
        node.confirm_genesis_action(
            &mut session,
            node.saved_genesis_credential().unwrap(),
            removal,
            Duration::from_secs(60),
        )
        .unwrap();
        node.manage(&mut session, removal).await.unwrap();
        node.begin_rejoin(invitation).await.unwrap();
        node.resume_rotation_activation().await.unwrap();
        assert!(node.secret.is_none());
        node.close().await;
        let mut reopened = NativeNetwork::open(path).await.unwrap();
        reopened.resume_rotation_activation().await.unwrap();
        assert_eq!(reopened.scope.secret_generation(), complete.generation);
        assert!(reopened.secret.is_none());
        reopened.close().await;
    }

    #[tokio::test]
    async fn takeover_recovers_the_prior_commit_after_a_lost_completion() {
        let directory = tempfile::tempdir().unwrap();
        let b_path = directory.path().join("b");
        let mut a = NativeNetwork::create(directory.path().join("a"))
            .await
            .unwrap();
        let mut b = admit(&mut a, &b_path).await;
        let mut c = admit(&mut a, &directory.path().join("c")).await;
        let credential = a.saved_genesis_credential().unwrap();
        let seed = *credential.root.as_bytes();
        let genesis = a.anchor.genesis;
        let mut a_session = a.begin_management_session();
        let first = a
            .begin_admission_rotation(&mut a_session, credential)
            .await
            .unwrap();
        deliver(&mut a, &mut b).await;
        deliver(&mut a, &mut c).await;
        let completed = a.finish_admission_rotation(&mut a_session).await.unwrap();
        assert_eq!(completed.stage, RotationStage::Complete);
        assert_eq!(a.scope.secret_generation(), first.generation);
        assert_eq!(b.scope.secret_generation(), 0);

        // A's completion never reached B. B publishes the takeover from G0
        // and C receives/stages it while A is already on G1.
        let mut b_session = b.begin_management_session();
        let (mut b, takeover) = takeover_after_miss(
            b,
            &mut c,
            a.node_key.verifying_key(),
            &mut b_session,
            GenesisCredential::from_saved(seed, genesis),
        )
        .await;
        assert_eq!(takeover.generation, first.generation + 1);
        assert_eq!(b.scope.secret_generation(), 0);
        deliver(&mut b, &mut c).await;
        b.close().await;
        let mut b = NativeNetwork::open(&b_path).await.unwrap();
        let fenced = b
            .store
            .rotation_at(first.generation)
            .await
            .unwrap()
            .unwrap();
        let old_ack = b.durable_rotation_ack(&fenced).unwrap();
        assert!(
            b.store
                .has_rotation_ack(&fenced, b.node_key.verifying_key())
                .await
                .unwrap()
        );
        assert!(b.store.save_rotation_ack(&fenced, &old_ack).await.is_err());
        assert!(b.store.save_rotation(&fenced.signed).await.is_err());

        // A can still authenticate directly at G1 despite B's G2 takeover.
        deliver(&mut a, &mut b).await;
        assert_eq!(
            b.rotation_progress().await.unwrap(),
            Some(completed.clone())
        );
        assert_eq!(a.scope, b.scope);
        assert_eq!(
            a.secret.as_ref().unwrap().fingerprint(&a.scope),
            b.secret.as_ref().unwrap().fingerprint(&b.scope)
        );
        assert!(!b_path.join(material_name(takeover.generation)).exists());
        b.store.ensure_admissions_open().await.unwrap();

        // C's normal receive slot contains G2. Its completion query still
        // proves G1 and retrieves the exact signed decision from B.
        let b_endpoint = b.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let c_endpoint = c.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let proposals = c
            .rotation_reconciliation_plan()
            .await
            .unwrap()
            .remove(&b_endpoint.id())
            .unwrap();
        let (client, server) = control_pair(&c_endpoint, &b_endpoint, ROTATION_DELIVERY_ALPN).await;
        let shared_c = Mutex::new(c);
        let (queried, served) = tokio::join!(
            NativeNetwork::query_rotation_completion(&shared_c, &client, &proposals),
            b.receive_admission_rotation(&server),
        );
        assert!(queried.unwrap());
        assert_eq!(served.unwrap(), completed);
        let c = shared_c.into_inner();
        assert_eq!(c.scope, a.scope);
        b_endpoint.close().await;
        c_endpoint.close().await;

        // A portable replacement must inherit the allocation fence, not
        // the discarded proposal, material or receipts.
        use crate::native_client::NativeClient;
        use crate::resources::{ResourceConfig, ResourceTable, ResourceUse};
        let mut config = ResourceConfig::with_defaults(ResourceTable {
            revision: 2,
            resources: vec![],
        });
        config.replacement = Some(vec![]);
        config.disabled_uses = [
            ResourceUse::Observation,
            ResourceUse::Lookup,
            ResourceUse::Signaling,
            ResourceUse::DataRelay,
        ]
        .into();
        b.save_resource_configuration(&config).unwrap();
        c.save_resource_configuration(&config).unwrap();
        let source = NativeClient::start(b, Ipv4Addr::LOCALHOST).await.unwrap();
        let capsule = directory.path().join("capsule");
        let target = directory.path().join("restored");
        let passphrase = "rotation replacement test";
        source
            .prepare_node_replacement(&capsule, passphrase)
            .await
            .unwrap();
        let restored = NativeClient::restore_node_replacement_from(
            &capsule,
            &target,
            Ipv4Addr::LOCALHOST,
            passphrase,
        )
        .await
        .unwrap();
        let witness = NativeClient::start(c, Ipv4Addr::LOCALHOST).await.unwrap();
        restored
            .complete_node_replacement(witness.address())
            .await
            .unwrap();
        witness.close().await.unwrap();
        restored.close().await.unwrap();
        let mut b = NativeNetwork::open(&target).await.unwrap();
        assert_eq!(b.scope.secret_generation(), first.generation);
        assert_eq!(
            b.store.rotation_high_water().await.unwrap(),
            takeover.generation
        );
        assert!(
            b.store
                .rotation_at(takeover.generation)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!target.join(material_name(takeover.generation)).exists());
        let abandoned: i64 =
            sqlx::query_scalar("SELECT count(*) FROM admission_rotation_acks WHERE rotation=?")
                .bind(takeover.id.as_slice())
                .fetch_one(&b.store.pool)
                .await
                .unwrap();
        assert_eq!(abandoned, 0);

        // The abandoned G2 is not reused by B, and A can stage the new
        // proposal because it is based on the committed G1.
        let mut b_session = b.begin_management_session();
        let rebased = b
            .begin_admission_rotation(&mut b_session, GenesisCredential::from_saved(seed, genesis))
            .await
            .unwrap();
        assert_eq!(rebased.generation, takeover.generation + 1);
        let saved = b.store.saved_rotation().await.unwrap().unwrap();
        assert_eq!(saved.proposal.previous_generation, first.generation);
        deliver(&mut b, &mut a).await;
        assert_eq!(a.rotation_progress().await.unwrap().unwrap().id, rebased.id);
        b.close().await;
        a.close().await;
    }

    #[tokio::test]
    async fn expanded_retained_set_restarts_the_round_and_requires_fresh_receipts() {
        let directory = tempfile::tempdir().unwrap();
        let mut admin = NativeNetwork::create(directory.path().join("admin"))
            .await
            .unwrap();
        let mut other = admit(&mut admin, &directory.path().join("other")).await;
        let mut session = admin.begin_management_session();
        let promote = ManagementAction::AppointAdministrator(other.node_key.verifying_key());
        admin
            .confirm_genesis_action(
                &mut session,
                admin.saved_genesis_credential().unwrap(),
                promote,
                Duration::from_secs(60),
            )
            .unwrap();
        let applied = admin.manage(&mut session, promote).await.unwrap();
        let record = admin
            .store
            .get_record(applied.record)
            .await
            .unwrap()
            .unwrap();
        other
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
        // This valid admission completes at another administrator before it
        // sees the pause; its signed Add arrives at the initiator afterwards.
        let mut newcomer = admit(&mut other, &directory.path().join("newcomer")).await;
        let credential = admin.saved_genesis_credential().unwrap();
        let first = admin
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        deliver(&mut admin, &mut other).await;
        let old = admin.store.saved_rotation().await.unwrap().unwrap();
        let stale_ack = old.sign_ack(&other.node_key).unwrap();
        let admission = other.store.applied_records().await.unwrap().pop().unwrap();
        admin
            .ingest_management_record(admission.header(), admission.body())
            .await
            .unwrap();
        assert!(matches!(
            admin.finish_admission_rotation(&mut session).await,
            Err(RotationError::RetainedChanged)
        ));

        let credential = admin.saved_genesis_credential().unwrap();
        let next = admin
            .resume_admission_rotation(&mut session, credential, first.id)
            .await
            .unwrap();
        assert_ne!(next.id, first.id);
        assert_eq!(next.generation, first.generation + 1);
        assert!(next.retained.contains(&newcomer.node_key.verifying_key()));
        assert_eq!(next.acknowledged, vec![admin.node_key.verifying_key()]);
        let replacement = admin.store.saved_rotation().await.unwrap().unwrap();
        assert!(
            admin
                .store
                .save_rotation_ack(&replacement, &stale_ack)
                .await
                .is_err()
        );
        assert!(
            admin
                .store
                .save_rotation_ack(&old, &stale_ack)
                .await
                .is_err()
        );
        assert!(admin.store.save_rotation(&old.signed).await.is_err());
        assert_eq!(admin.scope.secret_generation(), 0);
        assert!(matches!(
            admin.store.ensure_admissions_open().await,
            Err(StoreError::AdmissionPaused)
        ));

        deliver(&mut admin, &mut other).await;
        deliver(&mut admin, &mut newcomer).await;
        assert_eq!(
            admin
                .finish_admission_rotation(&mut session)
                .await
                .unwrap()
                .stage,
            RotationStage::Complete
        );
        assert!(session.rotation.is_none());
        for member in [&mut other, &mut newcomer] {
            deliver(&mut admin, member).await;
            assert_eq!(member.scope.secret_generation(), next.generation);
            assert_eq!(
                member.rotation_progress().await.unwrap().unwrap().id,
                next.id
            );
            member.store.ensure_admissions_open().await.unwrap();
        }
        newcomer.close().await;
        other.close().await;
        admin.close().await;
    }

    #[tokio::test]
    async fn surviving_root_holder_takes_over_a_lost_initiators_paused_rotation() {
        let directory = tempfile::tempdir().unwrap();
        let mut lost = NativeNetwork::create(directory.path().join("lost"))
            .await
            .unwrap();
        let mut successor = admit(&mut lost, &directory.path().join("successor")).await;
        let mut peer = admit(&mut lost, &directory.path().join("peer")).await;
        let credential = lost.saved_genesis_credential().unwrap();
        let seed = *credential.root.as_bytes();
        let genesis = lost.anchor.genesis;
        let lost_id = lost.node_key.verifying_key();
        let mut first_session = lost.begin_management_session();
        let first = lost
            .begin_admission_rotation(&mut first_session, credential)
            .await
            .unwrap();
        deliver(&mut lost, &mut successor).await;
        deliver(&mut lost, &mut peer).await;
        lost.close().await;
        drop(first_session);

        let mut session = successor.begin_management_session();
        let wrong = GenesisCredential::from_saved(*SigningKey::generate().as_bytes(), genesis);
        assert!(matches!(
            successor
                .resume_admission_rotation(&mut session, wrong, first.id)
                .await,
            Err(RotationError::Management(
                ManagementError::InvalidCredential
            ))
        ));
        assert!(matches!(
            successor
                .resume_admission_rotation(
                    &mut session,
                    GenesisCredential::from_saved(seed, genesis),
                    first.id
                )
                .await,
            Err(RotationError::Rejected)
        ));
        let (mut successor, next) = takeover_after_miss(
            successor,
            &mut peer,
            lost_id,
            &mut session,
            GenesisCredential::from_saved(seed, genesis),
        )
        .await;
        assert_eq!(next.initiator, successor.node_key.verifying_key());
        assert_eq!(next.generation, first.generation + 1);
        assert_ne!(next.id, first.id);
        assert!(next.retained.contains(&lost_id));
        deliver(&mut successor, &mut peer).await;
        assert!(matches!(
            successor.finish_admission_rotation(&mut session).await,
            Err(RotationError::Waiting)
        ));

        // Taking over does not revoke a member. Explicitly remove the device
        // that will never return, using a distinct single-use confirmation.
        let remove = ManagementAction::RemoveMember(lost_id);
        successor
            .confirm_genesis_action(
                &mut session,
                GenesisCredential::from_saved(seed, genesis),
                remove,
                Duration::from_secs(60),
            )
            .unwrap();
        successor.manage(&mut session, remove).await.unwrap();
        let complete = successor
            .finish_admission_rotation(&mut session)
            .await
            .unwrap();
        assert_eq!(complete.stage, RotationStage::Complete);
        assert!(!complete.retained.contains(&lost_id));
        deliver(&mut successor, &mut peer).await;
        assert_eq!(peer.scope.secret_generation(), next.generation);
        assert_eq!(peer.rotation_progress().await.unwrap(), Some(complete));
        peer.store.ensure_admissions_open().await.unwrap();
        peer.close().await;
        successor.close().await;
    }

    async fn rotation_history_case(large_bodies: bool, count: usize, check_pause: bool) {
        let directory = tempfile::tempdir().unwrap();
        let admin_path = directory.path().join("admin");
        let member_path = directory.path().join("member");
        let mut admin = NativeNetwork::create(&admin_path).await.unwrap();
        let mut member = admit(&mut admin, &member_path).await;
        let identity = member.node_key.verifying_key();
        let root = admin.saved_genesis_credential().unwrap();
        let mut waiting = if check_pause {
            // This receiver is a daily administrator with an existing
            // manual request and an unused precode before rotation starts.
            let promotion = Header::<ManagementExtension>::builder()
                .build(
                    &root.root,
                    ManagementExtension {
                        version: 1,
                        log_id: rand::random(),
                        group: GroupsExtensionArgs {
                            group_id: admin.anchor.root,
                            action: GroupAction::Promote {
                                member: GroupMember::Individual(identity),
                                access: Access::manage(),
                            },
                            dependencies: admin.store.tips(),
                        },
                    },
                )
                .encode();
            admin
                .ingest_management_record(&promotion, None)
                .await
                .unwrap();
            member
                .ingest_management_record(&promotion, None)
                .await
                .unwrap();
            let expires = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600;
            let code = member.issue_precode(expires, Some(1)).await.unwrap();
            let mut applicant = NativeNetwork::join(
                directory.path().join("waiting"),
                member.manual_invitation().unwrap(),
            )
            .await
            .unwrap();
            let ae = applicant.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
            let me = member.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
            let (client, server) = control_pair(&ae, &me, ADMISSION_REQUEST_ALPN).await;
            let (requested, served) = tokio::join!(
                applicant.request_manual_admission(&client),
                member.serve_manual_admission(&server)
            );
            assert!(matches!(requested, Ok(ManualExchange::AwaitingApproval)));
            served.unwrap();
            let request = member.manual_requests().await.unwrap().pop().unwrap();
            ae.close().await;
            me.close().await;
            Some((applicant, request, code))
        } else {
            None
        };
        let body = large_bodies.then(|| vec![7; 6 * 1024 * 1024]);
        let initial_records = admin.status().applied_count as usize;
        let mut previous = *admin.store.tips().first().unwrap();
        let mut records = Vec::new();
        for index in 0..count {
            let mut builder = Header::<ManagementExtension>::builder();
            if let Some(body) = &body {
                builder = builder.body(body);
            }
            let header = builder
                .build(
                    &root.root,
                    ManagementExtension {
                        version: 1,
                        log_id: (index as u128).to_be_bytes(),
                        group: GroupsExtensionArgs {
                            group_id: admin.anchor.root,
                            action: GroupAction::Promote {
                                member: GroupMember::Individual(admin.node_key.verifying_key()),
                                access: Access::manage(),
                            },
                            dependencies: vec![previous],
                        },
                    },
                )
                .encode();
            previous = Hash::digest(&header);
            records.push((header, body.clone()));
        }
        admin.store.apply_batch(&records).await.unwrap();
        admin.refresh_authorization();
        let originals = admin.store.applied_records().await.unwrap();
        assert!(if large_bodies {
            originals
                .iter()
                .map(|record| record.header().len() + record.body().map_or(0, <[u8]>::len))
                .sum::<usize>()
                > 16 * 1024 * 1024
        } else {
            originals.len() == initial_records + count
        });
        let mut session = admin.begin_management_session();
        let credential = admin.saved_genesis_credential().unwrap();
        let started = admin
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();

        // Stop the real connection while SQLite commits the first prefix.
        // No cursor ACK or material ACK can have been emitted yet.
        let ae = admin.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let me = member.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        let (client, server) = control_pair(&ae, &me, ADMISSION_ROTATION_ALPN).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, wait) = std::sync::mpsc::channel();
        {
            let mut db = member.store.pool.acquire().await.unwrap();
            let entered = entered.clone();
            let mut proposal_commit = true;
            db.lock_handle().await.unwrap().set_commit_hook(move || {
                if proposal_commit {
                    proposal_commit = false;
                    return true;
                }
                entered.notify_one();
                let _ = wait.recv();
                true
            });
        }
        let interrupted = async {
            tokio::join!(
                admin.distribute_admission_rotation(&client),
                member.receive_admission_rotation(&server)
            )
        };
        let stop = async {
            entered.notified().await;
            client.close(0u32.into(), b"ordinary disconnect before prefix ACK");
            server.close(0u32.into(), b"ordinary disconnect before prefix ACK");
            release.send(()).unwrap();
        };
        let ((sent, received), ()) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(interrupted, stop)
        })
        .await
        .unwrap();
        assert!(sent.is_err() && received.is_err());
        member
            .store
            .pool
            .acquire()
            .await
            .unwrap()
            .lock_handle()
            .await
            .unwrap()
            .remove_commit_hook();
        let prefix = member
            .store
            .rotation_history_stage()
            .checkpoint()
            .await
            .unwrap();
        assert!(!prefix.complete && !prefix.records.is_empty());
        assert!(prefix.records.len() < originals.len());
        assert_eq!(prefix.binding.request, started.id);
        if check_pause {
            let mut previous_operation = prefix.binding;
            previous_operation.request[0] ^= 1;
            let stage = member.store.rotation_history_stage();
            stage
                .clear(Some((previous_operation, prefix.authorization)))
                .await
                .unwrap();
            assert_eq!(
                stage.checkpoint().await.unwrap().records.to_vec(),
                prefix.records.to_vec(),
                "an older completed exchange cannot delete the current durable prefix"
            );
        }
        assert_eq!(
            prefix.binding.provider,
            *admin.node_key.verifying_key().as_bytes()
        );
        assert_eq!(member.scope.secret_generation(), 0);
        let receiving = member.rotation_progress().await.unwrap().unwrap();
        assert_eq!(receiving.id, started.id);
        assert_eq!(receiving.stage, RotationStage::Distributing);
        assert!(receiving.acknowledged.is_empty());
        assert!(
            matches!(
                member.store.ensure_admissions_open().await,
                Err(StoreError::AdmissionPaused)
            ),
            "a verified current proposal pauses admission before its history finishes"
        );
        if let Some((mut applicant, request, code)) = waiting.take() {
            let before = member.status().applied_count;
            assert!(matches!(
                member.approve_manual_admission(&request).await,
                Err(ManualAdmissionError::Store(StoreError::AdmissionPaused))
            ));
            assert_eq!(member.status().applied_count, before);
            let ae = applicant.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
            let (client, server) = control_pair(&ae, &me, PRECODE_REQUEST_ALPN).await;
            let (requested, served) = tokio::join!(
                applicant.request_precode_admission(&client, &code),
                member.serve_precode_admission(&server)
            );
            assert!(requested.is_err());
            assert!(matches!(
                served,
                Err(ManualAdmissionError::Store(StoreError::AdmissionPaused))
            ));
            assert_eq!(member.precode_usage(&code).await.unwrap(), 0);
            assert_eq!(
                applicant.status().applied_count,
                0,
                "a prefix and proposal cannot authorize an applicant"
            );
            ae.close().await;
            applicant.close().await;
        }
        assert_eq!(
            admin
                .rotation_progress()
                .await
                .unwrap()
                .unwrap()
                .acknowledged
                .len(),
            1
        );
        ae.close().await;
        me.close().await;
        member.close().await;
        admin.close().await;

        let mut admin = NativeNetwork::open(&admin_path).await.unwrap();
        let mut member = NativeNetwork::open(&member_path).await.unwrap();
        let restored = member
            .store
            .rotation_history_stage()
            .checkpoint()
            .await
            .unwrap();
        assert_eq!(restored.binding, prefix.binding);
        assert_eq!(restored.records.to_vec(), prefix.records.to_vec());
        assert!(!restored.complete);
        deliver(&mut admin, &mut member).await;
        assert_eq!(
            admin
                .rotation_progress()
                .await
                .unwrap()
                .unwrap()
                .acknowledged
                .len(),
            2
        );
        assert_eq!(
            member.scope.secret_generation(),
            0,
            "a durable receipt is not activation"
        );
        assert_eq!(member.store.applied_records().await.unwrap(), originals);
        let mut confirmation = admin.begin_management_session();
        let credential = admin.saved_genesis_credential().unwrap();
        admin
            .resume_admission_rotation(&mut confirmation, credential, started.id)
            .await
            .unwrap();
        assert_eq!(
            admin
                .finish_admission_rotation(&mut confirmation)
                .await
                .unwrap()
                .stage,
            RotationStage::Complete
        );
        deliver(&mut admin, &mut member).await;
        assert_eq!(member.scope.secret_generation(), 1);
        assert!(
            member
                .store
                .rotation_history_stage()
                .checkpoint()
                .await
                .is_none()
        );
        member.close().await;
        let member = NativeNetwork::open(&member_path).await.unwrap();
        assert_eq!(member.node_key.verifying_key(), identity);
        assert_eq!(member.scope.secret_generation(), 1);
        assert_eq!(
            member.rotation_progress().await.unwrap().unwrap().stage,
            RotationStage::Complete
        );
        let newcomer = admit(&mut admin, &directory.path().join("newcomer")).await;
        assert_eq!(newcomer.scope.secret_generation(), 1);
        assert_eq!(newcomer.admission_stage(), AdmissionStage::Complete);
        eprintln!(
            "PAGED_ROTATION_ACCEPTANCE large_bodies={large_bodies} records={} durable_prefix={} reopened=true complete=true generation=1 fresh_admission=true",
            originals.len(),
            prefix.records.len()
        );
        newcomer.close().await;
        member.close().await;
        admin.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn long_history_rotation_resumes_durable_originals_after_disconnect_and_reopen() {
        Box::pin(rotation_history_case(false, 4095, false)).await;
        Box::pin(rotation_history_case(true, 3, false)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn current_proposal_pauses_admission_before_paged_history_and_survives_reopen() {
        Box::pin(rotation_history_case(false, 129, true)).await;
    }
}

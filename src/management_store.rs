//! Small durable management-record pipeline for MIOPUNCH-24.
//!
//! Ingest commits only complete signed records. Applying a ready record and
//! saving the corresponding Groups state share one SQLite transaction. Recovery
//! replays the committed records through the same authority verifier.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use p2panda_auth::Access;
use p2panda_core::{Hash, Header, VerifyingKey};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::admission_progress::{
    AdmissionAttempt, AdmissionHistoryEntry, ApplicationProgress, RECENT_ADMISSION_ATTEMPTS,
};
use crate::admission_proof::{AdmissionScope, AdmissionSecret};
use crate::management_auth::{
    AuthError, ManagementAuth, ManagementExtension, NetworkAnchor, PreparedManagementRecord,
    RecordDecision, VerifiedOriginal, decode_complete,
};
use crate::management_orderer;
use crate::manual_admission::{AdmissionRequest, AdmissionStage, ApprovedAdmission};

pub use crate::management_auth::ManagementRecord;
use crate::node_control_backup::{ADMISSION_RETENTION, admission_commit};

/// Active entries occupy slots but are never candidates for eviction.
pub(crate) const MAX_TERMINAL_ADMISSION_HISTORY: i64 = ADMISSION_RETENTION as i64;
pub(crate) const MAX_RETAINED_MATERIAL_GENERATIONS: i64 = 1024;
pub(crate) const MAX_RETAINED_TERMINAL_PRECODES: i64 = ADMISSION_RETENTION as i64;

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0)
}

fn decode_admission_request(row: &sqlx::sqlite::SqliteRow) -> Result<AdmissionRequest, StoreError> {
    let applicant = row
        .try_get::<Vec<u8>, _>("applicant")?
        .try_into()
        .map_err(|_| StoreError::Corrupt("admission applicant"))?;
    let request_id = row
        .try_get::<Vec<u8>, _>("request_id")?
        .try_into()
        .map_err(|_| StoreError::Corrupt("admission request id"))?;
    Ok(AdmissionRequest {
        applicant: VerifyingKey::from_bytes(&applicant)
            .map_err(|_| StoreError::Corrupt("admission applicant"))?,
        request_id,
    })
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite storage failed: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("management record failed verification: {0}")]
    Auth(#[from] AuthError),
    #[error("Groups state could not be encoded: {0}")]
    Encode(#[from] p2panda_core::cbor::EncodeError),
    #[error("Groups state could not be decoded: {0}")]
    Decode(#[from] p2panda_core::cbor::DecodeError),
    #[error("database is pinned to a different network anchor")]
    WrongAnchor,
    #[error("pending management predecessors exceed the 4096-record or 16MiB budget")]
    PendingBudget,
    #[error("admission generation is older, reused with a different secret, or invalid")]
    InvalidAdmission,
    #[error("admission and approved-material delivery are paused for secret rotation")]
    AdmissionPaused,
    #[error("no admission delivery slot is available")]
    AdmissionFull,
    #[error(
        "precode is stopped, expired, exhausted, revoked, or has inconsistent consumption evidence"
    )]
    PrecodeStopped,
    #[error("durable management state is inconsistent: {0}")]
    Corrupt(&'static str),
    #[error("simulated process interruption")]
    Interrupted,
}

/// One network's complete signed history and locally committed authority view.
/// The caller must supply an anchor obtained from a trusted source.
pub struct ManagementStore {
    pub(crate) pool: SqlitePool,
    anchor: NetworkAnchor,
    view: Arc<RwLock<CommittedView>>,
    pending_commit: Option<PendingCommit>,
    authorization_gate: Option<crate::admission_gate::AdmissionGate>,
    publication: Arc<Mutex<()>>,
    pub(crate) changes: crate::state_observation::StateChanges,
    pub(crate) staged_admission:
        Arc<tokio::sync::Mutex<Option<crate::admission_history_wire::HistoryCheckpoint>>>,
    pub(crate) rotation_files: crate::native_files::PrivateFileOwner,
    pub(crate) staged_rotation:
        Arc<tokio::sync::Mutex<Option<crate::admission_history_wire::HistoryCheckpoint>>>,
    #[cfg(test)]
    pub(crate) original_read_queries: std::sync::atomic::AtomicUsize,
    #[cfg(feature = "replica-test-hooks")]
    checkpoint_observer: Option<fn(RecordCheckpoint)>,
}

struct CommittedView {
    auth: Arc<ManagementAuth>,
    applied_count: i64,
}

struct PendingCommit {
    task: tokio::task::JoinHandle<Result<(), StoreError>>,
}

pub(crate) struct AuthorizationRead<'a>(RwLockReadGuard<'a, CommittedView>);
impl std::ops::Deref for AuthorizationRead<'_> {
    type Target = ManagementAuth;
    fn deref(&self) -> &ManagementAuth {
        &self.0.auth
    }
}

enum AuthorizationChange {
    Replace(ManagementAuth),
    Append(PreparedManagementRecord),
}

pub(crate) struct LocalAdmissionDelivery<'a> {
    pub(crate) receipt: crate::admission_progress::AdmissionReceipt,
    pub(crate) contact: &'a iroh::EndpointAddr,
    pub(crate) base_request_id: [u8; 16],
}

/// Real durability boundaries available only to explicit fault-injection
/// builds. Observers can terminate the test process without altering storage.
#[cfg(feature = "replica-test-hooks")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordCheckpoint {
    OrdererRecordVerified,
    MigrationValidated,
    MigrationSwitched,
    MigrationSourceExitCommitted,
    RotationInitialMaterialSaved,
    RotationProposalSaved,
    RotationSecretReceived,
    RotationSecretSaved,
    RotationAcknowledgementSent,
    RotationAcknowledgementReceived,
    RotationAcknowledgementSaved,
    RotationCommitSaved,
    RotationMaterialPublished,
    RotationCredentialPinned,
    RecoveryProofSaved,
    RecoveryHistoryVerified,
    RecoveryHistorySaved,
    RecoveryGrantCommitted,
    RecoveryRejoinPrepared,
    RecoveryRejoinPublished,
    AuthorizationPrepared,
    AuthorizationSent,
    AuthorizationAcknowledged,
    SecretPrepared,
    SecretSent,
    CompletionAcknowledged,
    DeliveryComplete,
    AuthorizationVerified,
    AuthorizationSaved,
    SecretReceived,
    SecretFilePublished,
    SecretSaved,
    CompletionSent,
    AdmissionReceiptSettled,
    AdmissionReceiptTimedOut,
    BeforePrecodeCommit,
    AfterPrecodeCommit,
    BeforeStorageCommit,
    AfterStorageCommit,
    AfterOrdererSelect,
    BeforeGroupsCommit,
    AfterGroupsCommit,
}

impl ManagementStore {
    pub async fn open(path: impl AsRef<Path>, anchor: NetworkAnchor) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&pool)
            .await?;
        if !matches!(version, 0 | 1) {
            return Err(StoreError::Corrupt("unsupported management schema"));
        }
        // The history stage owns a separate, idempotent pool initializer.
        // Stamp the schema only after that initializer and the anchor check.
        if version == 0 {
            crate::admission_history_store::initialize(&pool).await?;
        }
        let mut tx = pool.begin().await?;
        if version == 0 {
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS management_anchor (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    root BLOB NOT NULL,
                    genesis BLOB NOT NULL
                )",
            )
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_deliveries (
                    applicant BLOB NOT NULL,
                    request_id BLOB NOT NULL,
                    authorization BLOB,
                    phase INTEGER NOT NULL DEFAULT 0 CHECK (phase BETWEEN 0 AND 3),
                    PRIMARY KEY (applicant, request_id)
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_completion_receipts (
                    applicant BLOB NOT NULL,
                    request_id BLOB NOT NULL,
                    authorization BLOB NOT NULL,
                    PRIMARY KEY (applicant, request_id, authorization)
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS local_admission_attempt (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    request_id BLOB NOT NULL,
                    progress INTEGER NOT NULL CHECK (progress BETWEEN 0 AND 4),
                    authorization BLOB
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS pending_admission_receipts (
                    receipt BLOB PRIMARY KEY,
                    contact TEXT NOT NULL
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS management_recoveries (
                    target BLOB NOT NULL,
                    attempt BLOB NOT NULL,
                    authorization BLOB,
                    proof_statement BLOB NOT NULL,
                    proof_signature BLOB NOT NULL,
                    phase INTEGER NOT NULL CHECK (phase BETWEEN 1 AND 3),
                    PRIMARY KEY (target, attempt)
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS recovery_history_offers (
                    target BLOB NOT NULL, attempt BLOB NOT NULL, tips BLOB NOT NULL,
                    PRIMARY KEY (target, attempt, tips),
                    FOREIGN KEY (target, attempt) REFERENCES management_recoveries(target, attempt)
                ) WITHOUT ROWID",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_rejections (
                    applicant BLOB NOT NULL, request_id BLOB NOT NULL,
                    PRIMARY KEY (applicant, request_id)
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS precodes (
                token BLOB PRIMARY KEY, origin BLOB NOT NULL, expires INTEGER NOT NULL,
                max_uses INTEGER, used INTEGER NOT NULL DEFAULT 0,
                stopped INTEGER NOT NULL DEFAULT 0,
                revoked INTEGER NOT NULL DEFAULT 0
            )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS precode_redemptions (
                token BLOB NOT NULL, applicant BLOB NOT NULL, request_id BLOB NOT NULL,
                PRIMARY KEY(token, applicant, request_id)
            )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS management_records (
                    arrival INTEGER PRIMARY KEY AUTOINCREMENT,
                    id BLOB NOT NULL UNIQUE,
                    header BLOB NOT NULL,
                    body BLOB,
                    applied_order INTEGER UNIQUE,
                    rejected_reason TEXT
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS management_view (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    applied_count INTEGER NOT NULL,
                    state BLOB NOT NULL
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS management_admission (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    generation INTEGER NOT NULL,
                    credential_fingerprint BLOB NOT NULL
                )",
            )
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_rotations (
                generation INTEGER PRIMARY KEY, proposal BLOB NOT NULL,
                completion BLOB
            )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_rotation_activation (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    generation INTEGER NOT NULL REFERENCES admission_rotations(generation)
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_rotation_high_water (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    generation INTEGER NOT NULL
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_rotation_acks (
                rotation BLOB NOT NULL, member BLOB NOT NULL, acknowledgement BLOB NOT NULL,
                PRIMARY KEY (rotation, member)
            )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS admission_material_generations (
                request_id BLOB PRIMARY KEY, generation INTEGER NOT NULL CHECK (generation >= 0)
            )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS pending_rejoin_material (request_id BLOB PRIMARY KEY)",
            )
            .execute(&mut *tx)
            .await?;

            for statement in [
                "CREATE INDEX IF NOT EXISTS admission_deliveries_request ON admission_deliveries(request_id)",
                "CREATE INDEX IF NOT EXISTS precode_redemptions_request ON precode_redemptions(applicant, request_id)",
            ] {
                sqlx::query(statement).execute(&mut *tx).await?;
            }

            sqlx::query("INSERT OR IGNORE INTO management_anchor VALUES (1, ?, ?)")
                .bind(anchor.root.as_bytes().as_slice())
                .bind(anchor.genesis.as_bytes().as_slice())
                .execute(&mut *tx)
                .await?;
            management_orderer::initialize_in(&mut tx).await?;
            let empty = ManagementAuth::new(anchor);
            sqlx::query("INSERT OR IGNORE INTO management_view VALUES (1, 0, ?)")
                .bind(empty.member_view_bytes()?)
                .execute(&mut *tx)
                .await?;
            sqlx::query("PRAGMA user_version = 1")
                .execute(&mut *tx)
                .await?;
        } else {
            // A versioned store can still lack the derived readiness index.
            // Repair its schema before restore rebuilds rows from originals.
            let needs_repair: bool = sqlx::query_scalar(
                "SELECT count(*) <> 6 FROM sqlite_master
                 WHERE (type = 'table' AND name IN (
                     'management_requirements', 'management_waiting', 'management_pending_budget'))
                    OR (type = 'index' AND name IN (
                     'management_requirements_dependency', 'management_waiting_ready', 'management_rejected'))",
            )
            .fetch_one(&mut *tx)
            .await?;
            if needs_repair {
                management_orderer::initialize_in(&mut tx).await?;
            }
        }
        let pinned = sqlx::query("SELECT root, genesis FROM management_anchor WHERE singleton = 1")
            .fetch_one(&mut *tx)
            .await?;
        let root: Vec<u8> = pinned.try_get("root")?;
        let genesis: Vec<u8> = pinned.try_get("genesis")?;
        if root != anchor.root.as_bytes() || genesis != anchor.genesis.as_bytes() {
            return Err(StoreError::WrongAnchor);
        }

        // Device proofs are resumable, but never part of the authority view.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS device_proof_pages (
                revision INTEGER PRIMARY KEY AUTOINCREMENT,
                scope BLOB NOT NULL, binding BLOB NOT NULL,
                first_record INTEGER NOT NULL, complete INTEGER NOT NULL,
                originals BLOB NOT NULL, UNIQUE(scope, first_record)
             )",
        )
        .execute(&mut *tx)
        .await?;
        let snapshot =
            sqlx::query("SELECT applied_count, state FROM management_view WHERE singleton = 1")
                .fetch_one(&mut *tx)
                .await?;
        let applied_count: i64 = snapshot.try_get("applied_count")?;
        let state: Vec<u8> = snapshot.try_get("state")?;
        let mut auth = ManagementAuth::new(anchor);
        let mut cursor = i64::MIN;
        let mut count = 0;
        loop {
            let rows = sqlx::query(
                "SELECT applied_order,id,header,body FROM management_records
                 WHERE applied_order >= ? ORDER BY applied_order LIMIT 64",
            )
            .bind(cursor)
            .fetch_all(&mut *tx)
            .await?;
            if rows.is_empty() {
                break;
            }
            let last: i64 = rows.last().unwrap().try_get("applied_order")?;
            count += rows.len() as i64;
            auth = tokio::task::spawn_blocking(move || {
                let mut records = Vec::with_capacity(rows.len());
                for row in rows {
                    let id: Vec<u8> = row.try_get("id")?;
                    let header: Vec<u8> = row.try_get("header")?;
                    if id != Hash::digest(&header).as_bytes() {
                        return Err(StoreError::Corrupt("record id differs from signed header"));
                    }
                    records.push((header, row.try_get("body")?));
                }
                auth.replay_page(&records)?;
                Ok::<_, StoreError>(auth)
            })
            .await
            .map_err(|_| StoreError::Corrupt("management replay worker stopped"))??;
            let Some(next) = last.checked_add(1) else {
                break;
            };
            cursor = next;
        }
        if count != applied_count || auth.headers().len() as i64 != applied_count {
            return Err(StoreError::Corrupt(
                "applied count differs from committed records",
            ));
        }
        if auth.member_view_bytes()? != state {
            return Err(StoreError::Corrupt(
                "saved Groups view differs from signed replay",
            ));
        }
        tx.commit().await?;
        management_orderer::restore(&pool, anchor).await?;
        let store = Self {
            pool,
            anchor,
            view: Arc::new(RwLock::new(CommittedView {
                auth: Arc::new(auth),
                applied_count,
            })),
            pending_commit: None,
            authorization_gate: None,
            publication: Arc::default(),
            changes: Default::default(),
            staged_admission: Arc::default(),
            rotation_files: Default::default(),
            staged_rotation: Arc::default(),
            #[cfg(test)]
            original_read_queries: Default::default(),
            #[cfg(feature = "replica-test-hooks")]
            checkpoint_observer: None,
        };
        let mut tx = store.pool.begin().await?;
        Self::prune_terminal_admission(&mut tx, None).await?;
        tx.commit().await?;
        store.restore_admission_history().await?;
        store.rotation_history_stage().restore().await?;
        Ok(store)
    }

    #[cfg(feature = "replica-test-hooks")]
    pub fn set_checkpoint_observer(&mut self, observer: fn(RecordCheckpoint)) {
        self.checkpoint_observer = Some(observer);
    }

    #[cfg(feature = "replica-test-hooks")]
    pub(crate) fn observe(&self, checkpoint: RecordCheckpoint) {
        if let Some(observer) = self.checkpoint_observer {
            observer(checkpoint);
        }
    }

    /// Pin the active local admission credential before accepting bootstrap
    /// sessions. Reopening the database cannot silently restore an older
    /// generation or substitute another secret for the same generation.
    pub async fn set_current_admission(
        &mut self,
        scope: &AdmissionScope,
        secret: &AdmissionSecret,
    ) -> Result<(), StoreError> {
        self.commit_admission_material(scope, secret, None).await
    }

    pub(crate) async fn commit_admission_material(
        &self,
        scope: &AdmissionScope,
        secret: &AdmissionSecret,
        delivery: Option<LocalAdmissionDelivery<'_>>,
    ) -> Result<(), StoreError> {
        if scope.network_id() != self.anchor.root.as_bytes() {
            return Err(StoreError::WrongAnchor);
        }
        let generation: i64 = scope
            .secret_generation()
            .try_into()
            .map_err(|_| StoreError::InvalidAdmission)?;
        let fingerprint = secret.fingerprint(scope);
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT generation, credential_fingerprint FROM management_admission WHERE singleton = 1")
            .fetch_optional(&mut *tx).await?;
        match row {
            Some(row) => {
                let old_generation: i64 = row.try_get("generation")?;
                let old_fingerprint: Vec<u8> = row.try_get("credential_fingerprint")?;
                if generation < old_generation
                    || (generation == old_generation && old_fingerprint != fingerprint)
                {
                    return Err(StoreError::InvalidAdmission);
                }
                if generation > old_generation {
                    let updated = sqlx::query("UPDATE management_admission SET generation = ?, credential_fingerprint = ? WHERE singleton = 1 AND generation < ?")
                        .bind(generation).bind(fingerprint.as_slice()).bind(generation).execute(&mut *tx).await?;
                    if updated.rows_affected() != 1 {
                        return Err(StoreError::InvalidAdmission);
                    }
                }
            }
            None => {
                sqlx::query("INSERT INTO management_admission VALUES (1, ?, ?)")
                    .bind(generation)
                    .bind(fingerprint.as_slice())
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if let Some(LocalAdmissionDelivery {
            receipt,
            contact,
            base_request_id,
        }) = delivery
        {
            let changed = sqlx::query(
                "UPDATE local_admission_attempt SET progress = 3
                WHERE request_id = ? AND authorization = ? AND progress IN (2, 3)",
            )
            .bind(receipt.request_id.as_slice())
            .bind(receipt.authorization.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM pending_rejoin_material WHERE request_id = ?")
                .bind(base_request_id.as_slice())
                .execute(&mut *tx)
                .await?;
            if changed.rows_affected() != 1 {
                return Err(StoreError::Corrupt(
                    "saved admission does not match the active delivery",
                ));
            }
            let contact = serde_json::to_string(contact)
                .map_err(|_| StoreError::Corrupt("admission receipt contact"))?;
            sqlx::query(
                "INSERT OR IGNORE INTO pending_admission_receipts (receipt, contact) VALUES (?, ?)",
            )
            .bind(receipt.encode().as_slice())
            .bind(contact)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn current_admission_matches(
        &self,
        scope: &AdmissionScope,
        fingerprint: &[u8; 32],
    ) -> Result<bool, StoreError> {
        let row = sqlx::query("SELECT generation, credential_fingerprint FROM management_admission WHERE singleton = 1")
            .fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(false) };
        let generation: i64 = row.try_get("generation")?;
        let tag: Vec<u8> = row.try_get("credential_fingerprint")?;
        Ok(scope.network_id() == self.anchor.root.as_bytes()
            && generation >= 0
            && scope.secret_generation() == generation as u64
            && tag == fingerprint)
    }

    pub(crate) async fn expected_admission_generation(
        &self,
        request_id: [u8; 16],
    ) -> Result<Option<u64>, StoreError> {
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT generation FROM admission_material_generations WHERE request_id=?",
        )
        .bind(request_id.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        generation
            .map(|generation| {
                generation
                    .try_into()
                    .map_err(|_| StoreError::InvalidAdmission)
            })
            .transpose()
    }

    pub(crate) async fn pending_rejoin_material(
        &self,
        request_id: [u8; 16],
    ) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pending_rejoin_material WHERE request_id = ?)",
        )
        .bind(request_id.as_slice())
        .fetch_one(&self.pool)
        .await?)
    }

    pub(crate) async fn mark_pending_rejoin(
        &self,
        request_id: [u8; 16],
        previous: Option<[u8; 16]>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM pending_rejoin_material WHERE request_id IS NOT ?")
            .bind(previous.as_ref().map(|id| id.as_slice()))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO pending_rejoin_material VALUES (?)")
            .bind(request_id.as_slice())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn save_expected_admission_generation(
        &self,
        request_id: [u8; 16],
        generation: u64,
    ) -> Result<(), StoreError> {
        let generation: i64 = generation
            .try_into()
            .map_err(|_| StoreError::InvalidAdmission)?;
        let mut tx = self.pool.begin().await?;
        let saved = sqlx::query(
            "INSERT INTO admission_material_generations VALUES (?, ?)
             ON CONFLICT(request_id) DO UPDATE SET generation=excluded.generation
             WHERE generation<=excluded.generation",
        )
        .bind(request_id.as_slice())
        .bind(generation)
        .execute(&mut *tx)
        .await?;
        if saved.rows_affected() != 1 {
            return Err(StoreError::InvalidAdmission);
        }
        Self::prune_terminal_admission(&mut tx, Some(request_id)).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn prune_bounded_history(&self) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        Self::prune_terminal_admission(&mut tx, None).await?;
        management_orderer::quarantine_dependents(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Called within the writer's transaction. Only load retention metadata
    /// under pressure; never pull bearer tokens or signed history into the plan.
    pub(crate) async fn prune_admission_results(
        db: &mut sqlx::SqliteConnection,
    ) -> Result<(), StoreError> {
        let (code_count, delivery_count): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM precodes), (SELECT count(*) FROM admission_deliveries)",
        )
        .fetch_one(&mut *db)
        .await?;
        if code_count <= MAX_RETAINED_TERMINAL_PRECODES
            && delivery_count <= MAX_TERMINAL_ADMISSION_HISTORY
        {
            return Ok(());
        }
        let codes: Vec<(i64, bool)> = sqlx::query_as(
            "SELECT p.rowid, (p.stopped != 0 OR p.revoked != 0 OR p.expires <= ?
                    OR (p.max_uses IS NOT NULL AND p.used >= p.max_uses))
                AND p.used = (SELECT count(*) FROM precode_redemptions r WHERE r.token=p.token)
                AND NOT EXISTS (
                    SELECT 1 FROM precode_redemptions r LEFT JOIN admission_deliveries d
                    ON d.applicant=r.applicant AND d.request_id=r.request_id
                    WHERE r.token=p.token AND d.authorization IS NULL
                )
             FROM precodes p ORDER BY p.rowid",
        )
        .bind(unix_now_secs())
        .fetch_all(&mut *db)
        .await?;
        let rows: Vec<(i64, Option<i64>, bool)> = sqlx::query_as(
            "SELECT d.rowid, p.rowid,
                (d.authorization IS NOT NULL AND d.phase=3)
                OR (d.authorization IS NULL AND r.applicant IS NULL AND EXISTS (
                    SELECT 1 FROM admission_rejections a
                    WHERE a.applicant=d.applicant AND a.request_id=d.request_id
                ))
             FROM admission_deliveries d
             LEFT JOIN precode_redemptions r ON r.applicant=d.applicant AND r.request_id=d.request_id
             LEFT JOIN precodes p ON p.token=r.token ORDER BY d.rowid",
        )
        .fetch_all(&mut *db)
        .await?;
        if rows.len() as i64 != delivery_count {
            return Err(StoreError::Corrupt("request consumed more than one code"));
        }
        let deliveries = rows
            .iter()
            .map(|&(_, code, finished)| (code, finished))
            .collect::<Vec<_>>();
        let evict = admission_commit(&codes, &deliveries).map_err(|_| StoreError::AdmissionFull)?;
        for index in evict.deliveries {
            sqlx::query("DELETE FROM admission_deliveries WHERE rowid=?")
                .bind(rows[index].0)
                .execute(&mut *db)
                .await?;
        }
        for index in evict.codes {
            sqlx::query("DELETE FROM precode_redemptions WHERE token=(SELECT token FROM precodes WHERE rowid=?)")
                .bind(codes[index].0)
                .execute(&mut *db)
                .await?;
            sqlx::query("DELETE FROM precodes WHERE rowid=?")
                .bind(codes[index].0)
                .execute(&mut *db)
                .await?;
        }
        Ok(())
    }

    async fn prune_terminal_admission(
        db: &mut sqlx::SqliteConnection,
        protected_generation_request: Option<[u8; 16]>,
    ) -> Result<(), StoreError> {
        // Opening an existing inventory or finishing an old request is not
        // new admission. Independently issued live codes can exceed the
        // portable limit. Keep them readable; export still checks verify_shape.
        match Self::prune_admission_results(db).await {
            Ok(()) | Err(StoreError::AdmissionFull) => {}
            Err(error) => return Err(error),
        }

        // Prune orphaned/oldest admission rejections no longer linked to a
        // retained delivery or the active local admission attempt.
        sqlx::query(
            "DELETE FROM admission_rejections
             WHERE NOT EXISTS (
                 SELECT 1 FROM admission_deliveries d
                 WHERE d.applicant = admission_rejections.applicant
                   AND d.request_id = admission_rejections.request_id
             )
             AND NOT EXISTS (
                 SELECT 1 FROM local_admission_attempt a
                 WHERE a.request_id = admission_rejections.request_id
             )
             AND rowid NOT IN (
                 SELECT rowid FROM admission_rejections
                 ORDER BY rowid DESC
                 LIMIT ?
             )",
        )
        .bind(MAX_TERMINAL_ADMISSION_HISTORY)
        .execute(&mut *db)
        .await?;

        // Prune oldest admission material generation records that are no
        // longer needed by the active local attempt, pending rejoin material,
        // active deliveries, or the caller's current request.
        sqlx::query(
            "DELETE FROM admission_material_generations
             WHERE (? IS NULL OR request_id != ?)
               AND NOT EXISTS (
                   SELECT 1 FROM local_admission_attempt a
                   WHERE a.request_id = admission_material_generations.request_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM pending_rejoin_material p
                   WHERE p.request_id = admission_material_generations.request_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM admission_deliveries d
                   WHERE d.request_id = admission_material_generations.request_id
                     AND (
                         (d.authorization IS NOT NULL AND d.phase < 3)
                         OR (d.authorization IS NULL AND NOT EXISTS (
                             SELECT 1 FROM admission_rejections r
                             WHERE r.applicant = d.applicant AND r.request_id = d.request_id
                         ))
                     )
               )
               AND rowid NOT IN (
                   SELECT rowid FROM admission_material_generations
                   ORDER BY rowid DESC
                   LIMIT ?
               )",
        )
        .bind(
            protected_generation_request
                .as_ref()
                .map(|id| id.as_slice()),
        )
        .bind(
            protected_generation_request
                .as_ref()
                .map(|id| id.as_slice()),
        )
        .bind(MAX_RETAINED_MATERIAL_GENERATIONS)
        .execute(&mut *db)
        .await?;

        Ok(())
    }

    /// Only the restricted handler, after matching the claimed applicant to
    /// the actual TLS peer, records requests. No grant is implied by receipt.
    pub(crate) async fn record_admission_request(
        &self,
        request: &AdmissionRequest,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO admission_deliveries (applicant, request_id) VALUES (?, ?)",
        )
        .bind(request.applicant.as_bytes().as_slice())
        .bind(request.request_id.as_slice())
        .execute(&mut *tx)
        .await?;
        let inserted = result.rows_affected() != 0;
        if inserted {
            Self::prune_admission_results(&mut tx).await?;
        }
        tx.commit().await?;
        if inserted {
            self.changes.publish();
        }
        Ok(())
    }

    pub(crate) async fn admission_history(&self) -> Result<Vec<AdmissionHistoryEntry>, StoreError> {
        let rows = sqlx::query("SELECT d.applicant, d.request_id, d.authorization, d.phase,
                EXISTS (SELECT 1 FROM admission_rejections r WHERE r.applicant = d.applicant AND r.request_id = d.request_id) AS rejected
            FROM admission_deliveries d ORDER BY d.rowid DESC LIMIT ?")
            .bind(RECENT_ADMISSION_ATTEMPTS as i64)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|row| {
                let request = decode_admission_request(&row)?;
                let authorization = row
                    .try_get::<Option<Vec<u8>>, _>("authorization")?
                    .map(|value| {
                        value
                            .try_into()
                            .map(Hash::from_bytes)
                            .map_err(|_| StoreError::Corrupt("admission authorization"))
                    })
                    .transpose()?;
                Ok(AdmissionHistoryEntry::from_evidence(
                    request.applicant,
                    request.request_id,
                    authorization,
                    row.try_get("rejected")?,
                    row.try_get::<i64, _>("phase")? == 3,
                ))
            })
            .collect()
    }

    pub(crate) async fn local_admission_progress(
        &self,
    ) -> Result<Option<(AdmissionAttempt, Option<Hash>)>, StoreError> {
        let Some(row) = sqlx::query("SELECT request_id, progress, authorization FROM local_admission_attempt WHERE singleton = 1")
            .fetch_optional(&self.pool).await? else { return Ok(None) };
        let request = row
            .try_get::<Vec<u8>, _>("request_id")?
            .try_into()
            .map_err(|_| StoreError::Corrupt("local admission request id"))?;
        let progress = match row.try_get::<i64, _>("progress")? {
            0 => ApplicationProgress::Created,
            1 => ApplicationProgress::Delivered,
            2 => ApplicationProgress::Authorized,
            3 => ApplicationProgress::Complete,
            4 => ApplicationProgress::Rejected,
            _ => return Err(StoreError::Corrupt("local admission progress")),
        };
        let authorization = row
            .try_get::<Option<Vec<u8>>, _>("authorization")?
            .map(|bytes| {
                bytes
                    .try_into()
                    .map(Hash::from_bytes)
                    .map_err(|_| StoreError::Corrupt("local admission authorization"))
            })
            .transpose()?;
        Ok(Some((
            AdmissionAttempt {
                request_id: request,
                progress,
            },
            authorization,
        )))
    }

    pub(crate) async fn save_local_admission_progress(
        &self,
        request_id: [u8; 16],
        progress: ApplicationProgress,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("INSERT INTO local_admission_attempt (singleton, request_id, progress) VALUES (1, ?, ?)
            ON CONFLICT(singleton) DO UPDATE SET request_id = excluded.request_id, progress = excluded.progress,
                authorization = CASE WHEN request_id = excluded.request_id THEN authorization ELSE NULL END
            WHERE request_id != excluded.request_id OR progress < excluded.progress")
            .bind(request_id.as_slice())
            .bind(progress as i64)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() != 0 {
            self.changes.publish();
        }
        Ok(())
    }

    pub(crate) async fn save_local_admission_authorization(
        &self,
        request_id: [u8; 16],
        authorization: Hash,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE local_admission_attempt SET authorization = ? WHERE request_id = ?")
            .bind(authorization.as_bytes().as_slice())
            .bind(request_id.as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn pending_admission_receipts(
        &self,
    ) -> Result<
        Vec<(
            crate::admission_progress::AdmissionReceipt,
            iroh::EndpointAddr,
        )>,
        StoreError,
    > {
        let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "SELECT receipt, contact FROM pending_admission_receipts ORDER BY rowid",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(bytes, contact)| {
                let receipt = crate::admission_progress::AdmissionReceipt::decode(
                    bytes
                        .try_into()
                        .map_err(|_| StoreError::Corrupt("admission receipt"))?,
                );
                let contact = serde_json::from_str(&contact)
                    .map_err(|_| StoreError::Corrupt("admission receipt contact"))?;
                Ok((receipt, contact))
            })
            .collect()
    }

    pub(crate) async fn settle_admission_receipt(
        &self,
        receipt: crate::admission_progress::AdmissionReceipt,
    ) -> Result<(), StoreError> {
        let pool = self.pool.clone();
        let mut cached = self.staged_admission.clone().lock_owned().await;
        tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            sqlx::query("DELETE FROM pending_admission_receipts WHERE receipt = ?")
                .bind(receipt.encode().as_slice())
                .execute(&mut *tx)
                .await?;
            let matches_history = match sqlx::query(
                "SELECT binding, authorization FROM admission_history_stage WHERE singleton=1",
            )
            .fetch_optional(&mut *tx)
            .await?
            {
                Some(meta) => {
                    let binding: Vec<u8> = meta.try_get("binding")?;
                    let binding: crate::admission_history_wire::HistoryBinding =
                        p2panda_core::cbor::decode_cbor_strict(binding.as_slice())?;
                    let authorization: Vec<u8> = meta.try_get("authorization")?;
                    let authorization = Hash::from_bytes(
                        authorization
                            .try_into()
                            .map_err(|_| StoreError::Corrupt("admission history authorization"))?,
                    );
                    binding.request == receipt.request_id
                        && authorization == receipt.authorization
                        && binding.anchor.genesis == receipt.genesis
                }
                None => false,
            };
            if matches_history {
                sqlx::query("DELETE FROM admission_history_originals")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM admission_history_stage")
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            if matches_history {
                *cached = None;
            }
            Ok(())
        })
        .await
        .map_err(|_| StoreError::Corrupt("admission receipt settlement task failed"))?
    }

    pub(crate) async fn admission_requests(&self) -> Result<Vec<AdmissionRequest>, StoreError> {
        let rows =
            sqlx::query("SELECT applicant, request_id FROM admission_deliveries ORDER BY rowid")
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(decode_admission_request).collect()
    }

    pub(crate) async fn pending_admissions(&self) -> Result<Vec<AdmissionRequest>, StoreError> {
        let rows = sqlx::query(
            "SELECT d.applicant, d.request_id FROM admission_deliveries d
             WHERE d.authorization IS NULL AND NOT EXISTS (
                 SELECT 1 FROM admission_rejections r
                 WHERE r.applicant = d.applicant AND r.request_id = d.request_id
             )
             ORDER BY d.rowid",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(decode_admission_request).collect()
    }

    pub(crate) async fn admission_rejected(
        &self,
        request: &AdmissionRequest,
    ) -> Result<bool, StoreError> {
        Ok(
            sqlx::query(
                "SELECT 1 FROM admission_rejections WHERE applicant = ? AND request_id = ?",
            )
            .bind(request.applicant.as_bytes().as_slice())
            .bind(request.request_id.as_slice())
            .fetch_optional(&self.pool)
            .await?
            .is_some(),
        )
    }

    pub(crate) async fn save_admission_rejection(
        &self,
        request: &AdmissionRequest,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO admission_rejections (applicant, request_id) VALUES (?, ?)",
        )
        .bind(request.applicant.as_bytes().as_slice())
        .bind(request.request_id.as_slice())
        .execute(&mut *tx)
        .await?;
        let changed = result.rows_affected() != 0;
        if changed {
            Self::prune_terminal_admission(&mut tx, None).await?;
        }
        tx.commit().await?;
        if changed {
            self.changes.publish();
        }
        Ok(())
    }

    pub(crate) async fn approved_admission(
        &self,
        request: &AdmissionRequest,
    ) -> Result<Option<ApprovedAdmission>, StoreError> {
        let row = sqlx::query("SELECT authorization, phase FROM admission_deliveries WHERE applicant = ? AND request_id = ?")
            .bind(request.applicant.as_bytes().as_slice()).bind(request.request_id.as_slice())
            .fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(None) };
        let authorization: Option<Vec<u8>> = row.try_get("authorization")?;
        let Some(authorization) = authorization else {
            return Ok(None);
        };
        let phase: i64 = row.try_get("phase")?;
        let stage = match phase {
            1 => AdmissionStage::Approved,
            2 => AdmissionStage::PendingMaterials,
            3 => AdmissionStage::Complete,
            _ => return Err(StoreError::Corrupt("admission phase")),
        };
        Ok(Some(ApprovedAdmission {
            request: request.clone(),
            authorization: Hash::from_bytes(
                authorization
                    .try_into()
                    .map_err(|_| StoreError::Corrupt("admission authorization"))?,
            ),
            stage,
        }))
    }

    /// The signed Add and its reusable delivery result share one durable
    /// transaction. After a crash, retry applies this exact record instead of
    /// producing another Add. This is the shared local persistence boundary;
    /// a request must already have been authenticated and recorded. Callers
    /// must recover/apply and verify the current grant before reporting an
    /// approved result or sending material; this commit alone is not admission.
    pub async fn save_admission_approval(
        &self,
        request: &AdmissionRequest,
        record: &ManagementRecord,
    ) -> Result<(), StoreError> {
        let header = decode_complete(record.header(), record.body(), self.anchor)?;
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE admission_deliveries SET authorization = ?, phase = 1 WHERE applicant = ? AND request_id = ? AND authorization IS NULL AND NOT EXISTS (SELECT 1 FROM admission_rejections r WHERE r.applicant = admission_deliveries.applicant AND r.request_id = admission_deliveries.request_id)")
            .bind(header.hash().as_bytes().as_slice())
            .bind(request.applicant.as_bytes().as_slice()).bind(request.request_id.as_slice())
            .execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(StoreError::Corrupt("request is absent or already approved"));
        }
        Self::insert_record(&mut tx, &header, record.header(), record.body()).await?;
        tx.commit().await?;
        self.changes.publish();
        Ok(())
    }

    pub(crate) async fn advance_admission_delivery(
        &self,
        approved: &ApprovedAdmission,
        stage: AdmissionStage,
    ) -> Result<(), StoreError> {
        let phase = match stage {
            AdmissionStage::Approved => 1,
            AdmissionStage::PendingMaterials => 2,
            AdmissionStage::Complete => 3,
            AdmissionStage::AwaitingApproval => {
                return Err(StoreError::Corrupt("cannot undo admission approval"));
            }
        };
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query("UPDATE admission_deliveries SET phase = ? WHERE applicant = ? AND request_id = ? AND authorization = ? AND phase < ?")
            .bind(phase).bind(approved.request.applicant.as_bytes().as_slice())
            .bind(approved.request.request_id.as_slice()).bind(approved.authorization.as_bytes().as_slice())
            .bind(phase)
            .execute(&mut *tx).await?.rows_affected() != 0;
        if !changed {
            let current: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM admission_deliveries WHERE applicant=?1 AND request_id=?2 AND authorization=?3
                    UNION ALL
                    SELECT 1 FROM admission_completion_receipts
                    WHERE ?4 = 3 AND applicant=?1 AND request_id=?2 AND authorization=?3
                 )",
            )
            .bind(approved.request.applicant.as_bytes().as_slice())
            .bind(approved.request.request_id.as_slice())
            .bind(approved.authorization.as_bytes().as_slice())
            .bind(phase)
            .fetch_one(&mut *tx)
            .await?;
            if !current {
                return Err(StoreError::Corrupt("delivery result changed"));
            }
        }
        let terminal = changed && stage == AdmissionStage::Complete;
        if terminal {
            // This evidence must commit with the phase change: DONE is sent
            // afterwards, and pruning can already remove the original delivery.
            sqlx::query("INSERT OR IGNORE INTO admission_completion_receipts VALUES (?, ?, ?)")
                .bind(approved.request.applicant.as_bytes().as_slice())
                .bind(approved.request.request_id.as_slice())
                .bind(approved.authorization.as_bytes().as_slice())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM admission_completion_receipts WHERE rowid IN (
                    SELECT rowid FROM admission_completion_receipts ORDER BY rowid DESC LIMIT -1 OFFSET ?
                 )",
            )
            .bind(ADMISSION_RETENTION as i64)
            .execute(&mut *tx)
            .await?;
            Self::prune_terminal_admission(&mut tx, None).await?;
        }
        tx.commit().await?;
        if terminal {
            self.changes.publish();
        }
        Ok(())
    }

    /// Only the receipt protocol may consult retired delivery evidence. It
    /// still authenticates the applicant, the exact grant and current secret.
    pub(crate) async fn admission_for_receipt(
        &self,
        request: &AdmissionRequest,
        authorization: Hash,
    ) -> Result<Option<ApprovedAdmission>, StoreError> {
        if let Some(approved) = self.approved_admission(request).await?
            && approved.authorization == authorization
        {
            return Ok(Some(approved));
        }
        let completed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admission_completion_receipts
             WHERE applicant=? AND request_id=? AND authorization=?)",
        )
        .bind(request.applicant.as_bytes().as_slice())
        .bind(request.request_id.as_slice())
        .bind(authorization.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await?;
        Ok(completed.then(|| ApprovedAdmission {
            request: request.clone(),
            authorization,
            stage: AdmissionStage::Complete,
        }))
    }

    /// The returned hash means the complete record is durable, not yet applied.
    pub async fn ingest(&self, record: &ManagementRecord) -> Result<Hash, StoreError> {
        let header = record.verify_complete(self.anchor)?;
        self.ingest_verified(record, &header).await
    }

    /// The Replica driver has already verified the full body and network
    /// against this header. Share the same transaction and crash checkpoints.
    pub(crate) async fn ingest_replica(
        &self,
        original: VerifiedOriginal,
    ) -> Result<(), StoreError> {
        let (record, header) = original.into_parts();
        self.ingest_verified(&record, &header).await?;
        Ok(())
    }

    async fn ingest_verified(
        &self,
        record: &ManagementRecord,
        header: &Header<ManagementExtension>,
    ) -> Result<Hash, StoreError> {
        let id = header.hash();
        let mut tx = self.pool.begin().await?;
        let inserted = Self::insert_record(&mut tx, header, record.header(), record.body()).await?;
        #[cfg(feature = "replica-test-hooks")]
        if inserted {
            self.observe(RecordCheckpoint::BeforeStorageCommit);
        }
        tx.commit().await?;
        #[cfg(feature = "replica-test-hooks")]
        if inserted {
            self.observe(RecordCheckpoint::AfterStorageCommit);
        }
        #[cfg(not(feature = "replica-test-hooks"))]
        let _ = inserted;
        Ok(id)
    }

    /// Apply complete ordered history as one durable view update. A
    /// departure's prerequisites cannot make a grant visible on their own.
    pub(crate) async fn apply_batch(
        &mut self,
        records: &crate::service_protocol::ManagementRecords,
    ) -> Result<(), StoreError> {
        self.finish_pending_commit().await?;
        let mut next = self.authorization().clone();
        let mut additions = Vec::new();
        for (header, body) in records {
            if !next.contains_operation(Hash::digest(header)) {
                let id = next.accept_record(header, body.as_deref())?;
                additions.push((id, header, body));
            }
        }
        if additions.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        let mut next_count = self.applied_count();
        for (id, header, body) in additions {
            let verified = next.header_by_hash(id).expect("accepted header");
            Self::insert_record(&mut tx, &verified, header, body.as_deref()).await?;
            next_count += 1;
            Self::mark_record_applied(&mut tx, id.as_bytes(), next_count).await?;
        }
        self.save_view(&mut tx, next_count, &next).await?;
        self.commit_view(tx, next, next_count).await
    }

    /// Only the authenticated delta reader supplies this suffix. Never treat
    /// a manifest, a pending record, or an arbitrary replica as verified.
    pub(crate) async fn apply_member_delta(
        &mut self,
        base: &Arc<ManagementAuth>,
        records: &crate::service_protocol::ManagementRecords,
        verified: Arc<ManagementAuth>,
    ) -> Result<(), StoreError> {
        self.finish_pending_commit().await?;
        let prefix = base.headers().len();
        if !Arc::ptr_eq(base, &self.authorization_arc())
            || verified.anchor() != self.anchor
            || verified.headers().len() != prefix + records.len()
            || !verified.headers().starts_with(base.headers())
        {
            return Err(StoreError::Corrupt("member delta base changed"));
        }
        let mut tx = self.pool.begin().await?;
        let mut count = self.applied_count();
        for (expected, (header, body)) in verified.headers()[prefix..].iter().zip(records) {
            if expected != header {
                return Err(StoreError::Corrupt(
                    "member delta differs from verification",
                ));
            }
            let id = Hash::digest(header);
            let typed = verified
                .header_by_hash(id)
                .ok_or(StoreError::Corrupt("missing verified header"))?;
            Self::insert_record(&mut tx, &typed, header, body.as_deref()).await?;
            count += 1;
            Self::mark_record_applied(&mut tx, id.as_bytes(), count).await?;
        }
        self.save_view(&mut tx, count, &verified).await?;
        self.commit_view(tx, Arc::unwrap_or_clone(verified), count)
            .await?;
        // Never fold arbitrary pending originals into a trusted suffix.
        // Settle newly unblocked revocations through the ordinary orderer.
        self.apply_ready().await?;
        Ok(())
    }

    /// The history receiver already verified these exact originals in order.
    /// Reuse that view only when it extends this store's current complete prefix.
    pub(crate) async fn apply_verified_history(
        &mut self,
        records: &crate::service_protocol::ManagementRecords,
        verified: ManagementAuth,
    ) -> Result<(), StoreError> {
        self.finish_pending_commit().await?;
        if verified.headers().len() != records.len()
            || verified
                .headers()
                .iter()
                .zip(records)
                .any(|(header, record)| header != &record.0)
        {
            return Err(StoreError::Corrupt("verified management records differ"));
        }
        if !verified
            .headers()
            .starts_with(self.authorization().headers())
        {
            return self.apply_batch(records).await;
        }
        let existing = self.authorization().headers().len();
        if existing == records.len() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        let mut count = self.applied_count();
        for (header, body) in records.iter().skip(existing) {
            let id = Hash::digest(header);
            let typed = verified
                .header_by_hash(id)
                .expect("verified history header");
            Self::insert_record(&mut tx, &typed, header, body.as_deref()).await?;
            count += 1;
            Self::mark_record_applied(&mut tx, id.as_bytes(), count).await?;
        }
        self.save_view(&mut tx, count, &verified).await?;
        self.commit_view(tx, verified, count).await
    }

    /// Once COMMIT is handed to SQLite, cancelling its waiter cannot roll it
    /// back reliably. Keep commitment and live authority publication under one
    /// owner, and retain the result for this instance even when nobody awaits it.
    async fn commit_view(
        &mut self,
        tx: sqlx::Transaction<'static, sqlx::Sqlite>,
        auth: ManagementAuth,
        applied_count: i64,
    ) -> Result<(), StoreError> {
        self.commit_change(tx, AuthorizationChange::Replace(auth), applied_count)
            .await
    }

    async fn commit_change(
        &mut self,
        tx: sqlx::Transaction<'static, sqlx::Sqlite>,
        change: AuthorizationChange,
        applied_count: i64,
    ) -> Result<(), StoreError> {
        let view = self.view.clone();
        let gate = self.authorization_gate.clone();
        let publication = self.publication.clone();
        let changes = self.changes.clone();
        #[cfg(feature = "replica-test-hooks")]
        let observer = self.checkpoint_observer;
        let task = tokio::spawn(async move {
            tx.commit().await?;
            #[cfg(feature = "replica-test-hooks")]
            if let Some(observer) = observer {
                observer(RecordCheckpoint::AfterGroupsCommit);
            }
            let _publication = publication.lock().expect("management publication lock");
            let mut committed = view.write().expect("management view lock");
            match change {
                AuthorizationChange::Replace(auth) => committed.auth = Arc::new(auth),
                AuthorizationChange::Append(record) => {
                    Arc::make_mut(&mut committed.auth).apply_prepared(record);
                }
            }
            committed.applied_count = applied_count;
            if let Some(gate) = gate {
                Self::update_gate(&committed.auth, &gate);
            }
            changes.publish();
            Ok(())
        });
        self.pending_commit = Some(PendingCommit { task });
        self.finish_pending_commit().await
    }

    async fn finish_pending_commit(&mut self) -> Result<(), StoreError> {
        let Some(pending) = &mut self.pending_commit else {
            return Ok(());
        };
        let result = (&mut pending.task).await;
        self.pending_commit.take();
        result.map_err(|_| StoreError::Corrupt("management commit task failed"))?
    }

    pub(crate) fn attach_authorization_gate(&mut self, gate: crate::admission_gate::AdmissionGate) {
        self.authorization_gate = Some(gate);
        self.publish_authorization();
    }

    fn update_gate(auth: &ManagementAuth, gate: &crate::admission_gate::AdmissionGate) {
        gate.update_authorization(
            auth.nodes().into_iter().map(|(id, _)| *id.as_bytes()),
            auth.removed_nodes().into_iter().map(|id| *id.as_bytes()),
        );
    }

    pub(crate) fn publish_authorization(&self) {
        // Serialize explicit refresh with the commit task so an older snapshot
        // cannot overwrite the authorization published by a cancelled commit.
        let _publication = self
            .publication
            .lock()
            .expect("management publication lock");
        if let Some(gate) = &self.authorization_gate {
            Self::update_gate(&self.authorization(), gate);
        }
    }

    pub(crate) async fn insert_record(
        connection: &mut sqlx::SqliteConnection,
        header: &Header<ManagementExtension>,
        bytes: &[u8],
        body: Option<&[u8]>,
    ) -> Result<bool, StoreError> {
        management_orderer::insert(connection, header, bytes, body).await
    }

    async fn mark_record_applied(
        connection: &mut sqlx::SqliteConnection,
        id: &[u8],
        order: i64,
    ) -> Result<(), StoreError> {
        let updated = sqlx::query(
            "UPDATE management_records SET applied_order = ?
             WHERE id = ? AND applied_order IS NULL AND rejected_reason IS NULL",
        )
        .bind(order)
        .bind(id)
        .execute(&mut *connection)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Corrupt("record changed while applying"));
        }
        management_orderer::applied(connection, id).await
    }

    async fn save_view(
        &self,
        connection: &mut sqlx::SqliteConnection,
        count: i64,
        auth: &ManagementAuth,
    ) -> Result<(), StoreError> {
        self.save_member_view(connection, count, auth.member_view_bytes()?)
            .await
    }

    async fn save_member_view(
        &self,
        connection: &mut sqlx::SqliteConnection,
        count: i64,
        bytes: Vec<u8>,
    ) -> Result<(), StoreError> {
        let updated = sqlx::query(
            "UPDATE management_view SET applied_count = ?, state = ?
             WHERE singleton = 1 AND applied_count = ?",
        )
        .bind(count)
        .bind(bytes)
        .bind(self.applied_count())
        .execute(connection)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Corrupt("view changed while applying"));
        }
        Ok(())
    }

    /// Apply every ready record. A dependency or same-log predecessor can arrive later.
    /// Only committed views reach the live gate; replay remains side-effect free.
    pub async fn apply_ready(&mut self) -> Result<usize, StoreError> {
        self.apply_ready_inner(|_| false).await
    }

    async fn apply_ready_inner(
        &mut self,
        mut interrupted: impl FnMut(Checkpoint) -> bool,
    ) -> Result<usize, StoreError> {
        self.finish_pending_commit().await?;
        let mut applied = 0;
        loop {
            let Some(row) = management_orderer::next(&self.pool).await? else {
                break;
            };
            let id: Vec<u8> = row.try_get("id")?;
            let bytes: Vec<u8> = row.try_get("header")?;
            let body: Option<Vec<u8>> = row.try_get("body")?;
            let decision = self
                .authorization()
                .evaluate_ready(&bytes, body.as_deref())
                .map_err(AuthError::from)?;
            #[cfg(feature = "replica-test-hooks")]
            self.observe(RecordCheckpoint::OrdererRecordVerified);
            #[cfg(feature = "replica-test-hooks")]
            self.observe(RecordCheckpoint::AfterOrdererSelect);
            if interrupted(Checkpoint::AfterOrdererSelect) {
                return Err(StoreError::Interrupted);
            }
            let next = match decision {
                RecordDecision::Prepared(next) => next,
                // The index selects only missing=0. If the view disagrees,
                // leave the original intact rather than reselecting it forever.
                RecordDecision::Pending => return Err(StoreError::Auth(AuthError::MissingHistory)),
                RecordDecision::Rejected(error) => {
                    let mut tx = self.pool.begin().await?;
                    sqlx::query(
                        "UPDATE management_records SET rejected_reason = ?, header = X'', body = NULL
                     WHERE id = ? AND applied_order IS NULL AND rejected_reason IS NULL",
                    )
                    .bind(error.to_string())
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                    management_orderer::quarantine_dependents(&mut tx).await?;
                    tx.commit().await?;
                    continue;
                }
            };
            let next_count = self.applied_count() + 1;
            let mut tx = self.pool.begin().await?;
            Self::mark_record_applied(&mut tx, &id, next_count).await?;
            self.save_member_view(&mut tx, next_count, next.member_view_bytes(self.anchor)?)
                .await?;
            if interrupted(Checkpoint::BeforeGroupsCommit) {
                return Err(StoreError::Interrupted);
            }
            #[cfg(feature = "replica-test-hooks")]
            self.observe(RecordCheckpoint::BeforeGroupsCommit);
            self.commit_change(tx, AuthorizationChange::Append(next), next_count)
                .await?;
            if interrupted(Checkpoint::AfterGroupsCommit) {
                return Err(StoreError::Interrupted);
            }
            applied += 1;
        }
        Ok(applied)
    }

    pub fn nodes(&self) -> Vec<(VerifyingKey, Access)> {
        self.authorization().nodes()
    }

    pub fn is_daily_administrator(&self, target: VerifyingKey) -> bool {
        self.authorization().is_daily_administrator(target)
    }

    pub(crate) fn authorization(&self) -> AuthorizationRead<'_> {
        AuthorizationRead(self.view.read().expect("management view lock"))
    }

    pub(crate) fn authorization_arc(&self) -> Arc<ManagementAuth> {
        self.authorization().0.auth.clone()
    }

    pub(crate) fn authorization_snapshot(&self) -> (AuthorizationRead<'_>, i64) {
        let view = self.authorization();
        let count = view.0.applied_count;
        (view, count)
    }

    pub fn known_removed(&self, target: VerifyingKey) -> bool {
        self.authorization().known_removed(target)
    }

    pub fn membership_authorization_valid(
        &self,
        authorization: Hash,
        target: VerifyingKey,
    ) -> bool {
        self.authorization()
            .membership_authorization_valid(authorization, target)
    }

    pub(crate) fn administrator_authorization_origin(&self, target: VerifyingKey) -> Option<Hash> {
        self.authorization()
            .administrator_authorization_origin(target)
    }

    pub(crate) fn administrator_authorization_valid(
        &self,
        origin: Hash,
        target: VerifyingKey,
    ) -> bool {
        self.authorization()
            .administrator_authorization_valid(origin, target)
    }

    pub fn removed_nodes(&self) -> Vec<VerifyingKey> {
        self.authorization().removed_nodes()
    }

    pub fn applied_count(&self) -> i64 {
        self.authorization_snapshot().1
    }

    pub fn anchor(&self) -> NetworkAnchor {
        self.anchor
    }

    pub fn tips(&self) -> Vec<Hash> {
        self.authorization().tips()
    }

    /// Preflight local authoring without persisting a rejected action. Actual
    /// application still runs the identical verifier in its durable transaction.
    pub(crate) fn validate_local_record(
        &self,
        record: &ManagementRecord,
    ) -> Result<Hash, StoreError> {
        Ok(record.preflight(&self.authorization())?)
    }

    pub fn has_author_log_id(&self, author: VerifyingKey, log_id: [u8; 16]) -> bool {
        self.authorization().has_author_log_id(author, log_id)
    }

    /// Only committed, authorized records are supplied as control history.
    pub async fn get_record(&self, id: Hash) -> Result<Option<ManagementRecord>, StoreError> {
        #[cfg(test)]
        self.original_read_queries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let row = sqlx::query(
            "SELECT header, body FROM management_records
             WHERE id = ? AND applied_order IS NOT NULL",
        )
        .bind(id.as_bytes().as_slice())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| self.applied_record(id, row.try_get("header")?, row.try_get("body")?))
            .transpose()
    }

    /// Bind IDs rather than interpolating them. Check lengths in SQLite
    /// before returning any blobs, even for an adversarial manifest.
    pub(crate) async fn applied_page(
        &self,
        ids: &[Hash],
    ) -> Result<Vec<Option<ManagementRecord>>, StoreError> {
        let mut budget = crate::replica_snapshot::MAX_BYTES;
        let mut page = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(128) {
            let values = (0..chunk.len())
                .map(|i| format!("({i},?)"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "WITH wanted(pos,id) AS (VALUES {values}),
                 cost(total) AS (
                    SELECT coalesce(sum(length(header)+coalesce(length(body),0)),0)
                    FROM wanted JOIN management_records USING(id)
                    WHERE applied_order IS NOT NULL
                 )
                 SELECT r.header,r.body FROM wanted w
                 LEFT JOIN management_records r ON r.id=w.id AND r.applied_order IS NOT NULL
                 WHERE (SELECT total FROM cost) <= ? ORDER BY w.pos"
            );
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id.as_bytes().as_slice());
            }
            let rows = query.bind(budget as i64).fetch_all(&self.pool).await?;
            if rows.len() != chunk.len() {
                break;
            }
            for (&id, row) in chunk.iter().zip(rows) {
                let header: Option<Vec<u8>> = row.try_get("header")?;
                page.push(match header {
                    Some(header) => {
                        let body: Option<Vec<u8>> = row.try_get("body")?;
                        budget -= header.len() + body.as_ref().map_or(0, Vec::len);
                        Some(self.applied_record(id, header, body)?)
                    }
                    None => None,
                });
            }
        }
        Ok(page)
    }

    fn applied_record(
        &self,
        id: Hash,
        header: Vec<u8>,
        body: Option<Vec<u8>>,
    ) -> Result<ManagementRecord, StoreError> {
        let record = ManagementRecord::from_parts(header, body);
        // SQLite can expose a just-committed row before its task publishes the
        // runtime view. Keep the ordinary decoding path for that short window.
        match self.authorization().header_by_hash(id) {
            Some(verified) => record
                .with_verified_header(verified)
                .ok_or(StoreError::Corrupt(
                    "applied header differs from verified view",
                )),
            None => Ok(record),
        }
    }

    /// Complete locally applied history, in the order accepted by this store.
    pub async fn applied_records(&self) -> Result<Vec<ManagementRecord>, StoreError> {
        #[cfg(test)]
        self.original_read_queries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let rows = sqlx::query(
            "SELECT id, header, body FROM management_records
             WHERE applied_order IS NOT NULL ORDER BY applied_order",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let id: Vec<u8> = row.try_get("id")?;
                let id = Hash::from_bytes(
                    id.try_into()
                        .map_err(|_| StoreError::Corrupt("applied record id"))?,
                );
                self.applied_record(id, row.try_get("header")?, row.try_get("body")?)
            })
            .collect()
    }

    /// One SQLite snapshot for the receipt. Rejection tombstones retain an
    /// ID but no original; neither they nor any original bodies are read.
    pub(crate) async fn retained_ids(
        &self,
    ) -> Result<crate::replica_snapshot::RetainedIds, StoreError> {
        let rows: Vec<(Vec<u8>, bool)> = sqlx::query_as(
            "SELECT id, applied_order IS NOT NULL FROM management_records
             WHERE rejected_reason IS NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut ids = crate::replica_snapshot::RetainedIds::default();
        for (bytes, applied) in rows {
            let id = Hash::from_bytes(
                bytes
                    .try_into()
                    .map_err(|_| StoreError::Corrupt("retained record id"))?,
            );
            if applied {
                ids.applied.insert(id);
            } else {
                ids.pending.insert(id);
            }
        }
        Ok(ids)
    }

    pub(crate) async fn unapplied_records(
        &self,
    ) -> Result<crate::service_protocol::ManagementRecords, StoreError> {
        let rows=sqlx::query("SELECT header,body FROM management_records WHERE applied_order IS NULL AND rejected_reason IS NULL ORDER BY arrival").fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| Ok((row.try_get("header")?, row.try_get("body")?)))
            .collect()
    }

    pub(crate) async fn checkpoint_backup(&self) -> Result<(), StoreError> {
        let checkpoint = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&self.pool)
            .await?;
        let busy: i64 = checkpoint.try_get(0)?;
        if busy != 0 {
            return Err(StoreError::Corrupt("backup checkpoint is busy"));
        }
        Ok(())
    }

    pub async fn close(mut self) {
        let _ = self.finish_pending_commit().await;
        let _staging = self.staged_admission.lock().await;
        let _rotation_staging = self.staged_rotation.lock().await;
        // A cancelled waiter can leave a private stage or retirement running.
        let _ = self.rotation_files.run(|| ()).await;
        crate::sqlite_shutdown::close(&self.pool).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Checkpoint {
    AfterOrdererSelect,
    BeforeGroupsCommit,
    AfterGroupsCommit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::group::{GroupAction, GroupMember};
    use p2panda_auth::{Access, GroupsExtensionArgs};
    use p2panda_core::{Header, SigningKey};

    #[tokio::test]
    async fn applied_projection_reuses_only_verified_headers_and_preserves_original_bytes() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let (anchor, original) = genesis(&root, &admin);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("management.sqlite");
        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        let id = store.ingest(&original).await.unwrap();
        assert!(store.get_record(id).await.unwrap().is_none());
        let retained = store.retained_ids().await.unwrap();
        assert!(retained.applied.is_empty());
        assert_eq!(retained.pending, std::collections::BTreeSet::from([id]));
        assert!(store.applied_records().await.unwrap().is_empty());
        assert!(store.authorization().header_by_hash(id).is_none());
        assert_eq!(store.apply_ready().await.unwrap(), 1);
        let reads = store
            .original_read_queries
            .load(std::sync::atomic::Ordering::Relaxed);
        let retained = store.retained_ids().await.unwrap();
        assert_eq!(retained.applied, std::collections::BTreeSet::from([id]));
        assert!(retained.pending.is_empty());
        assert_eq!(
            store
                .original_read_queries
                .load(std::sync::atomic::Ordering::Relaxed),
            reads
        );

        let projected = store.get_record(id).await.unwrap().unwrap();
        assert_eq!(projected, original);
        let verified = projected.verified_header().unwrap();
        assert_eq!(verified.hash(), id);
        assert_eq!(verified.encode(), original.header());
        let all = store.applied_records().await.unwrap();
        assert_eq!(all, vec![original.clone()]);
        assert!(Arc::ptr_eq(verified, all[0].verified_header().unwrap()));
        let cloned = store.authorization().clone();
        assert!(Arc::ptr_eq(verified, &cloned.header_by_hash(id).unwrap()));
        let (_, unrelated) = genesis(&root, &SigningKey::generate());
        assert!(unrelated.with_verified_header(verified.clone()).is_none());
        // Even a cached local projection must cross the ordinary verifier on
        // ingest; its cache cannot authenticate changed network input.
        let mut tampered = projected.clone();
        tampered.header[10] ^= 1;
        assert!(store.ingest(&tampered).await.is_err());
        assert_eq!(store.applied_count(), 1);

        let outsider = SigningKey::generate();
        let unauthorized = Header::<ManagementExtension>::builder().build(
            &outsider,
            ManagementExtension {
                version: 1,
                log_id: rand::random(),
                group: GroupsExtensionArgs {
                    group_id: anchor.root,
                    action: GroupAction::Add {
                        member: GroupMember::Individual(outsider.verifying_key()),
                        access: Access::read(),
                    },
                    dependencies: vec![id],
                },
            },
        );
        let rejected = store
            .ingest(&ManagementRecord::new(unauthorized.encode(), None))
            .await
            .unwrap();
        assert_eq!(store.unapplied_records().await.unwrap().len(), 1);
        assert_eq!(store.apply_ready().await.unwrap(), 0);
        assert!(store.authorization().header_by_hash(rejected).is_none());
        assert!(store.get_record(rejected).await.unwrap().is_none());
        assert!(store.unapplied_records().await.unwrap().is_empty());
        let retained = store.retained_ids().await.unwrap();
        assert_eq!(retained.applied, std::collections::BTreeSet::from([id]));
        assert!(retained.pending.is_empty());
        store.close().await;

        let recovered = ManagementStore::open(&path, anchor).await.unwrap();
        let projected = recovered.get_record(id).await.unwrap().unwrap();
        assert_eq!(projected, original);
        assert_eq!(projected.verified_header().unwrap().hash(), id);
        assert!(recovered.authorization().header_by_hash(rejected).is_none());
        assert!(recovered.unapplied_records().await.unwrap().is_empty());
        recovered.close().await;
    }

    #[tokio::test]
    async fn rejected_chain_releases_only_its_waiters_before_member_delta_and_reopen() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let outsider = SigningKey::generate();
        let (anchor, original) = genesis(&root, &admin);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("management.sqlite");
        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        store.ingest(&original).await.unwrap();
        store.apply_ready().await.unwrap();
        let child = |signer: &SigningKey, parent| {
            let header = Header::<ManagementExtension>::builder().build(
                signer,
                ManagementExtension {
                    version: 1,
                    log_id: rand::random(),
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        action: GroupAction::Add {
                            member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                            access: Access::read(),
                        },
                        dependencies: vec![parent],
                    },
                },
            );
            ManagementRecord::new(header.encode(), None)
        };
        let rejected = child(&outsider, anchor.genesis);
        let blocked = child(&admin, Hash::digest(rejected.header()));
        let grandchild = child(&admin, Hash::digest(blocked.header()));
        let parent = child(&admin, anchor.genesis);
        let valid = child(&admin, Hash::digest(parent.header()));
        let valid_id = store.ingest(&valid).await.unwrap();
        store.ingest(&grandchild).await.unwrap();
        store.ingest(&blocked).await.unwrap();
        store.ingest(&rejected).await.unwrap();
        assert_eq!(store.apply_ready().await.unwrap(), 0);
        store.close().await;

        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        assert_eq!(
            store.retained_ids().await.unwrap().pending,
            std::collections::BTreeSet::from([valid_id])
        );
        let base = store.authorization_arc();
        let mut remote = (*base).clone();
        remote
            .accept_record(parent.header(), parent.body())
            .unwrap();
        let delta = vec![parent.into_parts()];
        store
            .apply_member_delta(&base, &delta, Arc::new(remote))
            .await
            .unwrap();
        assert_eq!(store.applied_count(), 3);
        assert!(store.retained_ids().await.unwrap().pending.is_empty());
        store.close().await;
        let reopened = ManagementStore::open(&path, anchor).await.unwrap();
        assert_eq!(reopened.get_record(valid_id).await.unwrap(), Some(valid));
        let budget: (i64, i64) = sqlx::query_as(
            "SELECT records, bytes FROM management_pending_budget WHERE singleton=1",
        )
        .fetch_one(&reopened.pool)
        .await
        .unwrap();
        assert_eq!(budget, (0, 0));
        reopened.close().await;
    }

    #[tokio::test]
    async fn admission_material_must_match_current_generation_and_secret() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let (anchor, _) = genesis(&root, &admin);
        let directory = tempfile::tempdir().unwrap();
        let mut store = ManagementStore::open(&directory.path().join("management.sqlite"), anchor)
            .await
            .unwrap();
        let scope = AdmissionScope::new(*anchor.root.as_bytes(), 3);
        let secret = AdmissionSecret::generate();
        let fingerprint = secret.fingerprint(&scope);
        assert!(
            !store
                .current_admission_matches(&scope, &fingerprint)
                .await
                .unwrap()
        );
        store.set_current_admission(&scope, &secret).await.unwrap();
        assert!(
            store
                .current_admission_matches(&scope, &fingerprint)
                .await
                .unwrap()
        );
        let stale_scope = AdmissionScope::new(*anchor.root.as_bytes(), 2);
        assert!(
            !store
                .current_admission_matches(&stale_scope, &secret.fingerprint(&stale_scope))
                .await
                .unwrap()
        );
        let other_secret = AdmissionSecret::generate();
        assert!(
            !store
                .current_admission_matches(&scope, &other_secret.fingerprint(&scope))
                .await
                .unwrap()
        );
        store.close().await;
    }

    /// Pause the real SQLx worker inside SQLite COMMIT. The async caller is
    /// cancelled while that worker owns the transaction, then the same node
    /// must observe its committed authority and continue writing.
    #[tokio::test]
    async fn cancelled_commit_publishes_authority_on_the_same_node() {
        use crate::native_network::NativeNetwork;
        use std::sync::Arc;
        use tokio::sync::Notify;

        for batch in [false, true] {
            for remove in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let mut node = NativeNetwork::create(directory.path().join("node"))
                    .await
                    .unwrap();
                let member = SigningKey::generate();
                let peer = iroh_base::SecretKey::from_bytes(member.as_bytes()).public();
                use crate::management_action::ManagementAction;
                let record = |node: &NativeNetwork, action| {
                    ManagementRecord::author(
                        &node.store.authorization(),
                        &node.node_key,
                        action,
                        None,
                    )
                    .unwrap()
                };
                let add = ManagementAction::AddMember(member.verifying_key());
                let action = if remove {
                    let first = record(&node, add);
                    node.ingest_management_record(first.header(), first.body())
                        .await
                        .unwrap();
                    ManagementAction::RemoveMember(member.verifying_key())
                } else {
                    add
                };
                let next = record(&node, action);
                let before = node.status().applied_count;
                let services = crate::native_services::NativeServices::load(&node)
                    .await
                    .unwrap();
                let preceding_access = services.access_shared(&node).unwrap();
                if !batch {
                    node.store.ingest(&next).await.unwrap();
                }

                let entered = Arc::new(Notify::new());
                let (release, wait) = std::sync::mpsc::channel();
                {
                    let mut connection = node.store.pool.acquire().await.unwrap();
                    let entered = entered.clone();
                    connection
                        .lock_handle()
                        .await
                        .unwrap()
                        .set_commit_hook(move || {
                            entered.notify_one();
                            let _ = wait.recv();
                            // SQLx uses true to allow COMMIT (the inverse of
                            // SQLite's raw callback return value).
                            true
                        });
                }
                let mut changes = node.store.changes.subscribe();
                let records = vec![(next.header().to_vec(), next.body().map(<[u8]>::to_vec))];
                let mut applying = Box::pin(async {
                    if batch {
                        node.store.apply_batch(&records).await
                    } else {
                        node.store.apply_ready().await.map(|_| ())
                    }
                });
                tokio::select! {
                    _ = entered.notified() => {},
                    result = &mut applying => panic!("COMMIT was not paused: {result:?}"),
                }
                drop(applying);
                assert_eq!(node.status().applied_count, before);
                assert_eq!(node.gate.member_contact_allowed(peer), remove);
                release.send(()).unwrap();
                {
                    let mut connection = node.store.pool.acquire().await.unwrap();
                    let durable_count: i64 = sqlx::query_scalar(
                        "SELECT applied_count FROM management_view WHERE singleton = 1",
                    )
                    .fetch_one(&mut *connection)
                    .await
                    .unwrap();
                    connection.lock_handle().await.unwrap().remove_commit_hook();
                    assert_eq!(
                        durable_count,
                        before + 1,
                        "SQLite COMMIT must have succeeded"
                    );
                }
                tokio::time::timeout(std::time::Duration::from_secs(2), changes.changed())
                    .await
                    .expect("cancelled COMMIT must publish its live view")
                    .unwrap();
                assert_eq!(node.status().applied_count, before + 1);
                assert_eq!(node.gate.member_contact_allowed(peer), !remove);
                assert_eq!(node.store.known_removed(member.verifying_key()), remove);
                let current_access = services.access_shared(&node).unwrap();
                assert!(!Arc::ptr_eq(&preceding_access, &current_access));
                assert_eq!(current_access.member(member.verifying_key()), !remove);
                assert_eq!(node.store.apply_ready().await.unwrap(), 0);
                let following = record(
                    &node,
                    if remove {
                        add
                    } else {
                        ManagementAction::RemoveMember(member.verifying_key())
                    },
                );
                node.ingest_management_record(following.header(), following.body())
                    .await
                    .unwrap();
                assert_eq!(node.status().applied_count, before + 2);
                assert_eq!(node.gate.member_contact_allowed(peer), remove);
                node.store.close().await;
            }
        }
    }

    pub(super) fn genesis(
        root: &SigningKey,
        admin: &SigningKey,
    ) -> (NetworkAnchor, ManagementRecord) {
        crate::management_auth::fixtures::create(root, admin.verifying_key(), [1; 16], None)
    }

    #[tokio::test]
    async fn failed_view_write_discards_prepared_authorization_before_retry() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let (anchor, original) = genesis(&root, &admin);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("management.sqlite");
        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        store.ingest(&original).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_view BEFORE UPDATE ON management_view BEGIN SELECT RAISE(ABORT, 'view write failed'); END")
            .execute(&store.pool).await.unwrap();
        assert!(store.apply_ready().await.is_err());
        assert_eq!(store.applied_count(), 0);
        assert!(store.nodes().is_empty());
        assert!(store.authorization().headers().is_empty());
        assert!(store.applied_records().await.unwrap().is_empty());
        sqlx::query("DROP TRIGGER reject_view")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(store.apply_ready().await.unwrap(), 1);
        assert_eq!(store.applied_count(), 1);
        assert!(store.is_daily_administrator(admin.verifying_key()));
        store.close().await;
        let reopened = ManagementStore::open(&path, anchor).await.unwrap();
        assert_eq!(reopened.applied_count(), 1);
        assert_eq!(reopened.applied_records().await.unwrap(), vec![original]);
        reopened.close().await;
    }

    #[tokio::test]
    async fn each_commit_boundary_recovers_from_disk_without_double_apply() {
        for checkpoint in [
            Checkpoint::AfterOrdererSelect,
            Checkpoint::BeforeGroupsCommit,
            Checkpoint::AfterGroupsCommit,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("management.sqlite");
            let root = SigningKey::generate();
            let admin = SigningKey::generate();
            let (anchor, record) = genesis(&root, &admin);

            let mut store = ManagementStore::open(&path, anchor).await.unwrap();
            let id = store.ingest(&record).await.unwrap();
            assert!(matches!(
                store.apply_ready_inner(|stage| stage == checkpoint).await,
                Err(StoreError::Interrupted)
            ));
            store.close().await;

            let mut recovered = ManagementStore::open(&path, anchor).await.unwrap();
            let already_applied = checkpoint == Checkpoint::AfterGroupsCommit;
            assert_eq!(recovered.applied_count(), i64::from(already_applied));
            assert_eq!(
                recovered.apply_ready().await.unwrap(),
                usize::from(!already_applied)
            );
            assert_eq!(recovered.apply_ready().await.unwrap(), 0);
            assert_eq!(recovered.applied_count(), 1);
            assert_eq!(recovered.get_record(id).await.unwrap(), Some(record));
            assert!(recovered.is_daily_administrator(admin.verifying_key()));
            recovered.close().await;
        }
    }

    #[tokio::test]
    async fn settle_admission_receipt_rolls_back_atomically_if_stage_delete_fails() {
        use crate::admission_history_wire::{HistoryBinding, HistoryCheckpoint};
        use crate::admission_progress::AdmissionReceipt;

        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let (anchor, original) = genesis(&root, &admin);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settle.sqlite");
        let store = ManagementStore::open(&path, anchor).await.unwrap();

        let request_id = [42u8; 16];
        let authorization = Hash::digest(original.header());
        let receipt = AdmissionReceipt {
            genesis: anchor.genesis,
            request_id,
            authorization,
        };
        let binding = HistoryBinding {
            anchor,
            provider: [7u8; 32],
            request: request_id,
            generation: 1,
        };
        let checkpoint = HistoryCheckpoint::new(
            binding,
            authorization,
            vec![(original.header().to_vec(), original.body().map(Vec::from))],
            true,
        );
        store.save_admission_history(&checkpoint).await.unwrap();
        let contact = iroh::EndpointAddr::new(
            iroh_base::EndpointId::from_bytes(admin.verifying_key().as_bytes()).unwrap(),
        );
        sqlx::query("INSERT INTO pending_admission_receipts (receipt, contact) VALUES (?, ?)")
            .bind(receipt.encode().as_slice())
            .bind(serde_json::to_string(&contact).unwrap())
            .execute(&store.pool)
            .await
            .unwrap();

        sqlx::query(
            "CREATE TRIGGER fail_stage_delete BEFORE DELETE ON admission_history_stage \
             BEGIN SELECT RAISE(ABORT, 'stage delete failed'); END",
        )
        .execute(&store.pool)
        .await
        .unwrap();

        assert!(store.settle_admission_receipt(receipt).await.is_err());
        assert_eq!(
            store.pending_admission_receipts().await.unwrap().len(),
            1,
            "pending receipt deletion must roll back when stage cleanup fails"
        );
        assert!(
            store
                .admission_history_checkpoint()
                .await
                .unwrap()
                .is_some(),
            "in-memory staged checkpoint must remain intact on failed settlement"
        );

        sqlx::query("DROP TRIGGER fail_stage_delete")
            .execute(&store.pool)
            .await
            .unwrap();
        store.settle_admission_receipt(receipt).await.unwrap();
        assert!(store.pending_admission_receipts().await.unwrap().is_empty());
        assert!(
            store
                .admission_history_checkpoint()
                .await
                .unwrap()
                .is_none()
        );
        let staged_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admission_history_stage")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let orig_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admission_history_originals")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(staged_rows, 0);
        assert_eq!(orig_rows, 0);
        store.close().await;
    }

    #[tokio::test]
    async fn bounded_history_pruning_keeps_active_entries_and_unblocks_export() {
        let dir = tempfile::tempdir().unwrap();
        let node = crate::native_network::NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let store = &node.store;
        let applicant = SigningKey::generate().verifying_key();
        let auth = Hash::digest(b"auth-grant");
        let origin = Hash::digest(b"precode-origin");
        let future_expires = unix_now_secs() + 3600;
        let past_expires = unix_now_secs().saturating_sub(3600);

        let mut tx = store.pool.begin().await.unwrap();
        // Seed > 4096 terminal completed deliveries, > 4096 rejected deliveries,
        // > 4096 material generations, and > 1100 expired terminal precodes.
        for i in 0u32..4200 {
            let mut req = [0u8; 16];
            req[..4].copy_from_slice(&i.to_le_bytes());
            req[15] = 1;
            sqlx::query(
                "INSERT INTO admission_deliveries (applicant, request_id, authorization, phase)
                 VALUES (?, ?, ?, 3)",
            )
            .bind(applicant.as_bytes().as_slice())
            .bind(req.as_slice())
            .bind(auth.as_bytes().as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();

            let mut rej_req = [0u8; 16];
            rej_req[..4].copy_from_slice(&i.to_le_bytes());
            rej_req[15] = 2;
            sqlx::query(
                "INSERT INTO admission_deliveries (applicant, request_id, authorization, phase)
                 VALUES (?, ?, NULL, 0)",
            )
            .bind(applicant.as_bytes().as_slice())
            .bind(rej_req.as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO admission_rejections (applicant, request_id) VALUES (?, ?)")
                .bind(applicant.as_bytes().as_slice())
                .bind(rej_req.as_slice())
                .execute(&mut *tx)
                .await
                .unwrap();

            sqlx::query("INSERT INTO admission_material_generations VALUES (?, ?)")
                .bind(req.as_slice())
                .bind(1i64)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        for i in 0u32..1100 {
            let mut token = [0u8; 32];
            token[..4].copy_from_slice(&i.to_le_bytes());
            token[31] = 1;
            sqlx::query(
                "INSERT INTO precodes (token, origin, expires, max_uses, used, stopped, revoked)
                 VALUES (?, ?, ?, 1, 0, 1, 0)",
            )
            .bind(token.as_slice())
            .bind(origin.as_bytes().as_slice())
            .bind(past_expires)
            .execute(&mut *tx)
            .await
            .unwrap();
        }

        // Seed active/protected entries that MUST survive pruning.
        let active_pending = [0xAAu8; 16];
        let active_inflight = [0xBBu8; 16];
        let active_rejoin_gen = [0xCCu8; 16];
        let active_precode_token = [0xDDu8; 32];
        sqlx::query(
            "INSERT INTO admission_deliveries (applicant, request_id, authorization, phase)
             VALUES (?, ?, NULL, 0)",
        )
        .bind(applicant.as_bytes().as_slice())
        .bind(active_pending.as_slice())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO admission_deliveries (applicant, request_id, authorization, phase)
             VALUES (?, ?, ?, 1)",
        )
        .bind(applicant.as_bytes().as_slice())
        .bind(active_inflight.as_slice())
        .bind(auth.as_bytes().as_slice())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO precodes (token, origin, expires, max_uses, used, stopped, revoked)
             VALUES (?, ?, ?, 2, 1, 0, 0)",
        )
        .bind(active_precode_token.as_slice())
        .bind(origin.as_bytes().as_slice())
        .bind(future_expires)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO precode_redemptions VALUES (?, ?, ?)")
            .bind(active_precode_token.as_slice())
            .bind(applicant.as_bytes().as_slice())
            .bind(active_inflight.as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO pending_rejoin_material VALUES (?)")
            .bind(active_rejoin_gen.as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO admission_material_generations VALUES (?, ?)")
            .bind(active_rejoin_gen.as_slice())
            .bind(9i64)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Portable export runs bounded cleanup and must succeed instead of failing
        // on the portable ledger bounds.
        let (admission, _rotation) = crate::native_control_backup::export(&node).await.unwrap();
        assert!(admission.approvals.len() <= MAX_TERMINAL_ADMISSION_HISTORY as usize);
        assert!(
            admission.material_generations.len()
                <= (MAX_RETAINED_MATERIAL_GENERATIONS as usize) + 1
        );
        assert!(admission.codes.len() <= MAX_RETAINED_TERMINAL_PRECODES as usize);
        assert!(
            admission
                .approvals
                .iter()
                .any(|entry| entry.request == active_pending && entry.authorization.is_none())
        );
        assert!(
            admission
                .approvals
                .iter()
                .any(|entry| entry.request == active_inflight && entry.delivery_phase == Some(1))
        );
        assert!(
            admission
                .codes
                .iter()
                .any(|entry| entry.token == active_precode_token && entry.used == 1)
        );
        assert!(
            admission
                .material_generations
                .iter()
                .any(|entry| entry.request == active_rejoin_gen && entry.generation == 9)
        );
        node.close().await;
    }
}

#[cfg(test)]
#[path = "management_store_pending_tests.rs"]
mod pending_tests;

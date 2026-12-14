//! A bounded, source-scoped management-history exchange over an admitted data
//! connection. The immutable serving snapshot contains only applied records;
//! all received LogSync events go through the durable management consumer.
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Connection, ControlExchange};
use p2panda_core::Hash;
use thiserror::Error;

use crate::admission_gate::{AdmissionGate, ProtocolScope};
use crate::control_protocol::AuthenticatedControl;
use crate::management_auth::{NetworkAnchor, VerifiedOriginal};
use crate::management_store::{ManagementRecord, ManagementStore, StoreError};
use crate::native_network::NativeNetwork;
pub use crate::replica_snapshot::ReplicaOutcome;
use crate::replica_snapshot::{
    ExchangeScope, ReplicaFault, ReplicaProgress, ReplicaStore, RetainedIds, receive_snapshot,
};

pub const REPLICA_ALPN: &[u8] = crate::connection_coordinator::REPLICA_ALPN;
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Error)]
pub enum ReplicaError {
    #[error("replica access or scope rejected")]
    Rejected,
    #[error("replica transport failed or timed out")]
    Transport,
    #[error("replica storage failed: {0}")]
    Store(#[from] StoreError),
}

impl From<crate::replica_snapshot::ExchangeError> for ReplicaError {
    fn from(error: crate::replica_snapshot::ExchangeError) -> Self {
        match error {
            crate::replica_snapshot::ExchangeError::Rejected => Self::Rejected,
            crate::replica_snapshot::ExchangeError::Transport => Self::Transport,
        }
    }
}

impl From<ReplicaFault<StoreError>> for ReplicaError {
    fn from(error: ReplicaFault<StoreError>) -> Self {
        match error {
            ReplicaFault::Exchange(error) => error.into(),
            ReplicaFault::Invalid(error) => Self::Store(StoreError::Auth(error)),
            ReplicaFault::Store(error) => Self::Store(error),
        }
    }
}

struct NativeReplicaStore<'a>(&'a mut ManagementStore);

impl ReplicaStore for NativeReplicaStore<'_> {
    type Error = StoreError;

    async fn applied_record(&self, id: Hash) -> Result<Option<ManagementRecord>, StoreError> {
        self.0.get_record(id).await
    }

    async fn applied_page(
        &self,
        ids: &[Hash],
    ) -> Result<Vec<Option<ManagementRecord>>, StoreError> {
        self.0.applied_page(ids).await
    }

    async fn commit(&mut self, original: VerifiedOriginal) -> Result<(), StoreError> {
        self.0.ingest_replica(original).await?;
        self.0.apply_ready().await?;
        Ok(())
    }

    async fn settle(&mut self) -> Result<RetainedIds, StoreError> {
        self.0.apply_ready().await?;
        self.0.retained_ids().await
    }
}

fn replica_allowed(
    gate: &AdmissionGate,
    connection: &(impl AuthenticatedControl + ?Sized),
) -> bool {
    (connection.alpn() == REPLICA_ALPN && gate.allows(connection, ProtocolScope::Member))
        || (connection.alpn() == crate::network_recovery::RECOVERY_REPLICA_ALPN
            && gate.allows(connection, ProtocolScope::Bootstrap)
            && !connection.paths().is_empty()
            && connection
                .paths()
                .iter()
                .all(|path| matches!(path.remote_addr(), iroh::TransportAddr::Ip(_))))
}

impl NativeNetwork {
    pub async fn management_history(&self) -> Result<Vec<ManagementRecord>, StoreError> {
        self.store.applied_records().await
    }
    pub async fn management_record(
        &self,
        id: Hash,
    ) -> Result<Option<ManagementRecord>, StoreError> {
        self.store.get_record(id).await
    }

    #[cfg(feature = "replica-test-hooks")]
    pub fn set_replica_checkpoint_observer(
        &mut self,
        observer: fn(crate::management_store::RecordCheckpoint),
    ) {
        self.store.set_checkpoint_observer(observer);
    }

    /// Serve the complete locally applied control history, including original
    /// author bodies and dependencies. Admission and data-path gates apply
    /// before emitting even the manifest; no private delivery tables are read.
    pub async fn serve_replica(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<(), ReplicaError> {
        let records = self.management_history().await?;
        self.serve_replica_records(connection, &records).await
    }

    /// Serve a newly connected replica within its caller's already running
    /// operation clock. The usual provider ceiling can only shorten it.
    pub async fn serve_replica_with_deadline(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: n0_future::time::Instant,
    ) -> Result<(), ReplicaError> {
        let records = self.management_history().await?;
        ReplicaProvider::new(self, records)
            .serve_until(connection, deadline)
            .await
    }

    /// Explicit fault-fixture build only: deliver incomplete, missing-dependency
    /// or unauthorized signed input through the same admitted wire protocol.
    #[cfg(feature = "replica-test-hooks")]
    pub async fn serve_replica_fixture(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        records: &[ManagementRecord],
    ) -> Result<(), ReplicaError> {
        self.serve_replica_records(connection, records).await
    }

    pub(crate) async fn serve_replica_records(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        records: &[ManagementRecord],
    ) -> Result<(), ReplicaError> {
        ReplicaProvider::new(self, records.to_vec())
            .serve(connection)
            .await
    }

    /// Consume real LogSync OperationReceived events through complete-record
    /// verification, durable ingest, causal ordering and product authorization.
    /// An incomplete body aborts this exchange without durable hash dedup;
    /// retransmission in a new exchange can complete it. No-body signed actions
    /// use this same consumer and are never silently acknowledged or skipped.
    pub async fn sync_replica(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<ReplicaOutcome, ReplicaError> {
        self.sync_replica_until(connection, None, false).await
    }

    /// Use only when the admitted peer has negotiated RPL2.
    pub async fn sync_replica_resuming(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<ReplicaOutcome, ReplicaError> {
        self.sync_replica_until(connection, deadline, true).await
    }

    /// A fresh exchange keeps the caller's already running clock, capped at 20 seconds from here.
    pub async fn sync_replica_with_deadline(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: n0_future::time::Instant,
    ) -> Result<ReplicaOutcome, ReplicaError> {
        self.sync_replica_until(connection, Some(deadline), false)
            .await
    }

    async fn sync_replica_until(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: Option<n0_future::time::Instant>,
        resume: bool,
    ) -> Result<ReplicaOutcome, ReplicaError> {
        let now = n0_future::time::Instant::now();
        let limit = now + TIMEOUT;
        let deadline = deadline.map_or(limit, |deadline| limit.min(deadline));
        let exchange = async {
            if !replica_allowed(&self.gate, connection) {
                return Err(ReplicaError::Rejected);
            }
            let exchange = connection
                .open_control_exchange()
                .await
                .map_err(|_| ReplicaError::Transport)?;
            let scope = ExchangeScope {
                source: connection.remote_id(),
                anchor: self.anchor,
                allowed: || replica_allowed(&self.gate, connection),
            };
            let mut progress = ReplicaProgress::default();
            let applied = resume
                .then(|| self.store.authorization_arc())
                .filter(|auth| !auth.headers().is_empty());
            let mut store = NativeReplicaStore(&mut self.store);
            if let Some(applied) = applied {
                crate::replica_snapshot::receive_snapshot_resuming(
                    &exchange,
                    &mut store,
                    scope,
                    &mut progress,
                    &applied,
                )
                .await
            } else {
                receive_snapshot(&exchange, &mut store, scope, &mut progress).await
            }
            .map_err(ReplicaError::from)
        };
        let result = if now >= deadline {
            Err(ReplicaError::Transport)
        } else {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => Err(ReplicaError::Transport),
                result = exchange => {
                    if n0_future::time::Instant::now() >= deadline {
                        Err(ReplicaError::Transport)
                    } else {
                        result
                    }
                }
            }
        };
        if result.is_err() {
            connection.close(0u32.into(), b"replica rejected");
        }
        result
    }
}

/// Immutable applied history for concurrently serving while the node's durable
/// consumer runs. The live gate is shared and rechecked at every release.
#[derive(Clone)]
pub(crate) struct ReplicaProvider {
    anchor: NetworkAnchor,
    gate: crate::admission_gate::AdmissionGate,
    records: Arc<Vec<ManagementRecord>>,
}
impl ReplicaProvider {
    pub(crate) fn new(node: &NativeNetwork, records: Vec<ManagementRecord>) -> Self {
        Self {
            anchor: node.anchor,
            gate: node.gate.clone(),
            records: Arc::new(records),
        }
    }
    pub(crate) fn is_current(&self, node: &NativeNetwork) -> bool {
        self.anchor == node.anchor && self.records.len() as i64 == node.store.applied_count()
    }

    /// Keep the frozen originals while only maintenance status changes. Each
    /// query returns one committed SQLite snapshot; cancelled COMMIT publication
    /// is reflected by the store's ordinary committed authorization count.
    pub(crate) async fn refresh(&mut self, node: &NativeNetwork) -> Result<bool, StoreError> {
        if self.is_current(node) {
            return Ok(false);
        }
        *self = Self::new(node, node.management_history().await?);
        Ok(true)
    }
    pub(crate) async fn serve(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<(), ReplicaError> {
        self.serve_records(connection, &self.records, None, None)
            .await
    }
    async fn serve_until(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: n0_future::time::Instant,
    ) -> Result<(), ReplicaError> {
        self.serve_records(connection, &self.records, None, Some(deadline))
            .await
    }
    pub(crate) async fn serve_stream(
        &self,
        connection: &Connection,
        streams: (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
    ) -> Result<(), ReplicaError> {
        self.serve_records(
            connection,
            &self.records,
            Some(ControlExchange::from_streams(streams.0, streams.1)),
            None,
        )
        .await
    }
    fn replica_provider_allowed(&self, connection: &(impl AuthenticatedControl + ?Sized)) -> bool {
        replica_allowed(&self.gate, connection)
            && (connection.alpn() != crate::network_recovery::RECOVERY_REPLICA_ALPN
                || self.gate.allows_member_path_upgrade(connection))
    }

    async fn serve_records(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        records: &[ManagementRecord],
        streams: Option<ControlExchange>,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<(), ReplicaError> {
        let remaining = deadline.map_or(TIMEOUT, |deadline| {
            TIMEOUT.min(deadline.saturating_duration_since(n0_future::time::Instant::now()))
        });
        let result = tokio::time::timeout(remaining, async {
            if !self.replica_provider_allowed(connection) {
                return Err(ReplicaError::Rejected);
            }
            let exchange = match streams {
                Some(exchange) => exchange,
                None => connection
                    .accept_control_exchange()
                    .await
                    .map_err(|_| ReplicaError::Transport)?,
            };
            crate::replica_snapshot::send_snapshot(&exchange, self.anchor, records, || {
                self.replica_provider_allowed(connection)
            })
            .await
            .map_err(ReplicaError::from)
        })
        .await
        .unwrap_or(Err(ReplicaError::Transport));
        if result.is_err() {
            connection.close(0u32.into(), b"replica rejected");
        }
        result
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::management_action::ManagementAction;
    use crate::management_auth::fixtures;
    use p2panda_core::SigningKey;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn fixed_originals_settle_through_sqlite_and_reopen_byte_for_byte() {
        let (anchor, records) = fixtures::fixed_history();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.sqlite");
        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        {
            let mut replica = NativeReplicaStore(&mut store);
            for index in [0, 4, 4, 3, 2, 1] {
                let original = VerifiedOriginal::verify(records[index].clone(), anchor).unwrap();
                replica.commit(original).await.unwrap();
            }
            let retained = replica.settle().await.unwrap();
            assert!(retained.pending.is_empty());
            assert_eq!(retained.applied.len(), records.len());
        }
        store.close().await;
        let mut reopened = ManagementStore::open(&path, anchor).await.unwrap();
        assert_eq!(reopened.anchor(), anchor);
        assert_eq!(reopened.tips(), vec![Hash::digest(records[4].header())]);
        let replica = NativeReplicaStore(&mut reopened);
        let ids = [
            Hash::digest(records[3].header()),
            Hash::digest(b"missing"),
            Hash::digest(records[0].header()),
        ];
        assert_eq!(
            replica.applied_page(&ids).await.unwrap(),
            vec![Some(records[3].clone()), None, Some(records[0].clone())]
        );
        for record in records {
            let id = Hash::digest(record.header());
            assert_eq!(replica.applied_record(id).await.unwrap(), Some(record));
        }
        reopened.close().await;
    }

    #[tokio::test]
    async fn frozen_originals_reload_only_after_an_applied_commit() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let records = node.management_history().await.unwrap();
        let mut provider = ReplicaProvider::new(&node, records);
        let original = provider.clone();
        let queries = node.store.original_read_queries.load(Ordering::Relaxed);
        for _ in 0..128 {
            assert!(!provider.refresh(&node).await.unwrap());
            assert!(Arc::ptr_eq(&original.records, &provider.records));
        }
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            queries
        );

        let body = vec![11; 1024 * 1024];
        let record = fixtures::author(
            &node.store.authorization(),
            &node.node_key,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
            None,
            [2; 16],
            Some(&body),
        );
        node.store.ingest(&record).await.unwrap();
        assert!(
            !provider.refresh(&node).await.unwrap(),
            "saved input is not applied history"
        );
        node.store.apply_ready().await.unwrap();
        assert!(provider.refresh(&node).await.unwrap());
        assert!(!Arc::ptr_eq(&original.records, &provider.records));
        assert_eq!(provider.records.last(), Some(&record));
        assert_eq!(original.records.len() + 1, provider.records.len());
        let retained = node.store.retained_ids().await.unwrap();
        assert!(retained.applied.contains(&Hash::digest(record.header())));
        assert_eq!(
            node.store.original_read_queries.load(Ordering::Relaxed),
            queries + 1
        );
        assert!(!provider.refresh(&node).await.unwrap());
        eprintln!(
            "REPLICA_PROJECTION unchanged_refreshes=128 original_queries=0 committed_refreshes=1 original_queries_after_commit=1 receipt_body_queries=0"
        );
        node.close().await;
    }
}

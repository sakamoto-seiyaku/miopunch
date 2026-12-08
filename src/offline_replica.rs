//! A bounded, source-scoped management-history exchange over an admitted data
//! connection. The immutable serving snapshot contains only applied records;
//! all received LogSync events go through the durable management consumer.
use std::sync::Arc;
use std::time::Duration;

use crate::control_protocol::AuthenticatedControl;
use futures_util::{SinkExt, StreamExt};
use iroh::endpoint::{Connection, ControlExchange, ControlMessageFormat};
use iroh_base::EndpointId;
use p2panda_core::Hash;
use p2panda_sync::protocols::LogSyncMessage;
use thiserror::Error;

use crate::admission_gate::ProtocolScope;
use crate::management_auth::NetworkAnchor;
use crate::management_store::{ManagementRecord, StoreError};
use crate::native_network::NativeNetwork;

pub const REPLICA_ALPN: &[u8] = crate::connection_coordinator::REPLICA_ALPN;
const TIMEOUT: Duration = Duration::from_secs(20);
use crate::replica_snapshot::{
    MAX_BYTES, MAX_RECORDS, Manifest, Receipt, ReceivedHistory, ReplicaProgress, Snapshot,
    codec_sink, codec_stream,
};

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

/// Transport Done is separate from complete durable records and an applied
/// authorization view. Every ID belongs to this source's frozen exchange,
/// without claiming knowledge of other sources or globally latest state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicaOutcome {
    pub source: EndpointId,
    pub scope: Vec<Hash>,
    pub transport_done: bool,
    pub saved: Vec<Hash>,
    pub applied: Vec<Hash>,
    /// Records received on this exchange, excluding already applied originals.
    pub received: usize,
    pub reused: usize,
    pub completed_pages: usize,
}

impl ReplicaOutcome {
    pub fn complete(&self) -> bool {
        self.transport_done && self.scope == self.saved && self.scope == self.applied
    }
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

    fn replica_allowed(&self, connection: &(impl AuthenticatedControl + ?Sized)) -> bool {
        (connection.alpn() == REPLICA_ALPN && self.gate.allows(connection, ProtocolScope::Member))
            || (connection.alpn() == crate::network_recovery::RECOVERY_REPLICA_ALPN
                && self.gate.allows(connection, ProtocolScope::Bootstrap)
                && !connection.paths().is_empty()
                && connection
                    .paths()
                    .iter()
                    .all(|path| matches!(path.remote_addr(), iroh::TransportAddr::Ip(_))))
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
        self.sync_replica_until(connection, None).await
    }

    /// A fresh foreground exchange keeps the caller's already running clock.
    pub async fn sync_replica_with_deadline(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: n0_future::time::Instant,
    ) -> Result<ReplicaOutcome, ReplicaError> {
        self.sync_replica_until(connection, Some(deadline)).await
    }

    async fn sync_replica_until(
        &mut self,
        connection: &(impl AuthenticatedControl + ?Sized),
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<ReplicaOutcome, ReplicaError> {
        let remaining = deadline.map_or(TIMEOUT, |deadline| {
            TIMEOUT.min(deadline.saturating_duration_since(n0_future::time::Instant::now()))
        });
        let result = tokio::time::timeout(remaining, async {
            if !self.replica_allowed(connection) {
                return Err(ReplicaError::Rejected);
            }
            let exchange = connection
                .open_control_exchange()
                .await
                .map_err(|_| ReplicaError::Transport)?;
            // Preserve the existing lazy-open request and bounded manifest wire.
            exchange
                .send_message(ControlMessageFormat::Fixed { length: 4 }, b"REPL")
                .await
                .map_err(|_| ReplicaError::Transport)?;
            let mut received = ReceivedHistory::default();
            let mut progress = ReplicaProgress::default();
            loop {
                if !self.replica_allowed(connection) {
                    return Err(ReplicaError::Rejected);
                }
                let bytes = exchange
                    .recv_message(ControlMessageFormat::LengthPrefixed32 { maximum: MAX_BYTES })
                    .await
                    .map_err(message_error)?;
                if bytes.is_empty() {
                    return Err(ReplicaError::Rejected);
                }
                let mut manifest: Manifest = p2panda_core::cbor::decode_cbor_strict(bytes.as_slice())
                    .map_err(|_| ReplicaError::Rejected)?;
                let more = manifest.more;
                if manifest.ids.len() > MAX_RECORDS {
                    return Err(ReplicaError::Rejected);
                }
                let mut known_records = Vec::new();
                let mut known_bytes = 0;
                let mut saved = std::collections::BTreeSet::new();
                for id in &manifest.ids {
                    if let Some(record) = self.store.get_record(*id).await? {
                        known_bytes += record.header().len() + record.body().map_or(0, <[u8]>::len);
                        if known_bytes > MAX_BYTES {
                            return Err(ReplicaError::Rejected);
                        }
                        saved.insert(*id);
                        known_records.push(record);
                    }
                }
                progress.reused += saved.len();
                let (known, _) = Snapshot::from_records(self.anchor, &known_records)
                    .map_err(|_| ReplicaError::Rejected)?;
                let mut sink = codec_sink::<LogSyncMessage<[u8; 16]>>(&exchange, MAX_BYTES);
                let mut stream = codec_stream::<LogSyncMessage<[u8; 16]>>(&exchange, MAX_BYTES);
                {
                    let mut records = manifest
                        .receive(self.anchor, known, &mut sink, &mut stream)?;
                    while let Some(record) = records.next().await? {
                        if !self.replica_allowed(connection) {
                            return Err(ReplicaError::Rejected);
                        }
                        let id = self.store.ingest(&record).await?;
                        self.store.apply_ready().await?;
                        self.refresh_authorization();
                        saved.insert(id);
                        progress.received += 1;
                    }
                }
                let page = manifest.received(saved);
                let page_saved = page.saved == page.scope;
                progress.completed_pages += usize::from(page_saved);
                received.append(page);
                drop(sink);
                drop(stream);
                if !more {
                    break;
                }
                if !self.replica_allowed(connection) {
                    return Err(ReplicaError::Rejected);
                }
                // Only the final receipt describes the applied complete scope.
                codec_sink::<Receipt>(&exchange, 64)
                    .send(Receipt {
                        records_saved: page_saved,
                        view_applied: false,
                    })
                    .await
                    .map_err(|_| ReplicaError::Transport)?;
                if !page_saved {
                    return Err(ReplicaError::Rejected);
                }
            }
            self.store.apply_ready().await?;
            self.refresh_authorization();
            let mut applied = Vec::new();
            let applied_ids = self.store.applied_ids().await?;
            applied.extend(
                received
                    .scope
                    .iter()
                    .filter(|id| applied_ids.contains(id))
                    .copied(),
            );
            let receipt = received.receipt(&applied);
            let outcome = ReplicaOutcome {
                source: connection.remote_id(),
                saved: received.saved,
                scope: received.scope,
                transport_done: true,
                applied,
                received: progress.received,
                reused: progress.reused,
                completed_pages: progress.completed_pages,
            };
            if !self.replica_allowed(connection) {
                return Err(ReplicaError::Rejected);
            }
            let mut receipt_sink = codec_sink::<Receipt>(&exchange, 64);
            receipt_sink
                .send(receipt)
                .await
                .map_err(|_| ReplicaError::Transport)?;
            let mut acknowledgement = codec_stream::<Receipt>(&exchange, 64);
            let ack = acknowledgement
                .next()
                .await
                .ok_or(ReplicaError::Transport)?
                .map_err(|_| ReplicaError::Transport)?;
            if !ack.records_saved {
                return Err(ReplicaError::Rejected);
            }
            exchange
                .finish_send()
                .await
                .map_err(|_| ReplicaError::Transport)?;
            Ok(outcome)
        })
        .await
        .unwrap_or(Err(ReplicaError::Transport));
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
    fn replica_allowed(&self, connection: &(impl AuthenticatedControl + ?Sized)) -> bool {
        (connection.alpn() == REPLICA_ALPN && self.gate.allows(connection, ProtocolScope::Member))
            || (connection.alpn() == crate::network_recovery::RECOVERY_REPLICA_ALPN
                && self.gate.allows(connection, ProtocolScope::Bootstrap)
                && !connection.paths().is_empty()
                && connection
                    .paths()
                    .iter()
                    .all(|path| matches!(path.remote_addr(), iroh::TransportAddr::Ip(_))))
    }

    fn replica_provider_allowed(&self, connection: &(impl AuthenticatedControl + ?Sized)) -> bool {
        self.replica_allowed(connection)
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
            }).await.map_err(ReplicaError::from)
        })
        .await
        .unwrap_or(Err(ReplicaError::Transport));
        if result.is_err() {
            connection.close(0u32.into(), b"replica rejected");
        }
        result
    }
}

fn message_error(error: std::io::Error) -> ReplicaError {
    if error.kind() == std::io::ErrorKind::InvalidData {
        ReplicaError::Rejected
    } else {
        ReplicaError::Transport
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey};
    use std::sync::atomic::Ordering;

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
        let header = Header::<ManagementExtension>::builder().body(&body).build(
            &node.node_key,
            ManagementExtension {
                version: 1,
                log_id: rand::random(),
                group: GroupsExtensionArgs {
                    group_id: node.anchor.root,
                    dependencies: node.store.tips(),
                    action: GroupAction::Add {
                        member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                        access: Access::read(),
                    },
                },
            },
        );
        let record = ManagementRecord::new(header.encode(), Some(&body));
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
        let applied = node.store.applied_ids().await.unwrap();
        assert!(applied.contains(&header.hash()));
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

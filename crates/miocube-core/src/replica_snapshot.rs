//! Shared bounded LogSync snapshot and manifest used on native and browser.
use crate::codec::{Codec, CodecError};
use crate::management_auth::{
    AuthError, ManagementAuth, ManagementExtension, NetworkAnchor, history_seed, history_step,
};
use crate::management_record::{
    HistoryRecord, MAX_PAGE_BYTES, MAX_PAGE_RECORDS, ManagementRecord, history_page,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use iroh::endpoint::{ControlExchange, ControlMessageFormat};
use iroh_base::EndpointId;
use p2panda_core::{AnyOperation, Hash, Operation, SeqNum, VerifyingKey};
use p2panda_store::logs::{LogEntry, LogStore, LogStream};
use p2panda_sync::protocols::LogSyncMessage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio_util::{
    bytes::BytesMut,
    codec::{Decoder, Encoder},
};
#[derive(Debug, thiserror::Error)]
#[error("replica snapshot rejected")]
struct SnapshotError;
type ManagementOperation = Operation<ManagementExtension>;
type Logs = p2panda_core::logs::Logs<VerifyingKey, [u8; 16]>;
type Entry = (ManagementOperation, Vec<u8>);
type Entries = BTreeMap<(VerifyingKey, [u8; 16]), Vec<Entry>>;
const MAX_RECORDS: usize = MAX_PAGE_RECORDS;
pub const MAX_BYTES: usize = MAX_PAGE_BYTES;
#[derive(Serialize, Deserialize)]
struct Manifest {
    anchor: NetworkAnchor,
    logs: Logs,
    ids: Vec<Hash>,
    /// Absent for the original one-page wire. A continuation is another
    /// manifest and LogSync, never a successful final receipt acknowledgement.
    #[serde(default, skip_serializing_if = "is_false")]
    more: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    records_saved: bool,
    view_applied: bool,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaProgress {
    pub completed_pages: usize,
    pub received: usize,
    pub reused: usize,
}

/// The source and live authorization belong to this exchange, not to the
/// durable store. Recheck the gate as each commit can change membership.
pub struct ExchangeScope<F> {
    pub source: EndpointId,
    pub anchor: NetworkAnchor,
    pub allowed: F,
}

/// One committed view of the originals still present after causal settlement.
/// Pending records count as saved, but never advertise a LogSync height.
#[derive(Default)]
pub struct RetainedIds {
    pub applied: BTreeSet<Hash>,
    pub pending: BTreeSet<Hash>,
}

pub use crate::management_auth::VerifiedOriginal;

/// Futures are local on the browser. Native implementations can still be Send.
pub trait ReplicaStore {
    type Error;

    fn applied_record(
        &self,
        id: Hash,
    ) -> impl Future<Output = Result<Option<ManagementRecord>, Self::Error>>;

    /// One slot per requested ID, in manifest order. Pending is not applied.
    /// Bound materialization to MAX_BYTES. A short page signals rejection.
    fn applied_page(
        &self,
        ids: &[Hash],
    ) -> impl Future<Output = Result<Vec<Option<ManagementRecord>>, Self::Error>> {
        async move {
            let mut records = Vec::with_capacity(ids.len());
            let mut budget = PageBudget::default();
            for &id in ids {
                let record = self.applied_record(id).await?;
                if record
                    .as_ref()
                    .is_some_and(|r| !budget.charge(r.byte_len()))
                {
                    break;
                }
                records.push(record);
            }
            Ok(records)
        }
    }

    /// Commit one complete original, drain ready records and publish the view
    /// before returning.
    fn commit(
        &mut self,
        original: VerifiedOriginal,
    ) -> impl Future<Output = Result<(), Self::Error>>;

    fn settle(&mut self) -> impl Future<Output = Result<RetainedIds, Self::Error>>;
}

#[derive(Debug)]
pub enum ReplicaFault<E> {
    Exchange(ExchangeError),
    Invalid(AuthError),
    Store(E),
}

impl<E> From<ExchangeError> for ReplicaFault<E> {
    fn from(error: ExchangeError) -> Self {
        Self::Exchange(error)
    }
}

/// Transport Done, retained originals and applied authority are distinct
/// facts, all scoped to this source's manifests in first appearance order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicaOutcome {
    pub source: EndpointId,
    pub scope: Vec<Hash>,
    pub transport_done: bool,
    pub saved: Vec<Hash>,
    pub applied: Vec<Hash>,
    pub received: usize,
    pub reused: usize,
    pub completed_pages: usize,
}

impl ReplicaOutcome {
    fn receipt(&self) -> Receipt {
        Receipt {
            records_saved: self.saved == self.scope,
            view_applied: self.applied == self.scope,
        }
    }

    pub fn complete(&self) -> bool {
        let receipt = self.receipt();
        self.transport_done && receipt.records_saved && receipt.view_applied
    }
}

impl RetainedIds {
    fn outcome(
        &self,
        source: EndpointId,
        scope: Vec<Hash>,
        progress: &ReplicaProgress,
    ) -> ReplicaOutcome {
        let mut saved = Vec::new();
        let mut applied = Vec::new();
        for &id in &scope {
            if self.applied.contains(&id) {
                applied.push(id);
                saved.push(id);
            } else if self.pending.contains(&id) {
                saved.push(id);
            }
        }
        ReplicaOutcome {
            source,
            scope,
            transport_done: true,
            saved,
            applied,
            received: progress.received,
            reused: progress.reused,
            completed_pages: progress.completed_pages,
        }
    }
}

#[derive(Debug)]
pub enum ExchangeError {
    Rejected,
    Transport,
}

struct IncomingRecords<F> {
    protocol: Option<std::pin::Pin<Box<F>>>,
    completion: Option<Result<(), ExchangeError>>,
    events: tokio::sync::mpsc::Receiver<p2panda_sync::protocols::LogSyncEvent<ManagementExtension>>,
    expected: BTreeSet<Hash>,
}

impl Manifest {
    fn validate(&self, anchor: NetworkAnchor) -> Result<(), ExchangeError> {
        if self.anchor != anchor
            || self.ids.is_empty()
            || self.ids.len() > MAX_RECORDS
            || self.logs.len() > MAX_RECORDS
            || self.logs.values().map(Vec::len).sum::<usize>() > MAX_RECORDS
            || self.ids.iter().collect::<BTreeSet<_>>().len() != self.ids.len()
        {
            return Err(ExchangeError::Rejected);
        }
        Ok(())
    }

    fn receive<'a, S, R, SE, RE>(
        &self,
        known: Snapshot,
        mut budget: PageBudget,
        sink: &'a mut S,
        stream: &'a mut R,
    ) -> IncomingRecords<impl Future<Output = Result<(), ExchangeError>> + 'a>
    where
        S: Sink<LogSyncMessage<[u8; 16]>, Error = SE> + Unpin,
        R: Stream<Item = Result<LogSyncMessage<[u8; 16]>, RE>> + Unpin,
        SE: std::fmt::Debug + 'a,
        RE: std::fmt::Debug + 'a,
    {
        use p2panda_sync::{protocols::LogSync, traits::Protocol};
        let (sender, events) = tokio::sync::mpsc::channel(1);
        let sync =
            LogSync::<[u8; 16], ManagementExtension, _, _>::new(known, self.logs.clone(), sender);
        let protocol = async move {
            // Charge wire operations before LogSync deduplicates them. Reused
            // originals and incoming bytes must fit the same page.
            let mut exceeded = false;
            let mut input = stream.map(|message| {
                let message = message.map_err(|_| ExchangeError::Transport)?;
                if let LogSyncMessage::Operation(record) = &message
                    && !budget.charge(record.byte_len())
                {
                    exceeded = true;
                    return Err(ExchangeError::Rejected);
                }
                Ok(message)
            });
            let result = sync.run(sink, &mut input).await;
            if exceeded {
                return Err(ExchangeError::Rejected);
            }
            result.map(|_| ()).map_err(|_| ExchangeError::Transport)
        };
        IncomingRecords {
            protocol: Some(Box::pin(protocol)),
            completion: None,
            events,
            expected: self.ids.iter().copied().collect(),
        }
    }
}

#[derive(Default)]
struct PageBudget {
    records: usize,
    bytes: usize,
}

impl PageBudget {
    fn charge(&mut self, bytes: usize) -> bool {
        self.records += 1;
        self.bytes += bytes;
        self.records <= MAX_RECORDS && self.bytes <= MAX_BYTES
    }
}

impl<F: Future<Output = Result<(), ExchangeError>>> IncomingRecords<F> {
    async fn next(&mut self) -> Result<Option<ManagementRecord>, ExchangeError> {
        use p2panda_sync::protocols::LogSyncEvent;
        loop {
            let event = if let Some(protocol) = &mut self.protocol {
                tokio::select! {
                    biased;
                    event = self.events.recv() => event,
                    result = protocol => {
                        // The final poll can queue operations and then fail.
                        // Deliver those records before reporting its result.
                        self.completion = Some(result);
                        self.protocol = None;
                        continue;
                    }
                }
            } else {
                self.events.recv().await
            };
            match event {
                Some(LogSyncEvent::OperationReceived { operation, .. }) => {
                    if !self.expected.contains(&operation.hash) {
                        return Err(ExchangeError::Rejected);
                    }
                    let record = ManagementRecord::from_verified_operation(
                        operation.header,
                        operation.body.map(|body| body.to_bytes()),
                    );
                    return Ok(Some(record));
                }
                Some(_) => {}
                None => {
                    if let Some(protocol) = self.protocol.take() {
                        self.completion = Some(protocol.await);
                    }
                    if let Some(result) = self.completion.take() {
                        result?;
                    }
                    return Ok(None);
                }
            }
        }
    }
}

/// Read-only LogStore projection of one durable, authorized snapshot. Pending
/// records never advertise heights; pruning has no implementation here.
#[derive(Clone, Default)]
struct Snapshot(Arc<Entries>);

struct SnapshotPages<'a> {
    anchor: NetworkAnchor,
    remaining: &'a [ManagementRecord],
}

impl Iterator for SnapshotPages<'_> {
    type Item = Result<(Snapshot, Manifest), SnapshotError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        const TARGET_RECORDS: usize = 128;
        const TARGET_BYTES: usize = 4 * 1024 * 1024;
        let candidates = &self.remaining[..self.remaining.len().min(TARGET_RECORDS)];
        let page = match history_page(candidates) {
            Ok(page) => page,
            Err(_) => {
                self.remaining = &[];
                return Some(Err(SnapshotError));
            }
        };
        // An individual signed record can exceed the target up to the hard
        // wire ceiling. It must travel whole.
        let mut bytes = 0;
        let mut count = 0;
        for record in page {
            let size = record.byte_len();
            if count != 0 && bytes + size > TARGET_BYTES {
                break;
            }
            bytes += size;
            count += 1;
        }
        let page = &page[..count];
        let result = Snapshot::from_records(self.anchor, page).map(|(snapshot, mut manifest)| {
            manifest.more = page.len() < self.remaining.len();
            (snapshot, manifest)
        });
        self.remaining = &self.remaining[page.len()..];
        Some(result)
    }
}

/// Run the sending half of one page. Only the generic LogSync implementation
/// needs an events channel; the provider accepts no incoming operations.
async fn provide_page<S, R, SE, RE>(
    snapshot: Snapshot,
    logs: Logs,
    sink: &mut S,
    stream: &mut R,
) -> Result<(), ExchangeError>
where
    S: Sink<LogSyncMessage<[u8; 16]>, Error = SE> + Unpin,
    R: Stream<Item = Result<LogSyncMessage<[u8; 16]>, RE>> + Unpin,
    SE: std::fmt::Debug,
    RE: std::fmt::Debug,
{
    use p2panda_sync::{
        protocols::{LogSync, LogSyncEvent},
        traits::Protocol,
    };

    let (events, mut metrics) = tokio::sync::mpsc::channel::<LogSyncEvent<ManagementExtension>>(1);
    let sync = LogSync::<[u8; 16], ManagementExtension, _, _>::new(snapshot, logs, events);
    let mut wrong_direction = false;
    let result = {
        let mut input = stream.map(|message| match message {
            Ok(LogSyncMessage::Operation(_)) => {
                wrong_direction = true;
                Err(ExchangeError::Rejected)
            }
            other => other.map_err(|_| ExchangeError::Transport),
        });
        let protocol = sync.run(sink, &mut input);
        tokio::pin!(protocol);
        loop {
            tokio::select! {
                result = &mut protocol => break result,
                event = metrics.recv() => {
                    if event.is_none() {
                        break protocol.await;
                    }
                }
            }
        }
    };
    if wrong_direction {
        return Err(ExchangeError::Rejected);
    }
    result.map(|_| ()).map_err(|_| ExchangeError::Transport)
}

impl<F: Fn() -> bool> ExchangeScope<F> {
    fn check(&self) -> Result<(), ExchangeError> {
        if !(self.allowed)() {
            return Err(ExchangeError::Rejected);
        }
        Ok(())
    }
}

async fn receive_page<S: ReplicaStore>(
    exchange: &ControlExchange,
    store: &mut S,
    scope: &ExchangeScope<impl Fn() -> bool>,
    manifest: &Manifest,
    progress: &mut ReplicaProgress,
) -> Result<bool, ReplicaFault<S::Error>> {
    manifest.validate(scope.anchor)?;
    let mut budget = PageBudget::default();
    let mut known = Vec::new();
    let mut covered = BTreeSet::new();
    let applied = store
        .applied_page(&manifest.ids)
        .await
        .map_err(ReplicaFault::Store)?;
    if applied.len() != manifest.ids.len() {
        return Err(ExchangeError::Rejected.into());
    }
    for (&id, record) in manifest.ids.iter().zip(applied) {
        if let Some(record) = record {
            if !budget.charge(record.byte_len()) || Hash::digest(record.header()) != id {
                return Err(ExchangeError::Rejected.into());
            }
            known.push(record);
            covered.insert(id);
        }
    }
    progress.reused += known.len();
    let (snapshot, _) =
        Snapshot::from_records(scope.anchor, &known).map_err(|_| ExchangeError::Rejected)?;
    drop(known);
    scope.check()?;
    let mut sink = codec_sink(exchange, MAX_BYTES);
    let mut stream = codec_stream(exchange, MAX_BYTES);
    let mut incoming = manifest.receive(snapshot, budget, &mut sink, &mut stream);
    while let Some(record) = incoming.next().await? {
        scope.check()?;
        let original =
            VerifiedOriginal::verify(record, scope.anchor).map_err(ReplicaFault::Invalid)?;
        let id = original.id();
        store.commit(original).await.map_err(ReplicaFault::Store)?;
        covered.insert(id);
        progress.received += 1;
    }
    Ok(covered.len() == manifest.ids.len())
}

async fn send_receipt(exchange: &ControlExchange, receipt: Receipt) -> Result<(), ExchangeError> {
    codec_sink(exchange, 64)
        .send(receipt)
        .await
        .map_err(|_| ExchangeError::Transport)?;
    if !receipt.records_saved {
        // A negative receipt earns no ACK. Flush it before the host closes.
        let _ = exchange.finish_send_confirmed().await;
        return Err(ExchangeError::Rejected);
    }
    Ok(())
}

async fn read_receipt(exchange: &ControlExchange) -> Result<Receipt, ExchangeError> {
    codec_stream(exchange, 64)
        .next()
        .await
        .ok_or(ExchangeError::Transport)?
        .map_err(|_| ExchangeError::Transport)
}

/// Drive a complete pull under the host's single deadline. Progress remains
/// observable if the future is cancelled or the next page never arrives.
pub async fn receive_snapshot<S: ReplicaStore>(
    exchange: &ControlExchange,
    store: &mut S,
    scope: ExchangeScope<impl Fn() -> bool>,
    progress: &mut ReplicaProgress,
) -> Result<ReplicaOutcome, ReplicaFault<S::Error>> {
    receive_from(exchange, store, scope, progress, None).await
}

/// Use only after negotiation on an admitted connection. The prefix must be
/// the durable applied view, never retained pending originals. A provider
/// with a different order starts at zero in the same exchange.
pub async fn receive_snapshot_resuming<S: ReplicaStore>(
    exchange: &ControlExchange,
    store: &mut S,
    scope: ExchangeScope<impl Fn() -> bool>,
    progress: &mut ReplicaProgress,
    applied: &ManagementAuth,
) -> Result<ReplicaOutcome, ReplicaFault<S::Error>> {
    receive_from(exchange, store, scope, progress, Some(applied)).await
}

async fn receive_from<S: ReplicaStore>(
    exchange: &ControlExchange,
    store: &mut S,
    scope: ExchangeScope<impl Fn() -> bool>,
    progress: &mut ReplicaProgress,
    applied: Option<&ManagementAuth>,
) -> Result<ReplicaOutcome, ReplicaFault<S::Error>> {
    *progress = ReplicaProgress::default();
    scope.check()?;
    let mut ids = Vec::new();
    let mut complete = false;
    if let Some(auth) = applied {
        if auth.anchor() != scope.anchor || auth.headers().is_empty() {
            return Err(ExchangeError::Rejected.into());
        }
        let mut token = [0u8; 40];
        token[..8].copy_from_slice(&(auth.headers().len() as u64).to_be_bytes());
        token[8..].copy_from_slice(auth.revision().as_bytes());
        exchange
            .send_message(ControlMessageFormat::Fixed { length: 4 }, b"RPL2")
            .await
            .map_err(|_| ExchangeError::Transport)?;
        scope.check()?;
        exchange
            .send_message(ControlMessageFormat::Fixed { length: 40 }, &token)
            .await
            .map_err(|_| ExchangeError::Transport)?;
        let reply = exchange
            .recv_message(ControlMessageFormat::Fixed { length: 1 })
            .await
            .map_err(|_| ExchangeError::Transport)?;
        match reply.as_slice() {
            [0] => {}
            [1] | [2] => {
                ids.extend(auth.headers().iter().map(|h| Hash::digest(h)));
                progress.reused = ids.len();
                complete = reply[0] == 2;
            }
            _ => return Err(ExchangeError::Rejected.into()),
        }
    } else {
        exchange
            .send_message(ControlMessageFormat::Fixed { length: 4 }, b"REPL")
            .await
            .map_err(|_| ExchangeError::Transport)?;
    }
    let mut seen: BTreeSet<_> = ids.iter().copied().collect();
    while !complete {
        scope.check()?;
        let bytes = exchange
            .recv_message(ControlMessageFormat::LengthPrefixed32 { maximum: MAX_BYTES })
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::InvalidData => ExchangeError::Rejected,
                _ => ExchangeError::Transport,
            })?;
        let manifest: Manifest = p2panda_core::cbor::decode_cbor_strict(bytes.as_slice())
            .map_err(|_| ExchangeError::Rejected)?;
        let covered = receive_page(exchange, store, &scope, &manifest, progress).await?;
        progress.completed_pages += usize::from(covered);
        ids.extend(manifest.ids.into_iter().filter(|id| seen.insert(*id)));
        complete = !manifest.more && covered;
        if complete {
            break;
        }
        // Continuation only: do not wait for an ACK before the next manifest.
        scope.check()?;
        send_receipt(
            exchange,
            Receipt {
                records_saved: covered,
                view_applied: false,
            },
        )
        .await?;
    }

    // A later predecessor can retire an earlier page's pending original.
    // Reconcile the entire scope against one final committed view.
    scope.check()?;
    let retained = store.settle().await.map_err(ReplicaFault::Store)?;
    let outcome = retained.outcome(scope.source, ids, progress);
    let receipt = outcome.receipt();
    scope.check()?;
    send_receipt(exchange, receipt).await?;
    if read_receipt(exchange).await? != receipt {
        return Err(ExchangeError::Rejected.into());
    }
    exchange
        .finish_send()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    exchange
        .recv_finished()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(outcome)
}

fn common_prefix(anchor: NetworkAnchor, records: &[ManagementRecord], token: &[u8]) -> usize {
    let Some((count, digest)) = token.split_at_checked(8) else {
        return 0;
    };
    let Ok(count) = usize::try_from(u64::from_be_bytes(count.try_into().unwrap())) else {
        return 0;
    };
    let Some(prefix) = records.get(..count) else {
        return 0;
    };
    let revision = prefix
        .iter()
        .fold(history_seed(anchor), |previous, record| {
            history_step(previous, Hash::digest(record.header()))
        });
    if revision.as_bytes() == digest {
        count
    } else {
        0
    }
}

/// Serve a frozen, applied snapshot. The host owns the operation deadline
/// and re-reads live admission wherever this exchange releases data.
pub async fn send_snapshot(
    exchange: &ControlExchange,
    anchor: NetworkAnchor,
    records: &[ManagementRecord],
    allowed: impl Fn() -> bool,
) -> Result<(), ExchangeError> {
    let request = exchange
        .recv_message(ControlMessageFormat::Fixed { length: 4 })
        .await
        .map_err(|_| ExchangeError::Transport)?;
    let start = match request.as_slice() {
        b"REPL" => 0,
        b"RPL2" if allowed() && !records.is_empty() => {
            let token = exchange
                .recv_message(ControlMessageFormat::Fixed { length: 40 })
                .await
                .map_err(|_| ExchangeError::Transport)?;
            let count = common_prefix(anchor, records, &token);
            if !allowed() {
                return Err(ExchangeError::Rejected);
            }
            let reply = if count == 0 {
                0
            } else if count == records.len() {
                2
            } else {
                1
            };
            exchange
                .send_message(ControlMessageFormat::Fixed { length: 1 }, &[reply])
                .await
                .map_err(|_| ExchangeError::Transport)?;
            if count == records.len() {
                let receipt = read_receipt(exchange).await?;
                if !receipt.records_saved || !allowed() {
                    return Err(ExchangeError::Rejected);
                }
                send_receipt(exchange, receipt).await?;
            }
            count
        }
        _ => return Err(ExchangeError::Rejected),
    };
    for page in Snapshot::pages(anchor, &records[start..]) {
        if !allowed() {
            return Err(ExchangeError::Rejected);
        }
        let (snapshot, manifest) = page.map_err(|_| ExchangeError::Rejected)?;
        let more = manifest.more;
        let bytes =
            p2panda_core::cbor::encode_cbor(&manifest).map_err(|_| ExchangeError::Rejected)?;
        if bytes.len() > MAX_BYTES {
            return Err(ExchangeError::Rejected);
        }
        exchange
            .send_message(
                ControlMessageFormat::LengthPrefixed32 { maximum: MAX_BYTES },
                &bytes,
            )
            .await
            .map_err(|_| ExchangeError::Transport)?;
        let allowed = &allowed;
        let mut sink = Box::pin(
            codec_sink::<LogSyncMessage<[u8; 16]>>(exchange, MAX_BYTES).with(
                |message| async move {
                    if !allowed() {
                        return Err(CodecError::Io(std::io::ErrorKind::PermissionDenied.into()));
                    }
                    Ok(message)
                },
            ),
        );
        let mut input = codec_stream::<LogSyncMessage<[u8; 16]>>(exchange, MAX_BYTES);
        provide_page(snapshot, manifest.logs, &mut sink, &mut input).await?;
        drop(input);
        drop(sink);
        let receipt = read_receipt(exchange).await?;
        if !receipt.records_saved || !allowed() {
            return Err(ExchangeError::Rejected);
        }
        // Withhold the old completion ACK while another page remains.
        // An old one-page reader cannot accept the next CBOR manifest
        // as a postcard Receipt, and therefore cannot report completion.
        if !more {
            send_receipt(exchange, receipt).await?;
        }
    }
    exchange
        .finish_send_confirmed()
        .await
        .map_err(|_| ExchangeError::Transport)?;
    Ok(())
}

impl Snapshot {
    fn pages(anchor: NetworkAnchor, records: &[ManagementRecord]) -> SnapshotPages<'_> {
        SnapshotPages {
            anchor,
            remaining: records,
        }
    }

    fn from_records(
        anchor: NetworkAnchor,
        records: &[ManagementRecord],
    ) -> Result<(Self, Manifest), SnapshotError> {
        let mut entries = Entries::new();
        let mut ids = Vec::new();
        let mut logs = Logs::new();
        let mut bytes = 0;
        for record in records {
            bytes += record.byte_len();
            if ids.len() >= MAX_RECORDS || bytes > MAX_BYTES {
                return Err(SnapshotError);
            }
            let operation = record.replica_operation().map_err(|_| SnapshotError)?;
            let author = operation.header.verifying_key;
            let log = operation.header.extensions.log_id;
            let author_logs = logs.entry(author).or_default();
            if !author_logs.contains(&log) {
                author_logs.push(log);
            }
            if !ids.contains(&operation.hash) {
                ids.push(operation.hash);
            }
            entries
                .entry((author, log))
                .or_default()
                .push((operation, record.header().to_vec()));
        }
        for log in entries.values_mut() {
            log.sort_by_key(|(op, _)| op.header.seq_num);
        }
        Ok((
            Self(Arc::new(entries)),
            Manifest {
                anchor,
                logs,
                ids,
                more: false,
            },
        ))
    }

    fn range(
        &self,
        author: &VerifyingKey,
        log: &[u8; 16],
        after: Option<SeqNum>,
        until: Option<SeqNum>,
    ) -> Option<&[Entry]> {
        self.0
            .get(&(*author, *log))
            .map(|entries| &entries[Self::range_indices(entries, after, until)])
    }

    fn range_indices(
        entries: &[Entry],
        after: Option<SeqNum>,
        until: Option<SeqNum>,
    ) -> std::ops::Range<usize> {
        // Entries in a snapshot log are sorted by sequence number.
        let start = after.map_or(0, |seq| {
            entries.partition_point(|(op, _)| op.header.seq_num <= seq)
        });
        let end = start
            + until.map_or(entries.len() - start, |seq| {
                entries[start..].partition_point(|(op, _)| op.header.seq_num <= seq)
            });
        start..end
    }
}

impl LogStore<AnyOperation, VerifyingKey, [u8; 16], SeqNum, Hash> for Snapshot {
    type Error = SnapshotError;
    async fn get_latest_entry_tx(
        &self,
        author: &VerifyingKey,
        log: &[u8; 16],
    ) -> Result<Option<AnyOperation>, Self::Error> {
        Ok(self
            .0
            .get(&(*author, *log))
            .and_then(|entries| entries.last())
            .map(|(op, _)| op.clone().into()))
    }
    async fn get_log_heights(
        &self,
        author: &VerifyingKey,
        logs: &[[u8; 16]],
    ) -> Result<Option<BTreeMap<[u8; 16], SeqNum>>, Self::Error> {
        let mut heights = BTreeMap::new();
        for log in logs {
            if let Some((op, _)) = self
                .0
                .get(&(*author, *log))
                .and_then(|entries| entries.last())
            {
                heights.insert(*log, op.header.seq_num);
            }
        }
        Ok((!heights.is_empty()).then_some(heights))
    }
    async fn get_log_size(
        &self,
        author: &VerifyingKey,
        log: &[u8; 16],
        after: Option<SeqNum>,
        until: Option<SeqNum>,
    ) -> Result<Option<(u32, u32)>, Self::Error> {
        Ok(self.range(author, log, after, until).map(|entries| {
            (
                entries.len() as u32,
                entries
                    .iter()
                    .map(|(op, header)| {
                        header.len() + op.body.as_ref().map_or(0, |body| body.as_bytes().len())
                    })
                    .sum::<usize>() as u32,
            )
        }))
    }
    fn log_entries(
        &self,
        author: &VerifyingKey,
        log: &[u8; 16],
        after: Option<SeqNum>,
        until: Option<SeqNum>,
    ) -> Result<LogStream<AnyOperation, [u8; 16], Self::Error>, Self::Error> {
        let key = (*author, *log);
        let entries = Arc::clone(&self.0);
        let range = entries
            .get(&key)
            .map(|log| Self::range_indices(log, after, until))
            .unwrap_or(0..0);
        Ok(Box::pin(futures_util::stream::iter(range).map(
            move |index| {
                let (operation, bytes) = &entries[&key][index];
                Ok(LogEntry {
                    entry: operation.clone().into(),
                    log_id: key.1,
                    bytes: bytes.clone(),
                })
            },
        )))
    }
    async fn prune_entries_tx(
        &self,
        _: &VerifyingKey,
        _: &[u8; 16],
        _: &SeqNum,
    ) -> Result<u64, Self::Error> {
        Err(SnapshotError)
    }
}

// Reuse the original p2panda postcard codec and LogSync algorithm. Complete
// messages replace raw streams; no read-ahead crosses the LogSync/receipt boundary.
fn codec_sink<M: serde::Serialize + Send>(
    exchange: &ControlExchange,
    maximum: usize,
) -> impl futures_util::Sink<M, Error = CodecError> + Unpin + Send {
    Box::pin(futures_util::sink::unfold(
        (),
        move |(), message| async move {
            let mut encoded = BytesMut::new();
            Codec::<M>::new()
                .max_frame_len(maximum)
                .encode(message, &mut encoded)?;
            exchange
                .send_message(
                    ControlMessageFormat::LengthPrefixed32 { maximum },
                    &encoded[4..],
                )
                .await?;
            Ok(())
        },
    ))
}
fn codec_stream<M: serde::de::DeserializeOwned + Send>(
    exchange: &ControlExchange,
    maximum: usize,
) -> impl futures_util::Stream<Item = Result<M, CodecError>> + Unpin + Send {
    Box::pin(futures_util::stream::unfold(
        false,
        move |ended| async move {
            if ended {
                return None;
            }
            let result = async {
                let body = exchange
                    .recv_message(ControlMessageFormat::LengthPrefixed32 { maximum })
                    .await?;
                let mut frame = BytesMut::with_capacity(4 + body.len());
                frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
                frame.extend_from_slice(&body);
                Codec::<M>::new()
                    .max_frame_len(maximum)
                    .decode(&mut frame)?
                    .ok_or_else(|| {
                        CodecError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "incomplete control frame",
                        ))
                    })
            }
            .await;
            let ended = result.is_err();
            Some((result, ended))
        },
    ))
}

#[cfg(test)]
mod direction_tests {
    use super::*;
    use futures_util::{sink, stream};
    use p2panda_core::{Body, Header};

    fn signed_log(
        sizes: impl IntoIterator<Item = usize>,
    ) -> (NetworkAnchor, Vec<ManagementRecord>) {
        use p2panda_auth::{
            Access, GroupsExtensionArgs,
            group::{GroupAction, GroupMember},
        };
        use p2panda_core::SigningKey;

        let key = SigningKey::from_bytes(&[3; 32]);
        let author = key.verifying_key();
        let log = [4; 16];
        let mut records = Vec::new();
        let mut previous = None;
        for (seq, size) in sizes.into_iter().enumerate() {
            let body = (size > 0).then(|| vec![seq as u8; size]);
            let mut builder = Header::builder().seq_num(seq as u32).backlink(previous);
            if let Some(body) = &body {
                builder = builder.body(body);
            }
            let header = builder.build(
                &key,
                ManagementExtension {
                    version: 1,
                    log_id: log,
                    group: GroupsExtensionArgs {
                        group_id: author,
                        action: GroupAction::Add {
                            member: GroupMember::Individual(author),
                            access: Access::read(),
                        },
                        dependencies: previous.into_iter().collect(),
                    },
                },
            );
            previous = Some(header.hash());
            records.push(ManagementRecord::from_parts(header.encode(), body));
        }
        let anchor = NetworkAnchor {
            root: author,
            genesis: Hash::digest(records[0].header()),
        };
        (anchor, records)
    }

    #[test]
    fn retries_skip_only_a_confirmed_ordered_prefix() {
        let (anchor, mut records) = signed_log(std::iter::repeat_n(0, 257));
        let mut token = [0; 40];
        let mut digest = history_seed(anchor);
        for (i, record) in records.iter().enumerate() {
            digest = history_step(digest, Hash::digest(record.header()));
            let count = i + 1;
            if count % 128 == 0 || count == records.len() {
                token[..8].copy_from_slice(&(count as u64).to_be_bytes());
                token[8..].copy_from_slice(digest.as_bytes());
                assert_eq!(common_prefix(anchor, &records, &token), count);
                assert_eq!(
                    Snapshot::pages(anchor, &records[count..]).count(),
                    3 - count.div_ceil(128)
                );
            }
        }
        records.swap(0, 1);
        assert_eq!(common_prefix(anchor, &records, &token), 0);
        assert_eq!(common_prefix(anchor, &records[..128], &token), 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn resuming_fetches_only_the_missing_tail_then_settles_a_full_hit() {
        use crate::control_protocol::AuthenticatedControl;
        use crate::management_auth::fixtures;
        struct Store(ManagementAuth);
        impl ReplicaStore for Store {
            type Error = AuthError;
            async fn applied_record(&self, _: Hash) -> Result<Option<ManagementRecord>, AuthError> {
                panic!("use a single page lookup")
            }
            async fn applied_page(
                &self,
                ids: &[Hash],
            ) -> Result<Vec<Option<ManagementRecord>>, AuthError> {
                assert_eq!(ids.len(), 1);
                assert!(!self.0.contains_operation(ids[0]));
                Ok(vec![None])
            }
            async fn commit(&mut self, original: VerifiedOriginal) -> Result<(), AuthError> {
                let record = original.into_record();
                self.0.accept_record(record.header(), record.body())?;
                Ok(())
            }
            async fn settle(&mut self) -> Result<RetainedIds, AuthError> {
                Ok(RetainedIds {
                    applied: self.0.headers().iter().map(Hash::digest).collect(),
                    pending: BTreeSet::new(),
                })
            }
        }
        let (anchor, records) = fixtures::fixed_history();
        let mut store = Store(fixtures::replay(anchor, &records[..records.len() - 1]));
        let (client, server, outgoing, incoming) = crate::data_stream::tests::quic_pair().await;
        for missing in [1, 0] {
            let base = store.0.clone();
            let mut progress = ReplicaProgress::default();
            let exchange = outgoing.open_control_exchange().await.unwrap();
            let scope = ExchangeScope {
                source: outgoing.remote_id(),
                anchor,
                allowed: || true,
            };
            let receive =
                receive_snapshot_resuming(&exchange, &mut store, scope, &mut progress, &base);
            let send = async {
                let peer = incoming.accept_control_exchange().await.unwrap();
                send_snapshot(&peer, anchor, &records, || true)
                    .await
                    .unwrap();
            };
            let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(receive, send)
            })
            .await
            .unwrap();
            assert!(result.unwrap().complete());
            assert_eq!(progress.received, missing);
            assert_eq!(progress.reused, records.len() - missing);
            assert_eq!(progress.completed_pages, missing);
        }
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn page_lookup_preserves_missing_slots() {
        struct Store(ManagementRecord);
        impl ReplicaStore for Store {
            type Error = ();
            async fn applied_record(&self, id: Hash) -> Result<Option<ManagementRecord>, ()> {
                Ok((Hash::digest(self.0.header()) == id).then(|| self.0.clone()))
            }
            async fn commit(&mut self, _: VerifiedOriginal) -> Result<(), ()> {
                unreachable!()
            }
            async fn settle(&mut self) -> Result<RetainedIds, ()> {
                unreachable!()
            }
        }
        let (_, mut records) = signed_log([0, 1]);
        let record = records.pop().unwrap();
        let ids = [
            Hash::digest(records[0].header()),
            Hash::digest(record.header()),
        ];
        let page = Store(record.clone()).applied_page(&ids).await.unwrap();
        assert_eq!(page, vec![None, Some(record)]);
    }

    #[test]
    fn pages_split_at_129_and_keep_oversized_originals_whole() {
        let pages = |anchor, records: &[ManagementRecord]| {
            Snapshot::pages(anchor, records)
                .map(|page| {
                    let (_, manifest) = page.unwrap();
                    (manifest.ids.len(), manifest.more)
                })
                .collect::<Vec<_>>()
        };
        let (anchor, records) = signed_log([0; 129]);
        assert_eq!(pages(anchor, &records[..128]), [(128, false)]);
        assert_eq!(pages(anchor, &records), [(128, true), (1, false)]);

        let mib = 1024 * 1024;
        let (anchor, records) = signed_log([mib, mib, 2 * mib, 5 * mib, 0]);
        // Signed headers tip the first three over the 4 MiB target.
        assert_eq!(
            pages(anchor, &records),
            [(2, true), (1, true), (1, true), (1, false)]
        );
    }

    #[test]
    fn page_budget_counts_reused_and_wire_originals_together() {
        let mut bytes = PageBudget::default();
        assert!(bytes.charge(6 * 1024 * 1024));
        assert!(bytes.charge(10 * 1024 * 1024));
        assert!(!bytes.charge(1));
        let mut records = PageBudget::default();
        for _ in 0..4096 {
            assert!(records.charge(1));
        }
        assert!(!records.charge(1));
    }

    #[test]
    fn final_receipt_counts_pending_but_excludes_retired_originals() {
        let source = iroh_base::SecretKey::from_bytes(&[3; 32]).public();
        let pending = Hash::digest(b"pending");
        let applied = Hash::digest(b"applied");
        let retired = Hash::digest(b"retired");
        let retained = RetainedIds {
            applied: BTreeSet::from([applied, Hash::digest(b"other source")]),
            pending: BTreeSet::from([pending]),
        };
        let progress = ReplicaProgress::default();
        let held = retained.outcome(source, vec![pending, applied], &progress);
        assert_eq!(held.saved, [pending, applied]);
        assert_eq!(held.applied, [applied]);
        assert!(held.receipt().records_saved && !held.receipt().view_applied);
        assert!(!held.complete());
        let lost = retained.outcome(source, vec![pending, retired, applied], &progress);
        assert_eq!(lost.saved, [pending, applied]);
        assert_eq!(lost.applied, [applied]);
        assert!(!lost.receipt().records_saved && !lost.complete());
    }

    #[tokio::test]
    async fn log_metadata_matches_the_requested_originals() {
        let (anchor, records) = signed_log([0, 4 * 1024 * 1024, 6 * 1024 * 1024]);
        let author = anchor.root;
        let log = [4; 16];
        let (snapshot, _) = Snapshot::from_records(anchor, &records).unwrap();
        let heights = snapshot
            .get_log_heights(&author, &[log, [9; 16]])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(heights, BTreeMap::from([(log, 2)]));
        for (after, until, expected) in [
            (None, None, &records[..]),
            (Some(0), Some(1), &records[1..2]),
            (Some(1), None, &records[2..]),
            (Some(2), Some(1), &records[..0]),
        ] {
            let bytes: usize = expected
                .iter()
                .map(|record| record.header().len() + record.body().map_or(0, <[u8]>::len))
                .sum();
            assert_eq!(
                snapshot
                    .get_log_size(&author, &log, after, until)
                    .await
                    .unwrap(),
                Some((expected.len() as u32, bytes as u32))
            );
            let mut entries = snapshot.log_entries(&author, &log, after, until).unwrap();
            for record in expected {
                let entry = entries.next().await.unwrap().unwrap();
                assert_eq!(entry.log_id, log);
                assert_eq!(entry.bytes, record.header());
                assert_eq!(entry.entry.hash, Hash::digest(record.header()));
                assert_eq!(entry.entry.body.as_ref().map(Body::as_bytes), record.body());
            }
            assert!(entries.next().await.is_none());
        }
        assert_eq!(
            snapshot
                .get_log_size(&author, &[9; 16], None, None)
                .await
                .unwrap(),
            None
        );
        assert!(
            snapshot
                .log_entries(&author, &[9; 16], None, None)
                .unwrap()
                .next()
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn receive_delivers_original_records_before_completing() {
        use p2panda_core::SigningKey;

        let key = SigningKey::from_bytes(&[5; 32]);
        let author = key.verifying_key();
        let log = [6; 16];
        let body = b"complete body".to_vec();
        let admin = SigningKey::from_bytes(&[7; 32]).verifying_key();
        let (anchor, record) =
            crate::management_auth::fixtures::create(&key, admin, log, Some(&body));
        let raw = record.header().to_vec();
        for interrupted in [false, true] {
            let (_, manifest) =
                Snapshot::from_records(anchor, std::slice::from_ref(&record)).unwrap();
            let mut output = sink::drain();
            let end = if interrupted {
                Err(())
            } else {
                Ok(LogSyncMessage::Done)
            };
            let mut input = stream::iter([
                Ok::<_, ()>(LogSyncMessage::Have(BTreeMap::from([(
                    author,
                    BTreeMap::from([(log, 0)]),
                )]))),
                Ok(LogSyncMessage::PreSync {
                    total_operations: 1,
                    total_bytes: (raw.len() + body.len()) as u32,
                }),
                Ok(LogSyncMessage::Operation((raw.clone(), Some(body.clone())))),
                end,
            ]);
            manifest.validate(anchor).unwrap();
            let mut incoming = manifest.receive(
                Snapshot::default(),
                PageBudget::default(),
                &mut output,
                &mut input,
            );
            let received = incoming.next().await.unwrap().unwrap();
            assert_eq!(received.header(), raw);
            assert_eq!(received.body(), Some(body.as_slice()));
            if interrupted {
                assert!(matches!(
                    incoming.next().await,
                    Err(ExchangeError::Transport)
                ));
            } else {
                assert!(incoming.next().await.unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    async fn provider_accepts_fetch_control_and_rejects_reverse_operations() {
        type Message = LogSyncMessage<[u8; 16]>;
        for (last, rejected) in [
            (Message::Done, false),
            (Message::Operation((vec![], None)), true),
        ] {
            let mut input = stream::iter([
                Ok::<_, ()>(Message::Have(Default::default())),
                Ok(Message::PreSync {
                    total_operations: 0,
                    total_bytes: 0,
                }),
                Ok(last),
            ]);
            let result = provide_page(
                Snapshot::default(),
                Logs::default(),
                &mut sink::drain(),
                &mut input,
            )
            .await;
            if rejected {
                assert!(matches!(result, Err(ExchangeError::Rejected)));
            } else {
                result.unwrap();
            }
        }
    }
}

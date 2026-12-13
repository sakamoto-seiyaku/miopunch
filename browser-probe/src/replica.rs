//! Browser adapter of the shared native LogSync wire protocol.
use super::*;
use crate::applied_history::OriginalIndex;
use crate::management_auth::{ManagementRecord, VerifiedOriginal};
use crate::replica_snapshot::{
    ExchangeScope, MAX_BYTES, ReplicaFault, ReplicaProgress, ReplicaStore, RetainedIds,
    receive_snapshot, receive_snapshot_resuming,
};
use iroh::endpoint::ControlExchange;

struct BrowserReplicaStore<'a> {
    node: &'a mut BrowserNetwork,
    known: OriginalIndex,
    auth: Arc<ManagementAuth>,
}

fn applied_original(
    auth: &ManagementAuth,
    id: Hash,
    record: &(Vec<u8>, Option<Vec<u8>>),
) -> Result<ManagementRecord, JsValue> {
    let verified = auth.header_by_hash(id).ok_or_else(rejected)?;
    ManagementRecord::new(record.0.clone(), record.1.as_deref())
        .with_verified_header(verified)
        .ok_or_else(rejected)
}

impl ReplicaStore for BrowserReplicaStore<'_> {
    type Error = JsValue;

    async fn applied_record(&self, id: Hash) -> Result<Option<ManagementRecord>, JsValue> {
        let Some(record) = self.known.records.get(&id) else {
            return Ok(None);
        };
        applied_original(&self.auth, id, record).map(Some)
    }

    async fn applied_page(&self, ids: &[Hash]) -> Result<Vec<Option<ManagementRecord>>, JsValue> {
        let mut bytes = 0usize;
        let mut page = Vec::with_capacity(ids.len());
        for &id in ids {
            let Some(record) = self.known.records.get(&id) else {
                page.push(None);
                continue;
            };
            bytes = bytes
                .saturating_add(record.0.len())
                .saturating_add(record.1.as_ref().map_or(0, Vec::len));
            if bytes > MAX_BYTES {
                return Err(rejected());
            }
            page.push(Some(applied_original(&self.auth, id, record)?));
        }
        Ok(page)
    }

    async fn commit(&mut self, original: VerifiedOriginal) -> Result<(), JsValue> {
        let (header, body) = original.into_record().into_parts();
        self.node.ingest_record(header, body).await?;
        Ok(())
    }

    async fn settle(&mut self) -> Result<RetainedIds, JsValue> {
        self.node.refresh_service_snapshot().await?;
        let saved = &self.node.saved;
        Ok(RetainedIds {
            applied: saved
                .records
                .iter()
                .map(|(header, _)| Hash::digest(header))
                .collect(),
            pending: saved
                .pending
                .iter()
                .map(|(header, _)| Hash::digest(header))
                .collect(),
        })
    }
}

impl SavedNode {
    fn control_state(&self) -> Result<serde_json::Value, JsValue> {
        let auth = self.management_view()?.ok_or_else(rejected)?;
        let members: Vec<_> = auth
            .effective_members()
            .map(|member| {
                serde_json::json!({
                    "id": member.id.to_string(),
                    "administrator": member.administrator,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "records": self.records.len(),
            "pending": self.pending.len(),
            "members": members,
        }))
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub async fn ingest_management_record(
        &mut self,
        header: String,
        body: Option<String>,
    ) -> Result<String, JsValue> {
        let header = hex::decode(header).map_err(error)?;
        let body = body.map(hex::decode).transpose().map_err(error)?;
        Ok(self.ingest_record(header, body).await?.to_string())
    }
    pub fn control_record(&self, id: String) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        let record = saved
            .records
            .iter()
            .find(|(header, _)| Hash::digest(header).to_string() == id)
            .ok_or_else(rejected)?;
        Ok(serde_json::json!({"header":hex::encode(&record.0),"body":record.1.as_ref().map(hex::encode)}).to_string())
    }
    pub fn control_state(&self) -> Result<String, JsValue> {
        Ok(self.gate.service_snapshot()?.control_state()?.to_string())
    }
    pub async fn sync_replica(&mut self, target: String) -> Result<String, JsValue> {
        self.sync_replica_mode(target, false).await
    }
}

impl BrowserNetwork {
    /// Set resume only from an authenticated peer capability, never after a
    /// timeout or merely because the local store contains applied records.
    pub(super) async fn sync_replica_mode(
        &mut self,
        target: String,
        resume: bool,
    ) -> Result<String, JsValue> {
        let started = n0_future::time::Instant::now();
        let deadline = started + self.caller_budget;
        self.last_replica = None;
        let target = n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                self.refresh_service_snapshot().await?;
                let target = target.parse().map_err(error)?;
                if !BrowserGate::permits(&self.saved, target, REPLICA_ALPN) {
                    return Err(rejected());
                }
                Ok(target)
            },
        )
        .await
        .map_err(error)??;
        let connection = self
            .connect_target_until(target, REPLICA_ALPN, deadline)
            .await?;
        let _scope = RequestConnection(Some(connection.clone()));
        let original = connection.stable_id();
        let binding = replica_binding(&connection)?;
        let before = self.replica_session(&connection);
        let mut progress = ReplicaProgress::default();
        let result = self
            .receive_replica(&connection, deadline, &mut progress, resume)
            .await;
        self.last_replica = Some(
            serde_json::json!({"before":before,"after":self.replica_session(&connection),
            "stableUnchanged":connection.stable_id()==original,"bindingUnchanged":replica_binding(&connection).is_ok_and(|current|current==binding),
            "callerBudgetMs":self.caller_budget.as_millis(),"operationMs":started.elapsed().as_millis(),
            "remainingCallerMs":deadline.saturating_duration_since(n0_future::time::Instant::now()).as_millis(),
            "transfer":progress,
            "completeReturned":result.as_ref().ok().and_then(|value|serde_json::from_str::<serde_json::Value>(value).ok()).is_some_and(|value|value["complete"]==true),
            "failure":result.as_ref().err().map(|cause|format!("{cause:?}"))}),
        );
        connection.close(0u32.into(), b"replica completed");
        result
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// The most recent actual original-M exchange, observed before close. No
    /// exporter, credentials or stored node material are exposed here.
    pub fn replica_diagnostics(&self) -> String {
        serde_json::to_string(&self.last_replica).expect("serializable replica observations")
    }
    /// Serve one authenticated member exchange. The caller drives the page's
    /// foreground accept loop; closing the page only disconnects the node.
    pub async fn serve_replica(&self) -> Result<(), JsValue> {
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let attempt = crate::connection_coordinator::AttemptContext::new(
            deadline,
            tokio_util::sync::CancellationToken::new(),
        );
        n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                // Register the protocol before reading a potentially large installed
                // snapshot so the dispatcher can retain a concurrent replica caller.
                let (accepting, ()) = futures_util::try_join!(
                    self.incoming.receive(REPLICA_ALPN, &attempt),
                    self.check_store(),
                )?;
                let connection = accepting
                    .with_caller_deadline(deadline)
                    .with_attempt_cancellation(attempt.cancellation.clone())
                    .await
                    .map_err(error)?;
                let _scope = RequestConnection(Some(connection.clone()));
                self.check_store().await?;
                let saved = self.gate.service_snapshot()?;
                let auth = saved.management_view()?.ok_or_else(rejected)?;
                let records: Vec<_> = saved
                    .records
                    .iter()
                    .map(|record| applied_original(&auth, Hash::digest(&record.0), record))
                    .collect::<Result<_, _>>()?;
                let result = self
                    .provide_replica(&connection, saved.invitation()?.anchor, &records)
                    .await;
                connection.close(0u32.into(), b"replica served");
                result
            },
        )
        .await
        .map_err(error)?
    }
}
impl BrowserNetwork {
    fn replica_session(&self, connection: &Connection) -> serde_json::Value {
        let gate = self.gate.session_status(connection);
        let mut observation = serde_json::json!({"stableId":connection.stable_id(),"remoteId":connection.remote_id().to_string(),
            "alpn":String::from_utf8_lossy(connection.alpn()),"closed":connection.close_reason().is_some(),
            "currentPermission":gate["currentPermission"],
            "secretGeneration":gate["secretGeneration"],
            "paths":connection.paths().iter().map(|path| {
                let stats=path.stats();
                let is_rtc={
                    #[cfg(feature="rtc-probe")]
                    {matches!(path.remote_addr(),iroh::TransportAddr::Custom(addr) if addr.id()==crate::rtc_transport::TRANSPORT_ID)}
                    #[cfg(not(feature="rtc-probe"))]
                    {false}
                };
                serde_json::json!({"pathId":path.id().to_string(),"selected":path.is_selected(),"isRelay":path.is_relay(),"isIp":path.is_ip(),
                    "isRtc":is_rtc,
                    "sentBytes":stats.udp_tx.bytes,"receivedBytes":stats.udp_rx.bytes,"streamFramesSent":stats.frame_tx.stream,
                    "streamFramesReceived":stats.frame_rx.stream,"datagramFramesSent":stats.frame_tx.datagram,"datagramFramesReceived":stats.frame_rx.datagram})
            }).collect::<Vec<_>>()});
        observation["sourceRevision"] = serde_json::json!(gate["sourceRevision"]);
        #[cfg(feature = "rtc-probe")]
        {
            observation["bootstrap"] = serde_json::json!(gate["bootstrap"]);
            observation["permissionRevision"] = serde_json::json!(gate["permissionRevision"]);
            observation["resourceRevision"] =
                serde_json::json!(self.rtc_transport.resource_revision());
            observation["activeAssociations"] =
                serde_json::json!(self.rtc_transport.active_associations());
            observation["activePumpTasks"] = serde_json::json!(self.rtc_transport.active_pumps());
        }
        observation
    }
    fn replica_allowed(&self, connection: &Connection) -> bool {
        self.gate.replica_allowed(connection)
    }
    pub(super) async fn ingest_record(
        &mut self,
        header: Vec<u8>,
        body: Option<Vec<u8>>,
    ) -> Result<Hash, JsValue> {
        if header.len() + body.as_ref().map_or(0, Vec::len) > MAX_BYTES {
            return Err(rejected());
        }
        let id = self.gate.ingest_replica_owned(header, body).await?;
        self.refresh_service_snapshot().await?;
        Ok(id)
    }
    async fn receive_replica(
        &mut self,
        connection: &Connection,
        deadline: n0_future::time::Instant,
        progress: &mut ReplicaProgress,
        resume: bool,
    ) -> Result<String, JsValue> {
        let result = n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                if !self.replica_allowed(connection) {
                    return Err(rejected());
                }
                let (send, recv) = connection
                    .open_bi()
                    .await
                    .map_err(|_| error("replica transport failed"))?;
                let stream_id = send.id().to_string();
                let exchange = ControlExchange::from_streams(send, recv);
                let gate = self.gate.clone();
                let scope = ExchangeScope {
                    source: connection.remote_id(),
                    anchor: self.saved.invitation()?.anchor,
                    allowed: || gate.replica_allowed(connection),
                };
                let mut store = BrowserReplicaStore {
                    known: self.saved.records.original_index(),
                    auth: self.saved.management_view()?.ok_or_else(rejected)?,
                    node: self,
                };
                let outcome = if resume {
                    let applied = store.auth.clone();
                    receive_snapshot_resuming(&exchange, &mut store, scope, progress, &applied)
                        .await
                } else {
                    receive_snapshot(&exchange, &mut store, scope, progress).await
                }
                .map_err(|fault| match fault {
                    ReplicaFault::Exchange(cause) => replica_exchange_error(cause),
                    ReplicaFault::Invalid(cause) => error(cause),
                    ReplicaFault::Store(cause) => cause,
                })?;
                let names = |ids: &[Hash]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
                Ok(serde_json::json!({
                    "source": outcome.source.to_string(),
                    "scope": names(&outcome.scope),
                    "saved": names(&outcome.saved),
                    "applied": names(&outcome.applied),
                    "streamId": stream_id,
                    "transport_done": outcome.transport_done,
                    "complete": outcome.complete(),
                    "received": outcome.received,
                    "reused": outcome.reused,
                    "completedPages": outcome.completed_pages,
                    "lookup": {
                        "indexedRecords": store.known.records.len(),
                        "chunkVisits": store.known.chunks,
                    }
                })
                .to_string())
            },
        )
        .await
        .unwrap_or_else(|_| Err(error("replica transport failed")));
        if result.is_err() {
            connection.close(0u32.into(), b"replica rejected");
        }
        result
    }
    async fn provide_replica(
        &self,
        connection: &Connection,
        anchor: NetworkAnchor,
        records: &[ManagementRecord],
    ) -> Result<(), JsValue> {
        let result = async {
            if !self.replica_allowed(connection) {
                return Err(rejected());
            }
            let (send, recv) = connection.accept_bi().await.map_err(error)?;
            let exchange = ControlExchange::from_streams(send, recv);
            crate::replica_snapshot::send_snapshot(&exchange, anchor, records, || {
                self.replica_allowed(connection)
            })
            .await
            .map_err(replica_exchange_error)
        }
        .await;
        if result.is_err() {
            connection.close(0u32.into(), b"replica rejected");
        }
        result
    }
}

fn replica_exchange_error(failure: crate::replica_snapshot::ExchangeError) -> JsValue {
    match failure {
        crate::replica_snapshot::ExchangeError::Rejected => rejected(),
        crate::replica_snapshot::ExchangeError::Transport => error("replica transport failed"),
    }
}

fn replica_binding(connection: &Connection) -> Result<[u8; 32], JsValue> {
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, b"miocube/replica-session-observation/1", &[])
        .map_err(|_| error("original replica binding unavailable"))?;
    Ok(binding)
}

impl SavedNode {
    pub(super) fn settle_pending(&self) -> Result<Self, JsValue> {
        if self.pending.is_empty() {
            return Ok(self.clone());
        }
        let anchor = self.invitation()?.anchor;
        let settled = crate::pending_management::settle_after_bundle(
            self.records.verified(anchor).map_err(error)?,
            self.pending.clone(),
        )
        .map_err(error)?;
        let mut next = self.clone();
        next.pending = settled.pending;
        if !settled.applied.is_empty() {
            next.records.extend(settled.applied);
            next.records.remember_verified(anchor, settled.auth);
        }
        next.verify()?;
        Ok(next)
    }

    pub(super) fn merge_records(&self, records: Records) -> Result<Self, JsValue> {
        let anchor = self.invitation()?.anchor;
        let mut next = self.clone();
        let settled = crate::pending_management::settle(
            next.records.verified(anchor).map_err(error)?,
            anchor,
            std::mem::take(&mut next.pending),
            records,
        )
        .map_err(error)?;
        next.pending = settled.pending;
        if crate::management_record::history_page(&next.pending)
            .map_err(error)?
            .len()
            != next.pending.len()
        {
            return Err(error(
                "unresolved management history exceeds the pending limit",
            ));
        }
        if !settled.applied.is_empty() {
            next.records.extend(settled.applied);
            next.records.remember_verified(anchor, settled.auth);
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::fixtures;

    #[test]
    fn bundle_and_individual_predecessors_settle_the_same_reopened_waiters() {
        let (anchor, records) = fixtures::fixed_history();
        let mut node = SavedNode::fresh([12; 32]);
        node.invitation = Some(
            [
                anchor.root.as_bytes().as_slice(),
                anchor.genesis.as_bytes().as_slice(),
                node.identity().as_bytes().as_slice(),
            ]
            .concat(),
        );
        let originals: Records = records
            .into_iter()
            .map(|record| record.into_parts())
            .collect();
        let pending = node
            .merge_records(vec![originals[0].clone(), originals[4].clone()])
            .unwrap();
        let pending: SavedNode =
            serde_json::from_slice(&serde_json::to_vec(&pending).unwrap()).unwrap();
        let receive = |count| {
            let bundle = crate::service_protocol::ServiceBundle {
                management: originals[..count].to_vec(),
                services: Vec::new(),
            };
            let (next, policy_error) = pending.with_service_bundle(&bundle).unwrap();
            assert!(policy_error.is_none());
            next
        };
        assert_eq!(receive(3).pending.len(), 1);
        let bundled = receive(4);
        let direct = pending.merge_records(originals[1..4].to_vec()).unwrap();
        assert!(bundled.pending.is_empty());
        assert_eq!(bundled.records.to_vec(), direct.records.to_vec());
        assert_eq!(bundled.records.to_vec(), originals);
    }

    #[test]
    fn fixed_originals_survive_browser_deltas_and_pending_reopen() {
        #[derive(Deserialize)]
        struct Delta(#[serde(with = "crate::management_record::stored_records")] Records);

        let (anchor, records) = fixtures::fixed_history();
        let mut saved = SavedNode::fresh([12; 32]);
        let mut invitation = anchor.root.as_bytes().to_vec();
        invitation.extend_from_slice(anchor.genesis.as_bytes());
        invitation.extend_from_slice(saved.identity().as_bytes());
        saved.invitation = Some(invitation);
        for index in [0, 4, 4, 3, 2, 1] {
            let original = VerifiedOriginal::verify(records[index].clone(), anchor).unwrap();
            let next = saved
                .merge_records(vec![original.into_record().into_parts()])
                .unwrap();
            next.service_access().unwrap();
            // The incremental store persists the applied delta and pending
            // originals separately. Hydrate them without the in-memory cache.
            let added = next.records.delta_json(saved.records.len()).unwrap();
            let Delta(added) = serde_json::from_str(&added).unwrap();
            saved.records.extend(added);
            saved.pending =
                serde_json::from_str(&serde_json::to_string(&next.pending).unwrap()).unwrap();
        }
        let raw = serde_json::to_string(&saved).unwrap();
        let reopened: SavedNode = serde_json::from_str(&raw).unwrap();
        assert_eq!(reopened.invitation().unwrap().anchor, anchor);
        assert!(reopened.pending.is_empty());
        let auth = reopened.verify().unwrap().unwrap();
        assert_eq!(auth.tips(), vec![Hash::digest(records[4].header())]);
        let index = reopened.records.original_index();
        assert_eq!(index.records.len(), records.len());
        for record in records {
            let id = Hash::digest(record.header());
            let read = applied_original(&auth, id, &index.records[&id]).unwrap();
            assert_eq!(read, record);
        }
    }
}

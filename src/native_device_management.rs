//! Public Native device operations. Credentials stay at the confirming host;
//! pending descriptions and original signed results survive retries/reopen.
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use iroh::{EndpointAddr, endpoint::Connection};
use p2panda_core::{Hash, SigningKey, VerifyingKey};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    admission_history_wire::{HistoryBinding, HistoryCheckpoint},
    control_protocol::{AuthenticatedControl, ControlOwner},
    data_stream::DataStream,
    device_operation::{
        ApprovalContext, DEVICE_ALPN, DEVICE_RESULT_ALPN, DeviceAction, DeviceApproval,
        DeviceOperation, OperationEntry, OperationJournal,
    },
    device_protocol::{
        DEPARTURE_ALPN, DepartureDelivery, DeviceReply, DeviceRequest, REMOVAL_ALPN, RemovalNotice,
        ResultReply, ResultRequest, read_message, write_exchange,
    },
    native_client::{ClientError, NativeClient},
    native_file_transfer::NativeFiles,
    native_migration::SourceExit,
    native_network::NativeNetwork,
    native_services::NativeServices,
    recovery_card::RecoveryCard,
    resources::{ContactClass, ResourceEndpoint},
    service_protocol::{ServiceBundle, next_member_sync_peer, read_guest, write_guest},
};

const JOURNAL: &str = "device.operations";

/// One immutable prefix per restricted exchange scope. The core checks the
/// complete binding (including decision) before advertising a resume cursor.
/// Revision checks keep a late writer or cleanup from replacing a newer prefix.
struct DecisionStage {
    pool: sqlx::SqlitePool,
    scope: Vec<u8>,
    revision: AtomicI64,
}

impl DecisionStage {
    fn new(node: &NativeNetwork, alpn: &[u8], peer: VerifyingKey, request: Option<Hash>) -> Self {
        let mut scope = alpn.to_vec();
        scope.extend_from_slice(peer.as_bytes());
        if let Some(id) = request {
            scope.extend_from_slice(id.as_bytes());
        }
        Self {
            pool: node.store.pool.clone(),
            scope,
            revision: AtomicI64::new(0),
        }
    }

    async fn load(&self) -> io::Result<Option<HistoryCheckpoint>> {
        let rows: Vec<(i64, Vec<u8>, i64, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT revision,binding,first_record,complete,originals FROM device_proof_pages
             WHERE scope=? ORDER BY first_record",
        )
        .bind(&self.scope)
        .fetch_all(&self.pool)
        .await
        .map_err(io::Error::other)?;
        let mut records = Vec::new();
        let mut state = None;
        for (revision, bytes, offset, complete, page) in rows {
            let binding: (HistoryBinding, Hash) =
                p2panda_core::cbor::decode_cbor_strict(bytes.as_slice())
                    .map_err(io::Error::other)?;
            if offset != records.len() as i64
                || state.is_some_and(|(previous, finished)| previous != binding || finished)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            records.extend(crate::management_record::decode_raw_records(&page)?);
            state = Some((binding, complete));
            self.revision.store(revision, Ordering::Release);
        }
        Ok(state.map(|((binding, decision), complete)| {
            HistoryCheckpoint::new(binding, decision, records, complete)
        }))
    }

    async fn persist(&self, checkpoint: HistoryCheckpoint) -> io::Result<()> {
        self.write(Some(checkpoint)).await.map_err(io::Error::other)
    }

    async fn clear(&self) -> Result<(), ClientError> {
        self.write(None).await
    }

    async fn write(&self, checkpoint: Option<HistoryCheckpoint>) -> Result<(), ClientError> {
        let mut tx = self.pool.begin().await?;
        let last: Option<(i64, Vec<u8>, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT revision,binding,first_record,substr(originals,1,4) FROM device_proof_pages
             WHERE scope=? ORDER BY first_record DESC LIMIT 1",
        )
        .bind(&self.scope)
        .fetch_optional(&mut *tx)
        .await?;
        if last.as_ref().map_or(0, |row| row.0) != self.revision.load(Ordering::Acquire) {
            return if checkpoint.is_none() {
                Ok(())
            } else {
                Err("decision checkpoint superseded".into())
            };
        }
        let mut start = 0;
        if let (Some(checkpoint), Some((_, bytes, first, count))) = (&checkpoint, last) {
            let previous: (HistoryBinding, Hash) =
                p2panda_core::cbor::decode_cbor_strict(bytes.as_slice())?;
            if previous == (checkpoint.binding, checkpoint.authorization)
                && !checkpoint.records.is_empty()
            {
                start = first as usize + u32::from_be_bytes(count.as_slice().try_into()?) as usize;
            }
        }
        if start == 0 {
            sqlx::query("DELETE FROM device_proof_pages WHERE scope=?")
                .bind(&self.scope)
                .execute(&mut *tx)
                .await?;
        }
        let mut revision = 0;
        if let Some(checkpoint) = checkpoint.filter(|c| !c.records.is_empty()) {
            if start >= checkpoint.records.len() {
                return Err("invalid decision checkpoint offset".into());
            }
            let records = checkpoint
                .records
                .iter()
                .skip(start)
                .cloned()
                .collect::<Vec<_>>();
            let (count, page) = crate::management_record::raw_records_page(&records, 0)?;
            if count != records.len() {
                return Err("decision checkpoint exceeds page limit".into());
            }
            let binding =
                p2panda_core::cbor::encode_cbor(&(checkpoint.binding, checkpoint.authorization))?;
            revision = sqlx::query(
                "INSERT INTO device_proof_pages
                (scope,binding,first_record,complete,originals) VALUES (?,?,?,?,?)",
            )
            .bind(&self.scope)
            .bind(binding)
            .bind(start as i64)
            .bind(checkpoint.complete)
            .bind(page)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
        }
        tx.commit().await?;
        self.revision.store(revision, Ordering::Release);
        Ok(())
    }
}

async fn receipt_history(
    node: &NativeNetwork,
    approval: &DeviceApproval,
) -> Result<crate::service_protocol::ManagementRecords, ClientError> {
    let mut records = node
        .store
        .applied_records()
        .await?
        .into_iter()
        .map(|record| record.into_parts())
        .collect::<Vec<_>>();
    if !records
        .iter()
        .any(|(header, _)| Hash::digest(header) == approval.record_id())
    {
        records.push((approval.record.clone(), None));
    }
    Ok(records)
}

const MAX_EVIDENCE_BYTES: usize = 256 * 1024 * 1024;

/// Compact UI data only. Never use cached status to authorize an operation.
#[derive(Default)]
pub(crate) struct OperationProjection {
    views: Option<(Hash, bool, Vec<Value>)>,
    settled: Option<Hash>,
}

pub(crate) fn decode_journal(
    anchor: crate::management_auth::NetworkAnchor,
    bytes: &[u8],
) -> Result<OperationJournal, ClientError> {
    Ok(OperationJournal::from_storage_bytes(
        anchor,
        bytes,
        MAX_EVIDENCE_BYTES,
    )?)
}

pub(crate) fn encode_journal(
    anchor: crate::management_auth::NetworkAnchor,
    journal: &OperationJournal,
) -> Result<Vec<u8>, ClientError> {
    Ok(journal.storage_bytes(anchor)?)
}

pub(crate) fn load(node: &NativeNetwork) -> Result<OperationJournal, ClientError> {
    match std::fs::read(node.directory.join(JOURNAL)) {
        Ok(bytes) => decode_journal(node.anchor, &bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OperationJournal::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(node: &NativeNetwork, journal: &OperationJournal) -> Result<(), ClientError> {
    let bytes = encode_journal(node.anchor, journal)?;
    // Invalidate before rename, including an uncertain directory-sync reply.
    *node.operations.lock().unwrap() = OperationProjection::default();
    crate::native_files::write_private_atomic(&node.directory.join(JOURNAL), &bytes)?;
    node.store.changes.publish();
    Ok(())
}

fn operation_view(
    entry: &OperationEntry,
    local: VerifyingKey,
    auth: &crate::management_auth::ManagementAuth,
    holds: bool,
) -> Result<Value, ClientError> {
    let mut view = entry.view(local, auth);
    if entry.approval.is_none() && entry.operation.requires_genesis() {
        view["confirmation_routes"] =
            serde_json::to_value(entry.confirmation_routes(auth, local, holds)?)?;
    }
    Ok(view)
}

pub(crate) fn operation_state(node: &NativeNetwork) -> Result<Value, ClientError> {
    let auth = node.store.authorization_arc();
    let local = node.node_key.verifying_key();
    let mut cache = node.operations.lock().unwrap();
    let revision = auth.revision();
    let holds = node.directory.join("genesis.credential").exists();
    if cache
        .views
        .as_ref()
        .is_none_or(|(at, held, _)| *at != revision || *held != holds)
    {
        let journal = load(node)?;
        let views = journal
            .entries
            .iter()
            .map(|entry| operation_view(entry, local, &auth, holds))
            .collect::<Result<_, _>>()?;
        cache.views = Some((revision, holds, views));
    }
    Ok(json!({
        "operations": &cache.views.as_ref().unwrap().2,
        "holds_genesis": holds
    }))
}

async fn install(
    node: &mut NativeNetwork,
    services: &mut NativeServices,
    files: &Arc<NativeFiles>,
    approval: &DeviceApproval,
) -> Result<(), ClientError> {
    node.ingest_management_record(&approval.record, None)
        .await?;
    services.refresh_access(node, files).await?;
    Ok(())
}

impl NativeClient {
    /// Propose one exact effect; this neither unlocks a key nor executes it.
    pub async fn propose_device_operation(
        &self,
        action: DeviceAction,
        target: VerifyingKey,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let node = client_runtime.node.lock().await;
        let access = client_runtime.services.lock().await.access_shared(&node)?;
        let operation = DeviceOperation::propose_from_access(node.anchor, &access, action, target)?;
        let mut journal = load(&node)?;
        journal.retain(operation.clone())?;
        save(&node, &journal)?;
        operation_view(
            journal.get(operation.id)?,
            node.node_key.verifying_key(),
            &access.auth,
            node.directory.join("genesis.credential").exists(),
        )
    }

    pub async fn device_operations(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let node = client_runtime.node.lock().await;
        operation_state(&node)
    }

    /// Confirm exactly this descriptor with this host's retained credential.
    /// A retry returns and installs the original result, never a new signature.
    pub async fn confirm_device_operation(&self, id: Hash) -> Result<Value, ClientError> {
        self.commit_device_operation(id, ApprovalContext::ConfirmGenesis, None)
            .await
    }

    /// Explicit offline fallback. The supplied card is used for this operation
    /// and is neither persisted nor converted into a general elevation window.
    pub async fn confirm_device_operation_offline(
        &self,
        id: Hash,
        card: &RecoveryCard,
    ) -> Result<Value, ClientError> {
        self.commit_device_operation(id, ApprovalContext::ConfirmGenesis, Some(card))
            .await
    }

    /// Daily administrator removal or explicitly confirmed ordinary departure.
    /// It does not read the genesis credential, even on its custodian.
    pub async fn execute_device_operation(&self, id: Hash) -> Result<Value, ClientError> {
        self.commit_device_operation(id, ApprovalContext::Daily, None)
            .await
    }

    async fn commit_device_operation(
        &self,
        id: Hash,
        context: ApprovalContext,
        card: Option<&RecoveryCard>,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let mut node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access(&node).await?;
        let mut journal = load(&node)?;
        let approval = node.device_approval(&journal, id, &access.auth, context, card)?;
        // Save the signature before application. A crash between these writes
        // resumes the same record rather than authoring a second decision.
        journal.approve(approval.clone(), receipt_history(&node, &approval).await?)?;
        save(&node, &journal)?;
        install(&mut node, &mut services, &client_runtime.files, &approval).await?;
        Ok(journal
            .get(id)?
            .view(node.node_key.verifying_key(), &node.store.authorization()))
    }

    /// Send/resume this one operation at a known custodian. It returns pending
    /// until that host explicitly confirms; the return contains no root key.
    pub async fn request_device_confirmation(
        &self,
        id: Hash,
        custodian: EndpointAddr,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let (operation, history) = {
            let node = client_runtime.node.lock().await;
            let journal = load(&node)?;
            let entry = journal.get(id)?;
            let operation = entry.operation.clone();
            if entry.approval.is_none() {
                let routes = entry.confirmation_routes(
                    &node.store.authorization(),
                    node.status().node_id,
                    false,
                )?;
                let peer = VerifyingKey::from_bytes(custodian.id.as_bytes())?;
                if !routes.request.contains(&peer) {
                    return Err("select a current member for this confirmation".into());
                }
            }
            if operation.description.initiator != node.status().node_id
                || !operation.requires_genesis()
            {
                return Err("only the initiating node can request this confirmation".into());
            }
            (
                operation,
                client_runtime.services.lock().await.snapshot(&node).await?,
            )
        };
        let connection = client_runtime
            .resources
            .connect(custodian, DEVICE_ALPN)
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(60), async {
            let mut stream = DataStream::open(&connection).await?;
            write_exchange(
                &mut stream,
                &DeviceRequest::Confirm {
                    operation: operation.clone(),
                },
                &history,
            )
            .await?;
            let reply: DeviceReply = read_message(&mut stream).await?;
            let anchor = client_runtime.node.lock().await.anchor;
            let history = ServiceBundle::read_verified(&mut stream, anchor).await?;
            let mut node = client_runtime.node.lock().await;
            let mut services = client_runtime.services.lock().await;
            services
                .merge(&mut node, &client_runtime.files, history)
                .await?;
            let mut journal = load(&node)?;
            if let Some(approval) = reply.approval {
                approval.verify(&operation, node.anchor)?;
                journal.approve(approval.clone(), receipt_history(&node, &approval).await?)?;
                save(&node, &journal)?;
                install(&mut node, &mut services, &client_runtime.files, &approval).await?;
            }
            stream.finish()?;
            operation_view(
                journal.get(id)?,
                node.node_key.verifying_key(),
                &node.store.authorization(),
                node.directory.join("genesis.credential").exists(),
            )
        })
        .await;
        connection.close(0u32.into(), b"device confirmation exchange ended");
        result?
    }

    /// Read this initiating node's frozen result, including after its own
    /// membership ended. No history newer than that decision is released.
    pub async fn collect_device_result(
        &self,
        id: Hash,
        custodian: EndpointAddr,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let peer = VerifyingKey::from_bytes(custodian.id.as_bytes())?;
        let (operation, stage) = {
            let node = client_runtime.node.lock().await;
            let operation = load(&node)?.get(id)?.operation.clone();
            if operation.description.initiator != node.status().node_id {
                return Err("only the initiator can collect this result".into());
            }
            (
                operation,
                DecisionStage::new(&node, DEVICE_RESULT_ALPN, peer, Some(id)),
            )
        };
        let connection = client_runtime
            .resources
            .connect_control(custodian, DEVICE_RESULT_ALPN)
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(60), async {
            use crate::control_protocol::AuthenticatedControl;
            let exchange = connection.open_control_exchange().await?;
            crate::service_protocol::write_guest(&exchange, &ResultRequest { operation: id })
                .await?;
            let reply = ResultReply::receive(
                &exchange,
                &operation,
                peer,
                stage.load().await?,
                |checkpoint| stage.persist(checkpoint),
            )
            .await?;
            let mut node = client_runtime.node.lock().await;
            let mut services = client_runtime.services.lock().await;
            let mut journal = load(&node)?;
            if let Some(approval) = reply.approval {
                approval.verify(&operation, node.anchor)?;
                journal.approve(approval.clone(), reply.history.management.clone())?;
                save(&node, &journal)?;
                services
                    .merge(&mut node, &client_runtime.files, reply.history)
                    .await?;
                install(&mut node, &mut services, &client_runtime.files, &approval).await?;
                stage.clear().await?;
            } else if !reply.history.management.is_empty() || !reply.history.services.is_empty() {
                return Err("pending result must not disclose history".into());
            }
            operation_view(
                journal.get(id)?,
                node.node_key.verifying_key(),
                &node.store.authorization(),
                node.directory.join("genesis.credential").exists(),
            )
        })
        .await;
        connection.close(0u32.into(), b"device result exchange ended");
        result?
    }
}

pub(crate) async fn serve_result(
    connection: crate::control_protocol::ControlOwner,
    node: Arc<Mutex<NativeNetwork>>,
) -> Result<(), ClientError> {
    use crate::control_protocol::AuthenticatedControl;
    let result = async {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let exchange = connection.accept_control_exchange().await?;
        let request: ResultRequest = crate::service_protocol::read_guest(&exchange).await?;
        let entry = {
            let node = node.lock().await;
            load(&node)?.get(request.operation)?.clone()
        };
        ResultReply::respond(&exchange, &request, peer, &entry).await?;
        connection.revocation_handle().closed().await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"device result exchange ended");
    result
}

pub(crate) async fn serve_device(
    connection: Connection,
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    files: Arc<NativeFiles>,
) -> Result<(), ClientError> {
    let result = async {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let mut stream = DataStream::accept(&connection).await?;
        let request: DeviceRequest = read_message(&mut stream).await?;
        let anchor = node.lock().await.anchor;
        let history = ServiceBundle::read_verified(&mut stream, anchor).await?;
        let (reply, history) = {
            let mut node = node.lock().await;
            let mut services = services.lock().await;
            services.merge(&mut node, &files, history).await?;
            match request {
                DeviceRequest::Confirm { operation } => {
                    let auth = services.access(&node).await?.auth;
                    if operation.description.initiator != peer
                        || !operation.requires_genesis()
                        || !auth.nodes().iter().any(|(id, _)| *id == peer)
                    {
                        return Err("invalid confirmation requester".into());
                    }
                    let mut journal = load(&node)?;
                    match journal.get(operation.id) {
                        Ok(entry) if entry.operation != operation => {
                            return Err("operation mismatch".into());
                        }
                        Ok(entry) if entry.approval.is_some() => {}
                        pending => {
                            operation.check_current(node.anchor, &auth)?;
                            // Custody may have ended since the initial request.
                            node.saved_genesis_credential()?;
                            if pending.is_err() {
                                journal.retain(operation.clone())?;
                                save(&node, &journal)?;
                            }
                        }
                    }
                    let approval = journal.get(operation.id)?.approval.clone();
                    if let Some(approval) = &approval {
                        install(&mut node, &mut services, &files, approval).await?;
                    }
                    (DeviceReply { approval }, services.snapshot(&node).await?)
                }
            }
        };
        write_exchange(&mut stream, &reply, &history).await?;
        stream.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(5), connection.closed()).await;
        Ok(())
    }
    .await;
    connection.close(0u32.into(), b"device management exchange ended");
    result
}

pub(crate) fn validate_saved_operations(
    directory: &Path,
    node: &NativeNetwork,
) -> Result<(), ClientError> {
    debug_assert_eq!(directory, node.directory);
    load(node)?;
    Ok(())
}

pub(crate) async fn recover_saved_departure(node: &mut NativeNetwork) -> Result<(), ClientError> {
    let journal = load(node)?;
    let local = node.node_key.verifying_key();
    // The journal is saved before management application. Finish an
    // interrupted local commit before opening an endpoint or reporting state.
    let pending = journal.entries.into_iter().rev().find(|entry| {
        let auth = node.store.authorization();
        entry.is_local_leave(local)
            && entry
                .approval
                .as_ref()
                .is_some_and(|approval| !auth.contains_operation(approval.record_id()))
            && entry.operation.check_current(node.anchor, &auth).is_ok()
    });
    if let Some(entry) = pending {
        node.store.apply_batch(&entry.receipt_history()).await?;
        node.refresh_authorization();
    }
    Ok(())
}

pub(crate) fn migration_departure(node: &NativeNetwork) -> Result<SourceExit, ClientError> {
    Ok(load(node)?.migration_departure(node.status().node_id, &node.store.authorization()))
}

pub(crate) async fn commit_migration_departure(
    node: &mut NativeNetwork,
    genesis: Option<&SigningKey>,
) -> Result<(), ClientError> {
    recover_saved_departure(node).await?;
    let result = migration_departure(node)?;
    let signer = match (result, genesis) {
        (SourceExit::NotStarted, _) => &node.node_key,
        (SourceExit::GenesisConfirmationRequired, Some(root)) => root,
        _ => return Ok(()),
    };
    let local = node.node_key.verifying_key();
    let mut journal = load(node)?;
    let approval = {
        let auth = node.store.authorization();
        let operation = match journal.entries.iter().rev().find(|entry| {
            entry.is_local_leave(local) && entry.operation.check_current(node.anchor, &auth).is_ok()
        }) {
            Some(entry) => entry.operation.clone(),
            None => {
                DeviceOperation::propose(node.anchor, &auth, local, DeviceAction::Leave, local)?
            }
        };
        let approval = operation.approve(node.anchor, &auth, signer)?;
        journal.retain(operation)?;
        approval
    };
    journal.approve(approval.clone(), receipt_history(node, &approval).await?)?;
    save(node, &journal)?;
    node.ingest_management_record(&approval.record, None)
        .await?;
    Ok(())
}

pub(crate) async fn deliver_departure(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    last: &mut Option<iroh::EndpointId>,
) -> Result<(), ClientError> {
    deliver_departure_in_scope(node, resources, last, false).await
}

pub(crate) async fn deliver_migration_departure(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    last: &mut Option<iroh::EndpointId>,
) -> Result<(), ClientError> {
    deliver_departure_in_scope(node, resources, last, true).await
}

async fn deliver_departure_in_scope(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    last: &mut Option<iroh::EndpointId>,
    migration: bool,
) -> Result<(), ClientError> {
    let (delivery, address, source_gate) = {
        let node = node.lock().await;
        let local = node.node_key.verifying_key();
        if !node.store.known_removed(local) {
            return Ok(());
        }
        let auth = node.store.authorization_arc();
        if node.operations.lock().unwrap().settled == Some(auth.revision()) {
            return Ok(());
        }
        let journal = load(&node)?;
        let Some(entry) = journal.pending_departure(local, &auth) else {
            node.operations.lock().unwrap().settled = Some(auth.revision());
            return Ok(());
        };
        let peers = auth
            .nodes()
            .into_iter()
            .filter_map(|(id, _)| iroh::EndpointId::from_bytes(id.as_bytes()).ok())
            .filter(|peer| resources.contact_ready(*peer, ContactClass::Background));
        let Some(target) = next_member_sync_peer(peers, *last) else {
            return Ok(());
        };
        *last = Some(target);
        let mut address = EndpointAddr::new(target);
        let source_gate = if migration {
            let config = node.resource_configuration()?;
            let contacts = crate::member_contacts::MemberContacts::open(
                node.directory.clone(),
                node.gate.clone(),
                config,
            )?;
            contacts.merge_departure(&mut address);
            Some(node.gate.clone())
        } else {
            None
        };
        (DepartureDelivery::new(entry)?, address, source_gate)
    };
    let target = address.id;
    let deadline = resources.contact_deadline();
    let (connection, attempt) = if let Some(gate) = source_gate {
        let (delivery, attempt) = resources
            .connect_migration(address, DEPARTURE_ALPN, &gate, true)
            .await?;
        let control = delivery
            .control()
            .map_err(|error| attempt.failed(error.to_string()))?;
        (control, attempt)
    } else {
        resources
            .connect_control_attempt(address, DEPARTURE_ALPN, ContactClass::Background)
            .await?
    };
    let receipt = tokio::time::timeout_at(deadline.into(), delivery.send(&connection)).await;
    connection.close(0u32.into(), b"departure delivery ended");
    let record = match receipt {
        Ok(Ok(record)) => record,
        Ok(Err(error)) => return Err(attempt.failed(error.to_string()).into()),
        Err(error) => return Err(attempt.failed(error.to_string()).into()),
    };
    let node = node.lock().await;
    let mut journal = load(&node)?;
    journal.confirm_departure_delivery(
        node.node_key.verifying_key(),
        delivery.approval.operation.id,
        record,
        VerifyingKey::from_bytes(target.as_bytes())?,
    )?;
    save(&node, &journal)?;
    attempt.succeeded();
    Ok(())
}

pub(crate) async fn serve_departure(
    connection: ControlOwner,
    node: &Mutex<NativeNetwork>,
    services: &Mutex<NativeServices>,
    files: &Arc<NativeFiles>,
    deadline: tokio::time::Instant,
) -> Result<(), ClientError> {
    let result = async {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let (exchange, delivery, stage) = tokio::time::timeout_at(deadline, async {
            let exchange = connection.accept_control_exchange().await?;
            let (anchor, stage) = {
                let node = node.lock().await;
                if node.secret.is_none() {
                    return Err(
                        "completed local admission is required for departure delivery".into(),
                    );
                }
                (
                    node.anchor,
                    DecisionStage::new(&node, DEPARTURE_ALPN, peer, None),
                )
            };
            let delivery = DepartureDelivery::receive(
                &exchange,
                anchor,
                peer,
                stage.load().await?,
                |checkpoint| stage.persist(checkpoint),
            )
            .await?;
            Ok::<_, ClientError>((exchange, delivery, stage))
        })
        .await??;
        {
            let mut node = node.lock().await;
            if node.secret.is_none() {
                return Err("completed local admission is required for departure delivery".into());
            }
            let records = delivery.verify(
                node.anchor,
                &node.store.authorization(),
                node.node_key.verifying_key(),
                peer,
            )?;
            if let Some(records) = records {
                node.store.apply_batch(&records).await?;
                node.refresh_authorization();
                let mut services = services.lock().await;
                services.refresh_access(&node, files).await?;
                if !delivery
                    .approval
                    .effect_current(&node.store.authorization())
                {
                    return Err("departure decision did not apply".into());
                }
            }
        }
        stage.clear().await?;
        tokio::time::timeout_at(deadline, async {
            write_guest(&exchange, &delivery.approval.record_id()).await?;
            connection.revocation_handle().closed().await;
            Ok::<_, ClientError>(())
        })
        .await?
    }
    .await;
    connection.close(0u32.into(), b"departure delivery ended");
    result
}

pub(crate) async fn serve_removal_notice(
    connection: ControlOwner,
    node: &Mutex<NativeNetwork>,
    deadline: tokio::time::Instant,
) -> Result<(), ClientError> {
    let result = tokio::time::timeout_at(deadline, async {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let exchange = connection.accept_control_exchange().await?;
        let grant: Hash = read_guest(&exchange).await?;
        let notice = {
            let node = node.lock().await;
            if node.admission_stage() != crate::manual_admission::AdmissionStage::Complete {
                return Err("current membership required to serve a removal notice".into());
            }
            let decision = node.store.authorization().removal_decision(grant, peer);
            if let Some(decision) = decision {
                let records = node
                    .store
                    .applied_records()
                    .await?
                    .iter()
                    .map(|record| (record.header().to_vec(), record.body().map(Vec::from)))
                    .collect();
                Some(RemovalNotice::new(decision, &records)?)
            } else {
                None
            }
        };
        RemovalNotice::respond(&exchange, notice).await?;
        connection.revocation_handle().closed().await;
        Ok::<_, ClientError>(())
    })
    .await;
    connection.close(0u32.into(), b"removal notice exchange ended");
    result?
}

pub(crate) async fn receive_removal_notice(
    node: Arc<Mutex<NativeNetwork>>,
    services: Arc<Mutex<NativeServices>>,
    files: Arc<NativeFiles>,
    resources: &ResourceEndpoint,
    address: EndpointAddr,
    class: ContactClass,
    commits: &tokio_util::task::TaskTracker,
) -> Result<bool, ClientError> {
    let holder = VerifyingKey::from_bytes(address.id.as_bytes())?;
    let (local, grant, anchor, stage) = {
        let node = node.lock().await;
        let local = node.node_key.verifying_key();
        let admitted = node.admission_stage() == crate::manual_admission::AdmissionStage::Complete;
        let auth = node.store.authorization();
        if !admitted || auth.known_removed(holder) {
            return Err("current membership required to request a removal notice".into());
        }
        let grant = auth
            .authorization_origin_at(local, &auth.tips(), false)
            .ok_or("local membership grant unavailable")?;
        (
            local,
            grant,
            node.anchor,
            DecisionStage::new(&node, REMOVAL_ALPN, holder, Some(grant)),
        )
    };
    let deadline = resources.contact_deadline();
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "removal notice peer temporarily unreachable",
        )
    };
    let contact = tokio::time::timeout_at(
        deadline.into(),
        resources.connect_control_attempt(address, REMOVAL_ALPN, class),
    )
    .await;
    let (connection, attempt) = match contact {
        Ok(Ok(contact)) => contact,
        Ok(Err(error)) if n0_future::time::Instant::now() < deadline => return Err(error.into()),
        _ => return Err(timed_out().into()),
    };
    let wire = tokio::time::timeout_at(deadline.into(), async {
        RemovalNotice::request(
            &connection,
            anchor,
            grant,
            stage.load().await?,
            |checkpoint| stage.persist(checkpoint),
        )
        .await
    })
    .await;
    connection.close(0u32.into(), b"removal notice exchange ended");
    let notice = match wire {
        Ok(Ok(notice)) => notice,
        Ok(Err(error)) => return Err(attempt.failed(error.to_string()).into()),
        Err(error) => {
            attempt.failed(error.to_string());
            return Err(timed_out().into());
        }
    };
    attempt.succeeded();
    let Some(notice) = notice else {
        return Ok(false);
    };
    // Once a proof arrives, shutdown and wire expiry cannot interrupt the
    // local transaction between durable commit and gate installation.
    commits
        .spawn(async move {
            let mut node = node.lock().await;
            if node.store.known_removed(local) {
                return Ok(true);
            }
            if node.admission_stage() != crate::manual_admission::AdmissionStage::Complete {
                return Ok(false);
            }
            let records = {
                let auth = node.store.authorization();
                if auth.authorization_origin_at(local, &auth.tips(), false) != Some(grant) {
                    return Ok(false);
                }
                notice.verify(&auth, grant, local, holder)?
            };
            node.store.apply_batch(&records).await?;
            node.refresh_authorization();
            let mut services = services.lock().await;
            services.refresh_access(&node, &files).await?;
            stage.clear().await?;
            Ok(true)
        })
        .await?
}

impl NativeClient {
    /// Retrieve a signed decision concerning this device's current grant.
    /// A contact failure leaves the saved grant unchanged.
    pub async fn check_membership_removal(
        &self,
        address: EndpointAddr,
    ) -> Result<bool, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        receive_removal_notice(
            client_runtime.node.clone(),
            client_runtime.services.clone(),
            client_runtime.files.clone(),
            &client_runtime.resources,
            address,
            ContactClass::Foreground,
            &client_runtime.removal_commits,
        )
        .await
    }
}

#[cfg(test)]
#[tokio::test]
async fn restricted_proof_reopens_only_its_own_prefix_and_rejects_late_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recipient");
    let node = NativeNetwork::create(&path).await.unwrap();
    let peer = SigningKey::generate().verifying_key();
    let binding = HistoryBinding {
        anchor: node.anchor,
        provider: *peer.as_bytes(),
        request: [8; 16],
        generation: 0,
    };
    let decision = Hash::digest(b"departure");
    let first = DecisionStage::new(&node, DEPARTURE_ALPN, peer, None);
    let originals = node
        .store
        .applied_records()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.into_parts())
        .collect::<Vec<_>>();
    first
        .persist(HistoryCheckpoint::new(
            binding,
            decision,
            originals.clone(),
            false,
        ))
        .await
        .unwrap();
    node.close().await;
    let node = NativeNetwork::open(&path).await.unwrap();
    let stage = DecisionStage::new(&node, DEPARTURE_ALPN, peer, None);
    let late = DecisionStage::new(&node, DEPARTURE_ALPN, peer, None);
    let other = DecisionStage::new(&node, REMOVAL_ALPN, peer, Some(decision));
    assert!(other.load().await.unwrap().is_none());
    let mut next = stage.load().await.unwrap().unwrap();
    assert_eq!(next.records.to_vec(), originals);
    let old = late.load().await.unwrap().unwrap();
    next.records.push((vec![1, 2], Some(vec![255; 4096])));
    next.complete = true;
    stage.persist(next.clone()).await.unwrap();
    assert!(late.persist(old).await.is_err());
    late.clear().await.unwrap();
    let saved = stage.load().await.unwrap().unwrap();
    assert_eq!(saved.records.to_vec(), next.records.to_vec());
    assert!(saved.complete);
    assert_eq!(
        node.store.applied_records().await.unwrap().len(),
        originals.len()
    );
    stage.clear().await.unwrap();
    assert!(stage.load().await.unwrap().is_none());
    node.close().await;
}
